/// bitcoin/zmq.rs
///
/// Listens on the node's ZMQ `hashblock` socket.
/// On new block notification, triggers a GBT refresh via the template engine.
/// Falls back to RPC polling when ZMQ is unavailable or misconfigured.
use crate::config::ZmqConfig;
use crate::metrics;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};
use tokio::sync::watch;
use tracing::{debug, info, warn};
use zeromq::{Socket, SocketRecv, SubSocket};

/// Carries the hash of the newest chain tip either detector has seen, as RPC
/// display hex. Both detectors publish through [`publish_tip`], which only
/// notifies when the hash is new, so the second detector to see a block does
/// nothing. Before this, each sent its own counter and every block reached the
/// engine twice, and the second clean job retired the first one's in-flight
/// shares as stale before they were checked against the network target.
pub type NewBlockSender = watch::Sender<String>;
pub type NewBlockReceiver = watch::Receiver<String>;

/// Publish `hash` as the current tip. Returns whether receivers were notified:
/// false when the other detector already published the same hash.
fn publish_tip(tx: &NewBlockSender, hash: &str) -> bool {
    tx.send_if_modified(|tip| {
        if tip == hash {
            false
        } else {
            hash.clone_into(tip);
            true
        }
    })
}

/// The block hash from a ZMQ `hashblock` body, as RPC display hex. The node
/// publishes it in display byte order, so it compares directly with
/// `getbestblockhash`.
fn hashblock_hex(body: &[u8]) -> Option<String> {
    (body.len() == 32).then(|| hex::encode(body))
}

/// Backoff before re-subscribing after the ZMQ stream errors or closes.
const ZMQ_RECONNECT_SECS: u64 = 5;

/// How long after the poll notices a new tip the subscription gets to deliver
/// its own notification before the poll declares it silent. The hashblock
/// message leaves the node through its validation callback queue, which can
/// lag the RPC-visible tip by seconds when the queue is busy (a rawtx
/// publisher on the same node shares it), so a one-second poll wins the race
/// now and then on a perfectly healthy subscription. A subscription that has
/// not spoken this long after a confirmed tip change is not delivering.
const ZMQ_GRACE_SECS: u64 = 10;

/// What the poll concludes about a tip change it noticed at `observed_at`.
#[derive(Debug, PartialEq, Eq)]
enum ZmqVerdict {
    /// ZMQ has spoken since the poll's observation: the subscription is alive
    /// and the poll merely won the race for this block.
    Delivered,
    /// Still inside the grace period; keep watching.
    Pending,
    /// The grace period passed with no ZMQ message.
    Silent,
}

/// How far before the poll's observation a ZMQ message still counts as being
/// about the same tip change.
///
/// The poll learns of a block up to one interval after it connects, while ZMQ
/// is stamped as it arrives, so a healthy subscription is routinely stamped
/// *earlier* than the observation it belongs to. Both stamps are whole
/// seconds, which costs another second at the boundary. Without this slack the
/// verdict is a coin flip on every block: measured on prod, ZMQ beat the poll
/// by ~0.5 s on 5 of 6 blocks and the warning fired on 43 of 97 tip changes
/// while the node had in fact delivered every one.
fn poll_slack_secs(poll_interval_ms: u64) -> u64 {
    poll_interval_ms.div_ceil(1_000) + 1
}

fn zmq_verdict(zmq_last_seen: u64, observed_at: u64, now: u64, slack: u64) -> ZmqVerdict {
    // A message stamped up to `slack` seconds before the poll's observation is
    // the notification for this tip change, not a stale one: the poll cannot
    // notice a block sooner than ZMQ can announce it.
    if zmq_last_seen + slack >= observed_at {
        ZmqVerdict::Delivered
    } else if now.saturating_sub(observed_at) > ZMQ_GRACE_SECS {
        ZmqVerdict::Silent
    } else {
        ZmqVerdict::Pending
    }
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Start the ZMQ listener (or polling fallback).
/// Returns a `watch::Receiver` that fires whenever the chain tip advances.
pub async fn start(cfg: &ZmqConfig, rpc: Arc<crate::bitcoin::rpc::RpcClient>) -> NewBlockReceiver {
    let (tx, rx) = watch::channel(String::new());
    let endpoint = cfg.hashblock_endpoint.clone();
    let poll_fallback = cfg.poll_fallback;
    let poll_interval_ms = cfg.poll_interval_ms;

    // Wall-clock second of the last ZMQ hashblock message; 0 until one arrives.
    // The poll uses it to tell "ZMQ delivered and I am confirming" from "ZMQ is
    // silently dead and I am the only thing noticing blocks".
    let zmq_last_seen = Arc::new(AtomicU64::new(0));

    // ZMQ listener, with reconnect. A transient receive error must not retire
    // ZMQ for the process lifetime.
    {
        let tx = tx.clone();
        let zmq_last_seen = Arc::clone(&zmq_last_seen);
        tokio::spawn(async move {
            let mut quiet = false;
            loop {
                if let Err(e) = run_zmq_listener(
                    &endpoint,
                    tx.clone(),
                    Arc::clone(&zmq_last_seen),
                    &mut quiet,
                )
                .await
                {
                    report_failure(&mut quiet, "ZMQ listener", &e);
                }
                tokio::time::sleep(tokio::time::Duration::from_secs(ZMQ_RECONNECT_SECS)).await;
                metrics::zmq_reconnect();
            }
        });
    }

    // Poll safety net, always on.
    //
    // A subscription can be silent without failing: a publisher that accepts
    // the connection but never sends (a node without -zmqpubhashblock behind
    // a proxy, a wrong topic), or one that keeps refusing while the listener
    // retries. A fallback gated on the listener returning Err cannot engage in
    // exactly the case it exists for. Rather than trying to prove the socket is live, poll
    // unconditionally at a slow cadence and let the watch channel dedupe: the
    // poll only signals when the tip hash actually changes, so when ZMQ is
    // healthy this costs one getbestblockhash per interval and nothing else.
    if poll_fallback {
        tokio::spawn(run_poll_fallback(rpc, poll_interval_ms, tx, zmq_last_seen));
    } else {
        warn!(
            "[zmq] poll_fallback is disabled — a silently dead ZMQ subscription \
             will go undetected and new blocks will only be noticed by the \
             periodic template refresh"
        );
    }

    rx
}

/// Subscribe to the node's ZMQ `rawtx` feed for the template policy in
/// enforce mode. Each message body is one serialized transaction; it goes to
/// the returned queue, and a full queue drops messages (the enforcer's
/// mempool sweep picks up anything missed). Reconnects like the hashblock
/// listener.
pub fn start_rawtx(endpoint: String) -> tokio::sync::mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = tokio::sync::mpsc::channel(crate::mining::enforce::RAWTX_QUEUE);
    tokio::spawn(async move {
        let mut quiet = false;
        loop {
            match run_rawtx_listener(&endpoint, &tx, &mut quiet).await {
                Ok(()) => return, // the receiver is gone
                Err(e) => report_failure(&mut quiet, "ZMQ rawtx listener", &e),
            }
            tokio::time::sleep(tokio::time::Duration::from_secs(ZMQ_RECONNECT_SECS)).await;
        }
    });
    rx
}

/// Log a listener failure. The first one after a successful connect is a
/// warning; repeats are debug until the next connect succeeds. A node without
/// a ZMQ publisher would otherwise warn on every retry, and the poll's
/// "ZMQ never delivered" warning already reports a subscription that is down.
fn report_failure(quiet: &mut bool, what: &str, e: &anyhow::Error) {
    if *quiet {
        debug!("{what} failed again ({e}); retrying in {ZMQ_RECONNECT_SECS}s");
    } else {
        warn!("{what} failed ({e}); reconnecting in {ZMQ_RECONNECT_SECS}s");
        *quiet = true;
    }
}

/// Connect a SUB socket to `endpoint` and subscribe to `topic`.
///
/// Unlike libzmq, the connect completes the ZMTP handshake before it returns:
/// with nothing listening it retries for zeromq's connect timeout (30 s) and
/// then errors, and the caller's loop retries. Once connected, the socket
/// reconnects by itself when the publisher restarts and re-sends the
/// subscription.
async fn subscribe(endpoint: &str, topic: &str) -> anyhow::Result<SubSocket> {
    let mut sub = SubSocket::new();
    sub.connect(endpoint).await?;
    sub.subscribe(topic).await?;
    Ok(sub)
}

async fn run_rawtx_listener(
    endpoint: &str,
    tx: &tokio::sync::mpsc::Sender<Vec<u8>>,
    quiet: &mut bool,
) -> anyhow::Result<()> {
    let mut sub = subscribe(endpoint, "rawtx").await?;
    *quiet = false;
    info!("ZMQ rawtx listener connected to {endpoint}");
    let mut dropped: u64 = 0;
    loop {
        let msg = sub
            .recv()
            .await
            .map_err(|e| anyhow::anyhow!("ZMQ receive error: {e}"))?;
        // [topic, body, sequence]
        let Some(body) = msg.get(1) else {
            continue;
        };
        match tx.try_send(body.to_vec()) {
            Ok(()) => {}
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                dropped += 1;
                if dropped.is_power_of_two() {
                    debug!(dropped, "ZMQ rawtx queue full; dropping messages");
                }
            }
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => return Ok(()),
        }
    }
}

async fn run_zmq_listener(
    endpoint: &str,
    tx: NewBlockSender,
    zmq_last_seen: Arc<AtomicU64>,
    quiet: &mut bool,
) -> anyhow::Result<()> {
    let mut sub = subscribe(endpoint, "hashblock").await?;
    *quiet = false;
    info!("ZMQ listener connected to {endpoint}");
    let mut seq: u64 = 0;

    loop {
        let msg = sub
            .recv()
            .await
            .map_err(|e| anyhow::anyhow!("ZMQ receive error: {e}"))?;
        seq += 1;
        zmq_last_seen.store(now_secs(), Ordering::Relaxed);
        // [topic, body, sequence]
        match msg.get(1).and_then(|body| hashblock_hex(body)) {
            Some(hash) => {
                let new = publish_tip(&tx, &hash);
                debug!("ZMQ: hashblock notification #{seq} {hash} (new: {new})");
            }
            None => {
                // Never seen from a real node. Wake the engine anyway: its
                // own tip check decides whether the job is clean.
                warn!("ZMQ: hashblock notification #{seq} without a 32-byte hash");
                tx.send_modify(|_| {});
            }
        }
    }
}

async fn run_poll_fallback(
    rpc: Arc<crate::bitcoin::rpc::RpcClient>,
    poll_interval_ms: u64,
    tx: NewBlockSender,
    zmq_last_seen: Arc<AtomicU64>,
) {
    info!("Starting RPC tip poll ({}ms interval)", poll_interval_ms);
    let mut last_hash = String::new();
    let interval = tokio::time::Duration::from_millis(poll_interval_ms);
    // A tip change the poll saw first, awaiting ZMQ's own notification.
    let mut awaiting_zmq: Option<u64> = None;

    loop {
        if let Some(observed_at) = awaiting_zmq {
            match zmq_verdict(
                zmq_last_seen.load(Ordering::Relaxed),
                observed_at,
                now_secs(),
                poll_slack_secs(poll_interval_ms),
            ) {
                ZmqVerdict::Pending => {}
                ZmqVerdict::Delivered => awaiting_zmq = None,
                ZmqVerdict::Silent => {
                    awaiting_zmq = None;
                    metrics::rpc_fallback_used();
                    warn!(
                        "Tip changed {ZMQ_GRACE_SECS}s ago and ZMQ never delivered it — the \
                         hashblock subscription is not delivering. Check \
                         zmq.hashblock_endpoint and that the node runs with -zmqpubhashblock."
                    );
                }
            }
        }

        // bitcoincore-rpc is synchronous; run it on the blocking pool so a hung
        // node cannot pin a runtime worker for the transport timeout.
        let rpc = Arc::clone(&rpc);
        match tokio::task::spawn_blocking(move || rpc.best_block_hash()).await {
            Ok(Ok(hash)) => {
                if hash != last_hash {
                    // Skip the first observation: that is the poll learning the
                    // current tip at startup, not a missed notification. For
                    // every later change, give ZMQ a grace period to deliver
                    // before concluding anything; the verdict is taken at the
                    // top of the loop. The signal below goes out regardless,
                    // so a lagging or dead subscription costs no job latency.
                    if !last_hash.is_empty() && awaiting_zmq.is_none() {
                        awaiting_zmq = Some(now_secs());
                    }
                    let new = publish_tip(&tx, &hash);
                    debug!("Poll: new block hash {hash} (new to the engine: {new})");
                    last_hash = hash;
                }
            }
            Ok(Err(e)) => warn!("Poll RPC error: {e}"),
            Err(e) => warn!("Poll task failed: {e}"),
        }
        tokio::time::sleep(interval).await;
    }
}

#[cfg(test)]
mod tests {
    use super::{
        hashblock_hex, poll_slack_secs, publish_tip, zmq_verdict, ZmqVerdict, ZMQ_GRACE_SECS,
    };

    const TIP_A: &str = "00000000000000000001b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f607";
    const TIP_B: &str = "00000000000000000002c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718";

    #[test]
    fn second_detector_for_the_same_tip_is_silent() {
        let (tx, mut rx) = tokio::sync::watch::channel(String::new());
        // ZMQ sees block A first.
        assert!(publish_tip(&tx, TIP_A));
        assert!(rx.has_changed().unwrap());
        rx.mark_unchanged();
        // The poll confirms A: no second wake-up, so no second clean job.
        assert!(!publish_tip(&tx, TIP_A));
        assert!(!rx.has_changed().unwrap());
        // The next block wakes the engine again.
        assert!(publish_tip(&tx, TIP_B));
        assert!(rx.has_changed().unwrap());
        assert_eq!(*rx.borrow_and_update(), TIP_B);
    }

    #[test]
    fn hashblock_body_is_display_hex() {
        // The node publishes the hash in display order: the leading zero
        // bytes come first, as in getbestblockhash.
        let body = hex::decode(TIP_A).unwrap();
        assert_eq!(hashblock_hex(&body).as_deref(), Some(TIP_A));
        assert_eq!(hashblock_hex(&body[..31]), None);
    }

    /// Slack for the default 1000 ms poll.
    const SLACK: u64 = 2;

    #[test]
    fn zmq_beating_the_poll_is_delivered() {
        // Same second, whichever came first.
        assert_eq!(
            zmq_verdict(1_000, 1_000, 1_000, SLACK),
            ZmqVerdict::Delivered
        );
        // The block connected at t=999.9: ZMQ stamped 999, the poll's next tick
        // noticed at t=1000.1 and stamped 1000. ZMQ delivered *first*, so this
        // is the subscription working, not failing. Asserting Pending here is
        // what made the warning fire on roughly half of all blocks.
        assert_eq!(zmq_verdict(999, 1_000, 1_000, SLACK), ZmqVerdict::Delivered);
        assert_eq!(
            zmq_verdict(999, 1_000, 1_000 + ZMQ_GRACE_SECS + 1, SLACK),
            ZmqVerdict::Delivered,
            "and it stays delivered once the grace has elapsed"
        );
    }

    #[test]
    fn zmq_lagging_the_poll_inside_the_grace_is_delivered() {
        // The poll won the race at t=1000; ZMQ delivered at t=1003. Before it
        // did, the verdict must stay pending, never silent.
        assert_eq!(zmq_verdict(400, 1_000, 1_002, SLACK), ZmqVerdict::Pending);
        assert_eq!(
            zmq_verdict(1_003, 1_000, 1_004, SLACK),
            ZmqVerdict::Delivered
        );
    }

    #[test]
    fn no_zmq_message_after_the_grace_is_silent() {
        let observed = 1_000;
        assert_eq!(
            zmq_verdict(400, observed, observed + ZMQ_GRACE_SECS, SLACK),
            ZmqVerdict::Pending,
            "the boundary second is still inside the grace"
        );
        assert_eq!(
            zmq_verdict(400, observed, observed + ZMQ_GRACE_SECS + 1, SLACK),
            ZmqVerdict::Silent
        );
        // Never delivered at all since boot (last_seen 0) is the same case.
        assert_eq!(
            zmq_verdict(0, observed, observed + ZMQ_GRACE_SECS + 1, SLACK),
            ZmqVerdict::Silent
        );
    }

    #[test]
    fn slack_covers_a_whole_poll_interval() {
        // The slack has to track poll_interval_ms: at 5000 ms, documented in
        // config.toml.example as the low-call-volume setting, the poll can
        // notice a tip five seconds after ZMQ announced it. A fixed one-second
        // tolerance would call that silent on most blocks.
        assert_eq!(poll_slack_secs(1_000), 2);
        assert_eq!(poll_slack_secs(5_000), 6);
        assert_eq!(poll_slack_secs(1_500), 3);

        let slack = poll_slack_secs(5_000);
        assert_eq!(
            zmq_verdict(995, 1_000, 1_020, slack),
            ZmqVerdict::Delivered,
            "ZMQ spoke one poll interval before the poll noticed"
        );
        // A genuinely dead subscription is still caught at any interval.
        assert_eq!(zmq_verdict(900, 1_000, 1_020, slack), ZmqVerdict::Silent);
    }
}

/// The listeners against a real in-process publisher, framed as Bitcoin Core
/// frames its notifications: topic, body, 4-byte little-endian sequence.
#[cfg(test)]
mod live {
    use super::{run_rawtx_listener, run_zmq_listener};
    use bytes::Bytes;
    use std::sync::{atomic::AtomicU64, Arc};
    use std::time::Duration;
    use tokio::sync::{mpsc, watch};
    use zeromq::{PubSocket, Socket, SocketSend, ZmqMessage};

    fn free_endpoint() -> String {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("tcp://127.0.0.1:{}", l.local_addr().unwrap().port())
    }

    fn notification(topic: &str, body: &[u8], seq: u32) -> ZmqMessage {
        ZmqMessage::try_from(vec![
            Bytes::copy_from_slice(topic.as_bytes()),
            Bytes::copy_from_slice(body),
            Bytes::copy_from_slice(&seq.to_le_bytes()),
        ])
        .unwrap()
    }

    async fn bind(endpoint: &str) -> PubSocket {
        for _ in 0..50 {
            let mut p = PubSocket::new();
            if p.bind(endpoint).await.is_ok() {
                return p;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("could not bind {endpoint}");
    }

    /// Publish until `delivered` resolves: a SUB socket drops whatever was
    /// published before its subscription reached the publisher.
    async fn publish_until<F: std::future::Future<Output = bool>>(
        p: &mut PubSocket,
        msg: ZmqMessage,
        mut delivered: impl FnMut() -> F,
    ) -> bool {
        tokio::time::timeout(Duration::from_secs(40), async {
            loop {
                p.send(msg.clone()).await.unwrap();
                if delivered().await {
                    return;
                }
            }
        })
        .await
        .is_ok()
    }

    #[tokio::test]
    async fn hashblock_listener_waits_for_a_late_node_and_survives_its_restart() {
        let endpoint = free_endpoint();
        let (tx, rx) = watch::channel(String::new());
        let last_seen = Arc::new(AtomicU64::new(0));
        {
            let endpoint = endpoint.clone();
            let last_seen = Arc::clone(&last_seen);
            tokio::spawn(async move {
                let mut quiet = false;
                loop {
                    let _ =
                        run_zmq_listener(&endpoint, tx.clone(), Arc::clone(&last_seen), &mut quiet)
                            .await;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            });
        }
        // Delivered once the channel holds this message's hash. Checking the
        // value, not `changed()`, keeps the restart step honest: a cloned
        // receiver that never marked anything seen reports a change at once.
        let published = |rx: &watch::Receiver<String>, hash: [u8; 32]| {
            let rx = rx.clone();
            let want = hex::encode(hash);
            move || {
                let (rx, want) = (rx.clone(), want.clone());
                async move {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    *rx.borrow() == want
                }
            }
        };

        // The pool started first: nothing listens on the endpoint yet.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let mut node = bind(&endpoint).await;
        let msg = notification("hashblock", &[0x11; 32], 0);
        assert!(
            publish_until(&mut node, msg, published(&rx, [0x11; 32])).await,
            "no hashblock delivered from a node that came up after the pool"
        );
        assert_ne!(last_seen.load(std::sync::atomic::Ordering::Relaxed), 0);

        // The node restarts on the same endpoint.
        drop(node);
        tokio::time::sleep(Duration::from_millis(300)).await;
        // A new block after the restart: the old hash would be deduplicated.
        let mut node = bind(&endpoint).await;
        let msg = notification("hashblock", &[0x22; 32], 1);
        assert!(
            publish_until(&mut node, msg, published(&rx, [0x22; 32])).await,
            "no hashblock delivered after the node restarted"
        );
    }

    #[tokio::test]
    async fn rawtx_listener_forwards_the_transaction_body() {
        let endpoint = free_endpoint();
        let mut node = bind(&endpoint).await;
        let (tx, rx) = mpsc::channel(16);
        {
            let endpoint = endpoint.clone();
            tokio::spawn(async move {
                let mut quiet = false;
                let _ = run_rawtx_listener(&endpoint, &tx, &mut quiet).await;
            });
        }
        let body = vec![0x02, 0x00, 0x00, 0x00, 0xab, 0xcd];
        let rx = Arc::new(tokio::sync::Mutex::new(rx));
        let got = Arc::new(tokio::sync::Mutex::new(None));
        let delivered = || {
            let (rx, got) = (Arc::clone(&rx), Arc::clone(&got));
            async move {
                match tokio::time::timeout(Duration::from_millis(200), rx.lock().await.recv()).await
                {
                    Ok(Some(b)) => {
                        *got.lock().await = Some(b);
                        true
                    }
                    _ => false,
                }
            }
        };
        assert!(
            publish_until(&mut node, notification("rawtx", &body, 7), delivered).await,
            "no rawtx delivered"
        );
        assert_eq!(got.lock().await.as_deref(), Some(&body[..]));
    }
}
