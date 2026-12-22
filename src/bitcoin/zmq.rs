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
use std::time::Duration;
use tokio::sync::{watch, Notify};
use tracing::{debug, info, warn};
use zeromq::{Socket, SocketEvent, SocketOptions, SocketRecv, SubSocket, ZmqMessage};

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

/// Publish a tip the poll read, replacing `last_hash`. Returns whether ZMQ
/// still owes a notification for it: only when the poll was first with the
/// hash. If ZMQ had already published it the subscription works, however late
/// the poll is (its RPC waits behind a running `getblocktemplate`). The
/// poll's first reading is the tip at startup, not a missed notification.
fn poll_saw_tip(tx: &NewBlockSender, last_hash: &mut String, hash: String) -> bool {
    let new = publish_tip(tx, &hash);
    debug!("Poll: new block hash {hash} (new to the engine: {new})");
    let first_reading = last_hash.is_empty();
    *last_hash = hash;
    new && !first_reading
}

/// The block hash from a ZMQ `hashblock` body, as RPC display hex. The node
/// publishes it in display byte order, so it compares directly with
/// `getbestblockhash`.
fn hashblock_hex(body: &[u8]) -> Option<String> {
    (body.len() == 32).then(|| hex::encode(body))
}

/// Pause before re-subscribing after the ZMQ stream errors or closes.
const ZMQ_RECONNECT_SECS: u64 = 1;

/// Limit on one connect, ZMTP handshake included. While nothing listens the
/// crate retries inside this limit with a growing delay, so together with
/// `ZMQ_RECONNECT_SECS` it bounds how long after the node comes back the pool
/// is still unsubscribed: about three seconds. It also bounds a peer that
/// accepts the connection and then never sends its greeting.
const ZMQ_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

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
    /// The subscription was down or being re-established when the tip changed
    /// (the node restarted, say) and is up now. The listener logged the
    /// disconnect; there is nothing wrong with the configuration.
    Reconnected,
    /// The grace period passed with no ZMQ message.
    Silent,
}

/// What the hashblock listener and the poll share. The stamps are wall-clock
/// seconds.
#[derive(Default)]
struct ZmqHealth {
    /// The last hashblock message; 0 until one arrives. The poll uses it to
    /// tell "ZMQ delivered and I am confirming" from "ZMQ is silently dead
    /// and I am the only thing noticing blocks".
    last_seen: AtomicU64,
    /// When the live subscription was set up; 0 while there is none.
    connected_at: AtomicU64,
    /// Tells the listener to drop its socket and subscribe again. The poll
    /// fires it at a `Silent` verdict: a half-open connection never reports
    /// an error, so nothing else would end it.
    resubscribe: Notify,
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

fn zmq_verdict(
    zmq_last_seen: u64,
    connected_at: u64,
    observed_at: u64,
    now: u64,
    slack: u64,
) -> ZmqVerdict {
    // A message stamped up to `slack` seconds before the poll's observation is
    // the notification for this tip change, not a stale one: the poll cannot
    // notice a block sooner than ZMQ can announce it.
    if zmq_last_seen + slack >= observed_at {
        ZmqVerdict::Delivered
    } else if now.saturating_sub(observed_at) <= ZMQ_GRACE_SECS {
        ZmqVerdict::Pending
    } else if connected_at != 0 && connected_at + slack >= observed_at {
        // Same slack: the block may have connected up to one poll interval
        // before the poll saw it, so a subscription this young can have
        // missed it.
        ZmqVerdict::Reconnected
    } else {
        ZmqVerdict::Silent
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

    let health = Arc::new(ZmqHealth::default());

    // ZMQ listener, with reconnect. A transient receive error must not retire
    // ZMQ for the process lifetime.
    {
        let tx = tx.clone();
        let health = Arc::clone(&health);
        tokio::spawn(async move {
            let mut quiet = false;
            loop {
                let ended = run_zmq_listener(&endpoint, &tx, &health, &mut quiet).await;
                health.connected_at.store(0, Ordering::Relaxed);
                if let Err(e) = ended {
                    report_failure(&mut quiet, "ZMQ listener", &e);
                }
                tokio::time::sleep(Duration::from_secs(ZMQ_RECONNECT_SECS)).await;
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
        tokio::spawn(run_poll_fallback(rpc, poll_interval_ms, tx, health));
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
            tokio::time::sleep(Duration::from_secs(ZMQ_RECONNECT_SECS)).await;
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

/// A connected SUB socket with one subscription, good for one connection.
///
/// The crate would reconnect by itself, but its retry delay grows to 30 s (a
/// node back from a restart stays unheard that long) and its reconnect has no
/// handshake timeout, so one peer that accepts and says nothing ends it for
/// good, with `recv` waiting forever. So a disconnect is an error here, the
/// caller drops the socket (which stops the crate's reconnect task) and its
/// loop subscribes again.
struct Subscription {
    sub: SubSocket,
    events: futures_channel::mpsc::Receiver<SocketEvent>,
}

impl Subscription {
    /// Connect to `endpoint` and subscribe to `topic`. The connect completes
    /// the ZMTP handshake before it returns; with nothing listening it errors
    /// after `ZMQ_CONNECT_TIMEOUT`.
    async fn open(endpoint: &str, topic: &str) -> anyhow::Result<Self> {
        let mut options = SocketOptions::default();
        options.connect_timeout(ZMQ_CONNECT_TIMEOUT);
        let mut sub = SubSocket::with_options(options);
        // Before the connect, so no disconnect can be missed.
        let events = sub.monitor();
        sub.connect(endpoint).await?;
        sub.subscribe(topic).await?;
        Ok(Self { sub, events })
    }

    /// The next message, or an error once the publisher is gone.
    async fn recv(&mut self) -> anyhow::Result<ZmqMessage> {
        let Self { sub, events } = self;
        let disconnected = async {
            loop {
                match events.recv().await {
                    Ok(SocketEvent::Disconnected(_)) | Err(_) => return,
                    Ok(_) => {}
                }
            }
        };
        tokio::select! {
            // Messages first: what arrived before the disconnect still counts.
            biased;
            msg = sub.recv() => msg.map_err(|e| anyhow::anyhow!("ZMQ receive error: {e}")),
            () = disconnected => Err(anyhow::anyhow!("the publisher disconnected")),
        }
    }
}

async fn run_rawtx_listener(
    endpoint: &str,
    tx: &tokio::sync::mpsc::Sender<Vec<u8>>,
    quiet: &mut bool,
) -> anyhow::Result<()> {
    let mut sub = Subscription::open(endpoint, "rawtx").await?;
    *quiet = false;
    info!("ZMQ rawtx listener connected to {endpoint}");
    let mut dropped: u64 = 0;
    loop {
        let msg = sub.recv().await?;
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
    tx: &NewBlockSender,
    health: &ZmqHealth,
    quiet: &mut bool,
) -> anyhow::Result<()> {
    let mut sub = Subscription::open(endpoint, "hashblock").await?;
    health.connected_at.store(now_secs(), Ordering::Relaxed);
    *quiet = false;
    info!("ZMQ listener connected to {endpoint}");
    let mut seq: u64 = 0;

    loop {
        let msg = tokio::select! {
            msg = sub.recv() => msg?,
            () = health.resubscribe.notified() => {
                anyhow::bail!("connected, but a new block was not announced")
            }
        };
        seq += 1;
        health.last_seen.store(now_secs(), Ordering::Relaxed);
        // [topic, body, sequence]
        match msg.get(1).and_then(|body| hashblock_hex(body)) {
            Some(hash) => {
                let new = publish_tip(tx, &hash);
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
    health: Arc<ZmqHealth>,
) {
    info!("Starting RPC tip poll ({}ms interval)", poll_interval_ms);
    let mut last_hash = String::new();
    let interval = Duration::from_millis(poll_interval_ms);
    // A tip change the poll saw first, awaiting ZMQ's own notification.
    let mut awaiting_zmq: Option<u64> = None;

    loop {
        if let Some(observed_at) = awaiting_zmq {
            match zmq_verdict(
                health.last_seen.load(Ordering::Relaxed),
                health.connected_at.load(Ordering::Relaxed),
                observed_at,
                now_secs(),
                poll_slack_secs(poll_interval_ms),
            ) {
                ZmqVerdict::Pending => {}
                ZmqVerdict::Delivered => awaiting_zmq = None,
                ZmqVerdict::Reconnected => {
                    awaiting_zmq = None;
                    debug!("Tip changed while the ZMQ subscription was down; the poll covered it");
                }
                ZmqVerdict::Silent => {
                    awaiting_zmq = None;
                    metrics::rpc_fallback_used();
                    if health.connected_at.load(Ordering::Relaxed) != 0 {
                        health.resubscribe.notify_one();
                    }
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
                    // Give ZMQ a grace period to deliver before concluding
                    // anything; the verdict is taken at the top of the loop.
                    // The engine is signalled regardless, so a lagging or dead
                    // subscription costs no job latency.
                    if poll_saw_tip(&tx, &mut last_hash, hash) && awaiting_zmq.is_none() {
                        awaiting_zmq = Some(now_secs());
                    }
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
        hashblock_hex, poll_saw_tip, poll_slack_secs, publish_tip, zmq_verdict, ZmqVerdict,
        ZMQ_GRACE_SECS,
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
    fn a_late_poll_does_not_doubt_a_block_zmq_announced() {
        let (tx, _rx) = tokio::sync::watch::channel(String::new());
        let mut last = String::new();
        assert!(
            !poll_saw_tip(&tx, &mut last, TIP_A.into()),
            "the tip at startup is not a missed notification"
        );
        // ZMQ announces B. The poll, stuck behind a slow RPC, sees it later,
        // however many seconds later.
        assert!(publish_tip(&tx, TIP_B));
        assert!(!poll_saw_tip(&tx, &mut last, TIP_B.into()));
        // The poll is first with the next tip: now ZMQ has to show up.
        assert!(poll_saw_tip(&tx, &mut last, TIP_A.into()));
        assert_eq!(last, TIP_A);
    }

    #[test]
    fn hashblock_body_is_display_hex() {
        // The node publishes the hash in display order: the leading zero
        // bytes come first, as in getbestblockhash.
        let body = hex::decode(TIP_A).unwrap();
        assert_eq!(hashblock_hex(&body).as_deref(), Some(TIP_A));
        assert_eq!(hashblock_hex(&body[..31]), None);
    }

    /// A subscription set up long before any tip change below.
    const UP: u64 = 100;

    /// Slack for the default 1000 ms poll.
    const SLACK: u64 = 2;

    #[test]
    fn zmq_beating_the_poll_is_delivered() {
        // Same second, whichever came first.
        assert_eq!(
            zmq_verdict(1_000, UP, 1_000, 1_000, SLACK),
            ZmqVerdict::Delivered
        );
        // The block connected at t=999.9: ZMQ stamped 999, the poll's next tick
        // noticed at t=1000.1 and stamped 1000. ZMQ delivered *first*, so this
        // is the subscription working, not failing. Asserting Pending here is
        // what made the warning fire on roughly half of all blocks.
        assert_eq!(
            zmq_verdict(999, UP, 1_000, 1_000, SLACK),
            ZmqVerdict::Delivered
        );
        assert_eq!(
            zmq_verdict(999, UP, 1_000, 1_000 + ZMQ_GRACE_SECS + 1, SLACK),
            ZmqVerdict::Delivered,
            "and it stays delivered once the grace has elapsed"
        );
    }

    #[test]
    fn zmq_lagging_the_poll_inside_the_grace_is_delivered() {
        // The poll won the race at t=1000; ZMQ delivered at t=1003. Before it
        // did, the verdict must stay pending, never silent.
        assert_eq!(
            zmq_verdict(400, UP, 1_000, 1_002, SLACK),
            ZmqVerdict::Pending
        );
        assert_eq!(
            zmq_verdict(1_003, UP, 1_000, 1_004, SLACK),
            ZmqVerdict::Delivered
        );
    }

    #[test]
    fn no_zmq_message_after_the_grace_is_silent() {
        let observed = 1_000;
        assert_eq!(
            zmq_verdict(400, UP, observed, observed + ZMQ_GRACE_SECS, SLACK),
            ZmqVerdict::Pending,
            "the boundary second is still inside the grace"
        );
        assert_eq!(
            zmq_verdict(400, UP, observed, observed + ZMQ_GRACE_SECS + 1, SLACK),
            ZmqVerdict::Silent
        );
        // Never delivered at all since boot (last_seen 0) is the same case.
        assert_eq!(
            zmq_verdict(0, UP, observed, observed + ZMQ_GRACE_SECS + 1, SLACK),
            ZmqVerdict::Silent
        );
    }

    #[test]
    fn a_block_missed_while_reconnecting_is_not_silence() {
        let observed = 1_000;
        let late = observed + ZMQ_GRACE_SECS + 1;
        // The node restarted: the poll saw the block, the subscription came
        // back three seconds later. Nothing is misconfigured.
        assert_eq!(
            zmq_verdict(400, 1_003, observed, late, SLACK),
            ZmqVerdict::Reconnected
        );
        // Back just before the poll noticed: the block may predate it.
        assert_eq!(
            zmq_verdict(400, 999, observed, late, SLACK),
            ZmqVerdict::Reconnected
        );
        // Up well before the block, and quiet: that is a dead subscription.
        assert_eq!(
            zmq_verdict(400, 997, observed, late, SLACK),
            ZmqVerdict::Silent
        );
        // Still down after the grace: the operator should hear about it.
        assert_eq!(
            zmq_verdict(400, 0, observed, late, SLACK),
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
            zmq_verdict(995, UP, 1_000, 1_020, slack),
            ZmqVerdict::Delivered,
            "ZMQ spoke one poll interval before the poll noticed"
        );
        // A genuinely dead subscription is still caught at any interval.
        assert_eq!(
            zmq_verdict(900, UP, 1_000, 1_020, slack),
            ZmqVerdict::Silent
        );
    }
}

/// The listeners against a real in-process publisher, framed as Bitcoin Core
/// frames its notifications: topic, body, 4-byte little-endian sequence.
#[cfg(test)]
mod live {
    use super::{run_rawtx_listener, run_zmq_listener, Subscription, ZmqHealth};
    use bytes::Bytes;
    use std::sync::Arc;
    use std::time::{Duration, Instant};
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
        let health = Arc::new(ZmqHealth::default());
        {
            let endpoint = endpoint.clone();
            let health = Arc::clone(&health);
            tokio::spawn(async move {
                let mut quiet = false;
                loop {
                    let _ = run_zmq_listener(&endpoint, &tx, &health, &mut quiet).await;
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
        assert_ne!(
            health.last_seen.load(std::sync::atomic::Ordering::Relaxed),
            0
        );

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

    /// Publish until `sub` gets a message, and return it.
    async fn first_message(node: &mut PubSocket, sub: &mut Subscription) -> ZmqMessage {
        let msg = notification("hashblock", &[0x33; 32], 0);
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                node.send(msg.clone()).await.unwrap();
                if let Ok(m) = tokio::time::timeout(Duration::from_millis(200), sub.recv()).await {
                    return m.unwrap();
                }
            }
        })
        .await
        .expect("nothing delivered")
    }

    /// A disconnect ends the subscription, so the pool's loop reconnects at
    /// its own pace instead of the crate's, whose delay grows to 30 s.
    #[tokio::test]
    async fn a_lost_publisher_is_an_error_at_once() {
        let endpoint = free_endpoint();
        let mut node = bind(&endpoint).await;
        let mut sub = Subscription::open(&endpoint, "hashblock").await.unwrap();
        // One delivery first: a publisher dropped before it has registered
        // the subscriber leaves the connection open.
        first_message(&mut node, &mut sub).await;
        drop(node);
        let err = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                // A second copy of the message may still be in flight.
                if let Err(e) = sub.recv().await {
                    return e.to_string();
                }
            }
        })
        .await
        .expect("the disconnect went unnoticed");
        assert!(err.contains("disconnected"), "{err}");
    }

    /// A proxy whose backend is down accepts and then says nothing.
    #[tokio::test]
    async fn a_peer_that_never_greets_does_not_hold_the_listener() {
        let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("tcp://{}", silent.local_addr().unwrap());
        let started = Instant::now();
        let opened = tokio::time::timeout(
            super::ZMQ_CONNECT_TIMEOUT * 2,
            Subscription::open(&endpoint, "hashblock"),
        )
        .await
        .expect("the handshake has no time limit");
        assert!(opened.is_err());
        assert!(started.elapsed() >= super::ZMQ_CONNECT_TIMEOUT);
    }

    /// A half-open connection never errors; the poll's request ends it.
    #[tokio::test]
    async fn the_poll_can_make_a_silent_listener_resubscribe() {
        let endpoint = free_endpoint();
        let _node = bind(&endpoint).await;
        let (tx, _rx) = watch::channel(String::new());
        let health = ZmqHealth::default();
        health.resubscribe.notify_one();
        let mut quiet = false;
        let ended = tokio::time::timeout(
            Duration::from_secs(10),
            run_zmq_listener(&endpoint, &tx, &health, &mut quiet),
        )
        .await
        .expect("the listener ignored the request");
        assert!(ended.is_err());
        assert!(!quiet, "it did connect first");
    }

    /// libzmq accepted ipc:// endpoints, so 1.x has to.
    #[cfg(unix)]
    #[tokio::test]
    async fn ipc_endpoints_work() {
        let path = std::env::temp_dir().join(format!("solo-pool-zmq-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let endpoint = format!("ipc://{}", path.display());
        let mut node = bind(&endpoint).await;
        let mut sub = Subscription::open(&endpoint, "hashblock").await.unwrap();
        let got = first_message(&mut node, &mut sub).await;
        assert_eq!(got.get(1).unwrap().as_ref(), [0x33; 32]);
        let _ = std::fs::remove_file(&path);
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
