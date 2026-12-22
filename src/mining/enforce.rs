//! mining/enforce.rs
//!
//! Template policy, enforce mode (experimental, `[template_policy]`).
//!
//! The pool keeps declined transactions out of the blocks it mines by asking
//! the node to skip them: `prioritisetransaction` with a large negative fee
//! delta gives a transaction a negative effective feerate, so the node's
//! block builder never selects it and fills the space with the next-best
//! transactions. The coinbase value stays the sum of the real fees, so the
//! template needs no adjusting. Nothing here rewrites a template.
//!
//! What this module does:
//!
//! - Learns about declined transactions three ways: from templates that
//!   still hold one (the engine reports them), from the node's ZMQ `rawtx`
//!   feed when it is configured, and from a sweep of the mempool at start,
//!   after a node restart and periodically.
//! - Sets one distinctive delta per transaction (`POOL_FEE_DELTA`), never
//!   twice, in batches, and holds them for a moment after a new tip.
//! - Keeps the node's `getprioritisedtransactions` as the record: rebuilds
//!   its own set from it, cancels its deltas on transactions that left the
//!   mempool unmined, and notices a node restart through `uptime`.
//! - Checks that the node honours the deltas. A deprioritised transaction
//!   still in a template fetched more than GBT's cache window after its
//!   delta was set, while the node still lists the delta, means the node is
//!   ignoring it (a Knots or Roots priority area, gotcha 1 in the design).
//!   When that persists, enforce mode stops: the deltas are cancelled and the
//!   pool mines the node's template as it is, with a warning on the
//!   dashboard.
//! - Releases a delta when a fresh classification finds the transaction no
//!   longer declined (the rules were loosened between runs).
//!
//! When in doubt the pool includes. A transaction that cannot be fetched or
//! decoded gets no delta, nor does one the node refuses a delta for (Core
//! refuses for a transaction with dust outputs); a template is held at one
//! tip for at most `MAX_HOLD`, so miners keep getting fresh jobs; and at a new tip a template that still holds a
//! declined transaction is mined as it is rather than replaced with an empty
//! block: a declined transaction slipping into a block is acceptable,
//! keeping payments out is not.
//!
//! The engine never waits on this module's RPC calls: they run on an
//! `RpcClient` of their own, on this module's task.
//!
//! Design: docs/design/template-policy.md ("Mechanism", "Delta bookkeeping",
//! "Checking that the node honours the deltas", "Decided").

use std::{
    collections::{HashMap, HashSet},
    str::FromStr,
    sync::Arc,
    time::{Duration, Instant},
};

use bitcoin::{consensus::deserialize, Transaction, Txid};
use parking_lot::Mutex;
use serde::Serialize;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use tx_datacarrier_policy::{check, Rules};

use crate::{
    bitcoin::rpc::{PrioritisedEntry, RpcClient},
    metrics,
    stats::PoolStats,
};

/// The fee delta the pool sets, in sats. Distinctive, so the pool can tell
/// its own deltas from any the operator set by hand. Far below zero on
/// purpose: a delta that left the modified fee near zero would let a paying
/// child pull its parent back into the template (design, "Delta size").
pub const POOL_FEE_DELTA: i64 = -1_000_000_003;

/// Knots also takes a priority delta, and its coin-age priority area ignores
/// fee deltas (gotcha 1). Sent with every fee delta on Knots, with the fee
/// delta's sign, so a cancelling call undoes both. Core and Roots take a
/// dummy argument there that must be 0.
const KNOTS_PRIORITY_DELTA: f64 = -1e17;

/// How long `getblocktemplate` may keep serving a cached template after a
/// mempool change while the tip stays put (`rpc/mining.cpp` in Core v31.1).
/// The node compares whole seconds (`GetTime() - time_start > 5`), so a
/// template built at 100.0 s can still be served at 105.9 s.
pub const GBT_CACHE_WINDOW: Duration = Duration::from_secs(5);

/// The cache window plus the node's whole-second rounding, with a margin: a
/// delta older than this whose transaction is still in a fresh template is
/// one the node may be ignoring.
const IGNORED_AFTER: Duration = Duration::from_secs(7);

/// When the engine fetches again after a template that still held a declined
/// transaction: past the cache window and its rounding, so the refetch can
/// see deltas set since.
pub const REFETCH_AFTER: Duration = Duration::from_millis(6_500);

/// The longest a dirty template is held at one tip. While a template is
/// held, miners get no new job, and some firmware (Avalon Nano 3 and 3S on
/// 2025 releases) stops hashing a few minutes after its last job update.
/// Past this the dirty template is mined as it is, so a declined
/// transaction that will not leave the template can never freeze the pool.
/// Long enough for a delta to be set and clear GBT's cache window several
/// times over, and no longer than the engine's ntime refresh.
pub const MAX_HOLD: Duration = Duration::from_secs(30);

/// JSON-RPC error code for a node that is still starting
/// (`RPC_IN_WARMUP`). Every call fails with it, so it is not a refusal of
/// one transaction.
const RPC_IN_WARMUP: i32 = -28;

/// No delta calls for this long after a new tip: the template refresh and
/// block propagation matter most then, and `prioritisetransaction` takes the
/// node's main lock.
const NEW_TIP_HOLD: Duration = Duration::from_secs(2);

const FLUSH_EVERY: Duration = Duration::from_millis(250);
/// Delta calls per blocking batch; the hold is checked between batches.
const FLUSH_BATCH: usize = 200;
const RECONCILE_EVERY: Duration = Duration::from_secs(60);
const SWEEP_EVERY_WITH_RAWTX: Duration = Duration::from_secs(300);
/// Without `rawtx` the sweep is the only way to see a new arrival before it
/// reaches a template, so it runs often. It fetches only transactions it has
/// not classified yet.
const SWEEP_EVERY_WITHOUT_RAWTX: Duration = Duration::from_secs(30);
/// `getrawtransaction` calls per blocking batch during a sweep.
const SWEEP_BATCH: usize = 500;
/// Verification rounds in a row that found a delta the node holds and
/// ignores before enforce mode stops.
const IGNORED_ROUNDS_LIMIT: u32 = 3;
/// Retry interval while the node cannot be reached at start.
const START_RETRY: Duration = Duration::from_secs(5);

/// Capacity of the `rawtx` queue. A full queue drops messages; the sweep
/// picks up anything missed.
pub const RAWTX_QUEUE: usize = 20_000;

/// Stats-database key recording that enforce mode has run, so the boot
/// cleanup in other modes knows there may be deltas to cancel.
pub const MARKER_KEY: &str = "template_policy_enforce_used";

/// Whether a node delta is the pool's: any non-zero multiple of
/// `POOL_FEE_DELTA`. A multiple other than one means a delta was set twice
/// (two pool processes, or a restart before the reconcile); the whole amount
/// is still the pool's to cancel.
pub fn is_pool_delta(fee_delta: i64) -> bool {
    fee_delta != 0 && fee_delta % POOL_FEE_DELTA == 0
}

/// The priority delta to send with `fee_delta`: Knots' priority delta scaled
/// by the same multiple of the pool's delta, 0 elsewhere.
fn priority_for(knots: bool, fee_delta: i64) -> f64 {
    if knots {
        KNOTS_PRIORITY_DELTA * (fee_delta / POOL_FEE_DELTA) as f64
    } else {
        0.0
    }
}

/// Whether a failed `prioritisetransaction` was the node refusing this one
/// transaction (it answered with an error object, such as Core's -8 for a
/// transaction with dust outputs), as opposed to the node being unreachable
/// or still starting, which the next flush retries.
fn is_refusal(e: &crate::error::PoolError) -> bool {
    match e {
        crate::error::PoolError::Rpc(bitcoincore_rpc::Error::JsonRpc(
            bitcoincore_rpc::jsonrpc::Error::Rpc(r),
        )) => r.code != RPC_IN_WARMUP,
        _ => false,
    }
}

/// What the engine should do with a template that holds a declined
/// transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Unchanged tip: do not mine it. Keep the current job and fetch again
    /// after `REFETCH_AFTER`.
    Hold,
    /// New tip (or no job yet): mine it as it is, so miners move to the new
    /// tip with every payment in the template, and fetch again after
    /// `REFETCH_AFTER` for a clean one. The declined transactions in it may
    /// be mined.
    MineAndRefetch,
    /// Enforce mode has stopped; mine the node's template as it is.
    Mine,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Status {
    /// Reaching the node, reconciling and sweeping for the first time.
    Starting,
    Active,
    /// Stopped for good (until restart), with the reason.
    Refused(String),
}

/// Enforce mode's state, for `/stats` and the dashboard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EnforceSnapshot {
    /// "starting", "active" or "refused".
    pub status: &'static str,
    /// Why enforce mode stopped, when it did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refused_reason: Option<String>,
    /// The node the deltas are on (its subversion). Deltas are node-global:
    /// anything else building blocks from this node gets the same filter.
    pub node: String,
    /// Whether the ZMQ `rawtx` feed is configured.
    pub rawtx: bool,
    /// The pool's deltas the node currently holds, as far as the pool knows.
    pub deltas_active: u64,
    /// Deltas set since start.
    pub deltas_set_total: u64,
    /// Deltas cancelled since start (transactions that left the mempool
    /// unmined, and every delta when enforce mode stops).
    pub deltas_cancelled_total: u64,
    /// Deprioritised transactions found in a template after the cache window
    /// while the node still held their delta.
    pub delta_ignored_total: u64,
    /// Templates not mined because they held a declined transaction.
    pub templates_held_total: u64,
    /// Jobs sent at a new tip from a template that still held declined
    /// transactions: those transactions could be in a block the pool mines.
    pub dirty_tip_jobs_total: u64,
    /// Declined transactions the node refused a delta for (Core refuses one
    /// for a transaction with dust outputs). They stay eligible for the
    /// node's templates, so they can be in a block the pool mines.
    pub deltas_refused_total: u64,
    /// `deltas_active` split by the rule each transaction broke, largest
    /// first. Deltas adopted from the node after a restart have no recorded
    /// rule and count under "adopted".
    pub kept_out_by_rule: Vec<KeptOut>,
}

/// One rule's share of the deprioritised transactions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KeptOut {
    pub rule: &'static str,
    pub txs: u64,
}

/// The rule label for a delta adopted from the node's record.
pub const ADOPTED: &str = "adopted";

#[derive(Default)]
struct State {
    status: Option<Status>,
    node: String,
    knots: bool,
    last_uptime: u64,
    /// The pool's deltas on the node: txid -> when the delta was set (or,
    /// after a reconcile, a time older than the cache window).
    deprioritised: HashMap<Txid, Instant>,
    /// Transactions already classified, declined or not, so neither `rawtx`
    /// nor the sweep looks at one twice. Pruned to the mempool by the sweep.
    seen: HashSet<Txid>,
    /// Declined transactions waiting for their delta.
    pending: HashSet<Txid>,
    /// Deprioritised transactions the rules no longer decline, waiting for
    /// their delta to be cancelled.
    release: HashSet<Txid>,
    /// The rule each declined transaction broke, for the dashboard. Pruned
    /// with `seen`.
    rule_of: HashMap<Txid, &'static str>,
    /// Deprioritised transactions found in a template after the cache
    /// window, waiting to be checked against the node's own list.
    suspects: HashSet<Txid>,
    /// Declined transactions the node refused a delta for. Never queued
    /// again and never a reason to hold a template. Pruned with `seen`.
    unenforceable: HashSet<Txid>,
    /// When the engine first held a template at the current tip, cleared by
    /// a clean template or a new tip. See `MAX_HOLD`.
    held_since: Option<Instant>,
    /// Whether the current `MAX_HOLD` expiry has been logged.
    hold_expired_logged: bool,
    ignored_rounds: u32,
    last_tip: Option<Instant>,
    sweep_requested: bool,
    deltas_set_total: u64,
    deltas_cancelled_total: u64,
    delta_ignored_total: u64,
    templates_held_total: u64,
    dirty_tip_jobs_total: u64,
    deltas_refused_total: u64,
}

pub struct Enforcer {
    rules: Rules,
    /// The policy's own client: none of its calls queue behind the engine's
    /// `getblocktemplate` or a `submitblock`.
    rpc: Arc<RpcClient>,
    stats: Arc<PoolStats>,
    rawtx: bool,
    state: Mutex<State>,
}

impl Enforcer {
    pub fn new(rules: Rules, rpc: Arc<RpcClient>, stats: Arc<PoolStats>, rawtx: bool) -> Self {
        Self {
            rules,
            rpc,
            stats,
            rawtx,
            state: Mutex::new(State {
                status: Some(Status::Starting),
                ..State::default()
            }),
        }
    }

    fn status(&self) -> Status {
        self.state.lock().status.clone().unwrap_or(Status::Starting)
    }

    /// False once enforce mode has stopped.
    pub fn active(&self) -> bool {
        !matches!(self.status(), Status::Refused(_))
    }

    pub fn snapshot(&self) -> EnforceSnapshot {
        let s = self.state.lock();
        let (status, refused_reason) = match s.status.clone().unwrap_or(Status::Starting) {
            Status::Starting => ("starting", None),
            Status::Active => ("active", None),
            Status::Refused(why) => ("refused", Some(why)),
        };
        EnforceSnapshot {
            status,
            refused_reason,
            node: s.node.clone(),
            rawtx: self.rawtx,
            deltas_active: s.deprioritised.len() as u64,
            deltas_set_total: s.deltas_set_total,
            deltas_cancelled_total: s.deltas_cancelled_total,
            delta_ignored_total: s.delta_ignored_total,
            templates_held_total: s.templates_held_total,
            dirty_tip_jobs_total: s.dirty_tip_jobs_total,
            deltas_refused_total: s.deltas_refused_total,
            kept_out_by_rule: kept_out_by_rule(&s),
        }
    }

    /// A new tip went out to miners: hold delta calls for a moment.
    pub fn note_new_tip(&self) {
        self.state.lock().last_tip = Some(Instant::now());
    }

    /// A template with nothing declined: the deltas are working.
    pub fn note_clean_template(&self) {
        let mut s = self.state.lock();
        s.suspects.clear();
        s.held_since = None;
    }

    /// A template fetched at `fetched_at` holds the declined transactions
    /// `roots` (the rule breakers; descendants need no delta of their own).
    /// Queues a delta for each that has none, marks the ones whose delta is
    /// older than the cache window for a check against the node, and says
    /// what to do with the template: held at an unchanged tip while a delta
    /// could still clear it, for at most `MAX_HOLD`, and mined otherwise.
    /// `new_tip`: the template builds on a
    /// different block than the current job (or there is no job yet).
    pub fn on_dirty_template(
        &self,
        roots: &[(Txid, &'static str)],
        fetched_at: Instant,
        new_tip: bool,
    ) -> Verdict {
        let mut s = self.state.lock();
        if matches!(s.status, Some(Status::Refused(_))) {
            return Verdict::Mine;
        }
        // Whether a delta could still take a declined transaction out of
        // this template. One the node refused a delta for never leaves it.
        let mut can_clear = false;
        for (txid, rule) in roots {
            s.seen.insert(*txid);
            s.rule_of.entry(*txid).or_insert(rule);
            if s.unenforceable.contains(txid) {
                continue;
            }
            can_clear = true;
            match s.deprioritised.get(txid) {
                None => {
                    s.pending.insert(*txid);
                }
                Some(set_at) => {
                    if fetched_at
                        .checked_duration_since(*set_at)
                        .is_some_and(|age| age > IGNORED_AFTER)
                    {
                        s.suspects.insert(*txid);
                    }
                }
            }
        }
        if new_tip {
            s.held_since = None;
            s.dirty_tip_jobs_total += 1;
            metrics::template_dirty_tip_job();
            return if can_clear {
                Verdict::MineAndRefetch
            } else {
                Verdict::Mine
            };
        }
        if !can_clear {
            return Verdict::Mine;
        }
        let held_since = *s.held_since.get_or_insert(fetched_at);
        if fetched_at.saturating_duration_since(held_since) >= MAX_HOLD {
            // Logged once per tip: the next clean template or tip resets it.
            if !s.hold_expired_logged {
                info!(
                    held_secs = MAX_HOLD.as_secs(),
                    "Template policy (enforce): the template still holds declined \
                     transactions; mining it as it is so miners get fresh work"
                );
            }
            s.hold_expired_logged = true;
            return Verdict::Mine;
        }
        s.hold_expired_logged = false;
        s.templates_held_total += 1;
        metrics::template_held_back();
        Verdict::Hold
    }

    /// Start the policy task. `rawtx` carries raw transactions from the
    /// node's ZMQ `rawtx` feed, when configured.
    pub fn spawn(self: Arc<Self>, rawtx: Option<mpsc::Receiver<Vec<u8>>>) {
        tokio::spawn(self.run(rawtx));
    }

    async fn run(self: Arc<Self>, mut rawtx: Option<mpsc::Receiver<Vec<u8>>>) {
        // Reach the node and rebuild the record from it before anything else.
        loop {
            let me = self.clone();
            match tokio::task::spawn_blocking(move || me.start_blocking()).await {
                Ok(Ok(())) => break,
                Ok(Err(e)) => {
                    warn!("Template policy (enforce): cannot reach the node yet: {e}; retrying")
                }
                Err(e) => warn!("Template policy (enforce): start task failed: {e}; retrying"),
            }
            tokio::time::sleep(START_RETRY).await;
        }
        self.sweep().await;
        {
            let mut s = self.state.lock();
            if s.status == Some(Status::Starting) {
                s.status = Some(Status::Active);
            }
        }
        info!(
            deltas = self.state.lock().deprioritised.len(),
            rawtx = self.rawtx,
            "Template policy (enforce): active"
        );

        let sweep_every = if self.rawtx {
            SWEEP_EVERY_WITH_RAWTX
        } else {
            SWEEP_EVERY_WITHOUT_RAWTX
        };
        let mut flush = tokio::time::interval(FLUSH_EVERY);
        let mut reconcile = tokio::time::interval(RECONCILE_EVERY);
        let mut sweep = tokio::time::interval(sweep_every);
        for t in [&mut flush, &mut reconcile, &mut sweep] {
            t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        }
        reconcile.tick().await;
        sweep.tick().await;

        loop {
            if !self.active() {
                self.stop().await;
                return;
            }
            tokio::select! {
                msg = recv_opt(&mut rawtx) => match msg {
                    Some(raw) => self.on_rawtx(&raw),
                    None => {
                        warn!("Template policy (enforce): the rawtx feed stopped; \
                               relying on templates and the mempool sweep");
                        rawtx = None;
                    }
                },
                _ = flush.tick() => {
                    let suspects = !self.state.lock().suspects.is_empty();
                    if suspects {
                        self.blocking(|e| e.verify_suspects()).await;
                    }
                    self.flush().await;
                    let sweep_now = std::mem::take(&mut self.state.lock().sweep_requested);
                    if sweep_now {
                        self.sweep().await;
                    }
                }
                _ = reconcile.tick() => {
                    self.blocking(|e| e.reconcile()).await;
                }
                _ = sweep.tick() => self.sweep().await,
            }
        }
    }

    /// Run `f` on the blocking pool, logging an error instead of returning it.
    async fn blocking<F>(self: &Arc<Self>, f: F)
    where
        F: FnOnce(&Enforcer) -> anyhow::Result<()> + Send + 'static,
    {
        let me = self.clone();
        match tokio::task::spawn_blocking(move || f(&me)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => warn!("Template policy (enforce): {e:#}"),
            Err(e) => warn!("Template policy (enforce): task failed: {e}"),
        }
    }

    fn start_blocking(&self) -> anyhow::Result<()> {
        let node = self.rpc.subversion()?;
        let uptime = self.rpc.uptime()?;
        {
            let mut s = self.state.lock();
            s.knots = node.contains("Knots");
            s.node = node.clone();
            s.last_uptime = uptime;
        }
        if !self.stats.save_setting(MARKER_KEY, "1") && self.stats.has_store() {
            warn!(
                "Template policy (enforce): could not record in the stats database that \
                 enforce mode ran; if it is turned off later, cancel leftover deltas by \
                 hand (getprioritisedtransactions)"
            );
        }
        metrics::keep_enforce_series_alive();
        let entries = self.rpc.prioritised_transactions()?;
        self.apply_node_record(&entries, true);
        info!(node = %node, "Template policy (enforce): deltas on this node keep declined \
              transactions out of its templates, for every client of its getblocktemplate");
        Ok(())
    }

    /// Bring the pool's record in line with the node's list: adopt the pool
    /// deltas the node holds for mempool transactions, cancel the ones whose
    /// transaction left the mempool, and forget what the node no longer
    /// lists (mined, or lost in a node restart). Forgotten transactions are
    /// classified again by the next sweep.
    fn apply_node_record(&self, entries: &[PrioritisedEntry], adopt: bool) {
        let knots = self.state.lock().knots;
        let mut listed: HashSet<Txid> = HashSet::new();
        let mut cancel: Vec<(String, i64)> = Vec::new();
        for e in entries.iter().filter(|e| is_pool_delta(e.fee_delta)) {
            let Ok(txid) = Txid::from_str(&e.txid) else {
                continue;
            };
            if e.in_mempool {
                listed.insert(txid);
            } else {
                cancel.push((e.txid.clone(), e.fee_delta));
            }
        }

        let cancelled = cancel_deltas(&self.rpc, knots, &cancel);

        let mut s = self.state.lock();
        // An old instant, so the ignored check applies at once to adopted
        // deltas: they were set before this process started.
        let long_ago = Instant::now()
            .checked_sub(IGNORED_AFTER * 2)
            .unwrap_or_else(Instant::now);
        let forgotten: Vec<Txid> = s
            .deprioritised
            .keys()
            .filter(|t| !listed.contains(*t))
            .copied()
            .collect();
        for t in &forgotten {
            s.deprioritised.remove(t);
            s.seen.remove(t);
            s.rule_of.remove(t);
        }
        if adopt {
            // Not marked seen: the first sweep classifies them again, which
            // records the rule each broke for the dashboard.
            for t in &listed {
                s.deprioritised.entry(*t).or_insert(long_ago);
            }
        }
        s.deltas_cancelled_total += cancelled;
        metrics::template_deltas_cancelled(cancelled);
        metrics::template_deltas_active(s.deprioritised.len() as u64);
        if !forgotten.is_empty() {
            debug!(
                forgotten = forgotten.len(),
                "Template policy (enforce): the node no longer lists some deltas"
            );
        }
    }

    /// Periodic: notice a node restart, then reconcile.
    fn reconcile(&self) -> anyhow::Result<()> {
        metrics::keep_enforce_series_alive();
        let uptime = self.rpc.uptime()?;
        let restarted = {
            let mut s = self.state.lock();
            let restarted = uptime < s.last_uptime;
            s.last_uptime = uptime;
            restarted
        };
        let entries = self.rpc.prioritised_transactions()?;
        // After a node restart the record is rebuilt from scratch: deltas the
        // node lost are forgotten and their transactions classified again.
        self.apply_node_record(&entries, true);
        if restarted {
            info!(
                "Template policy (enforce): the node restarted; rebuilt the delta record \
                   from it and sweeping its mempool"
            );
            self.state.lock().sweep_requested = true;
        }
        Ok(())
    }

    /// Check the suspects against the node. A suspect the node no longer
    /// lists lost its delta (a node restart, `-persistmempool=0`): it gets a
    /// new one. A suspect the node still lists is being ignored.
    fn verify_suspects(&self) -> anyhow::Result<()> {
        let entries = self.rpc.prioritised_transactions()?;
        let held: HashSet<Txid> = entries
            .iter()
            .filter(|e| is_pool_delta(e.fee_delta) && e.in_mempool)
            .filter_map(|e| Txid::from_str(&e.txid).ok())
            .collect();

        let mut s = self.state.lock();
        let suspects: Vec<Txid> = s.suspects.drain().collect();
        let mut ignored = 0u64;
        for t in suspects {
            if held.contains(&t) {
                ignored += 1;
            } else {
                s.deprioritised.remove(&t);
                s.pending.insert(t);
            }
        }
        if ignored == 0 {
            s.ignored_rounds = 0;
            return Ok(());
        }
        s.delta_ignored_total += ignored;
        s.ignored_rounds += 1;
        metrics::template_delta_ignored(ignored);
        warn!(
            ignored,
            round = s.ignored_rounds,
            of = IGNORED_ROUNDS_LIMIT,
            "Template policy (enforce): the node put deprioritised transactions in a \
             template although it holds their delta"
        );
        if s.ignored_rounds >= IGNORED_ROUNDS_LIMIT {
            let why = format!(
                "the node ({}) ignores the pool's fee deltas: deprioritised transactions \
                 stayed in its templates. On Knots or Roots set blockprioritysize=0.",
                s.node
            );
            warn!(
                "Template policy (enforce): stopping enforce mode: {why} Mining the node's \
                 templates as they are."
            );
            s.status = Some(Status::Refused(why));
            metrics::template_policy_refused(true);
        }
        Ok(())
    }

    /// Classify one transaction from the `rawtx` feed.
    fn on_rawtx(&self, raw: &[u8]) {
        let Ok(tx) = deserialize::<Transaction>(raw) else {
            return;
        };
        let txid = tx.compute_txid();
        let mut s = self.state.lock();
        // A transaction already classified needs nothing. This also skips
        // the burst the node publishes for every transaction of a connected
        // block: those were in the mempool, and so classified, already.
        if !s.seen.insert(txid) {
            return;
        }
        self.record(&mut s, txid, &tx);
    }

    /// Record a fresh classification of `tx`. A declined transaction without
    /// a delta is queued for one; a deprioritised transaction the rules no
    /// longer decline is queued for release. Returns whether a delta was
    /// queued.
    fn record(&self, s: &mut State, txid: Txid, tx: &Transaction) -> bool {
        match check(tx, &self.rules, None) {
            Err(rule) => {
                s.rule_of.insert(txid, rule.reason());
                s.release.remove(&txid);
                if s.deprioritised.contains_key(&txid) || s.unenforceable.contains(&txid) {
                    false
                } else {
                    s.pending.insert(txid)
                }
            }
            Ok(()) => {
                s.rule_of.remove(&txid);
                s.pending.remove(&txid);
                if s.deprioritised.contains_key(&txid) {
                    s.release.insert(txid);
                }
                false
            }
        }
    }

    /// Cancel the deltas queued for release. A transaction the node no
    /// longer lists needs nothing; a failed call keeps the rest queued.
    fn release_deltas(&self) -> anyhow::Result<()> {
        let (knots, queued) = {
            let s = self.state.lock();
            if s.release.is_empty() {
                return Ok(());
            }
            (s.knots, s.release.clone())
        };
        let entries = self.rpc.prioritised_transactions()?;
        let held: HashMap<Txid, i64> = entries
            .iter()
            .filter(|e| is_pool_delta(e.fee_delta))
            .filter_map(|e| Some((Txid::from_str(&e.txid).ok()?, e.fee_delta)))
            .collect();
        let mut released = 0u64;
        for txid in queued {
            if let Some(&fee_delta) = held.get(&txid) {
                self.rpc.prioritise_transaction(
                    &txid.to_string(),
                    priority_for(knots, -fee_delta),
                    -fee_delta,
                )?;
                released += 1;
            }
            let mut s = self.state.lock();
            s.release.remove(&txid);
            s.deprioritised.remove(&txid);
        }
        let mut s = self.state.lock();
        s.deltas_cancelled_total += released;
        metrics::template_deltas_cancelled(released);
        metrics::template_deltas_active(s.deprioritised.len() as u64);
        if released > 0 {
            info!(
                released,
                "Template policy (enforce): cancelled deltas on transactions the rules \
                 no longer decline"
            );
        }
        Ok(())
    }

    /// Set deltas for the pending transactions, in batches, outside the hold
    /// after a new tip.
    async fn flush(self: &Arc<Self>) {
        loop {
            let batch: Vec<Txid> = {
                let mut s = self.state.lock();
                if s.pending.is_empty() {
                    return;
                }
                if s.last_tip.is_some_and(|t| t.elapsed() < NEW_TIP_HOLD) {
                    return;
                }
                let batch: Vec<Txid> = s
                    .pending
                    .iter()
                    .filter(|t| !s.deprioritised.contains_key(*t))
                    .take(FLUSH_BATCH)
                    .copied()
                    .collect();
                if batch.is_empty() {
                    s.pending.clear();
                    return;
                }
                batch
            };
            let me = self.clone();
            let failed = tokio::task::spawn_blocking(move || me.set_deltas(&batch))
                .await
                .unwrap_or(true);
            if failed {
                return;
            }
        }
    }

    /// One batch of `prioritisetransaction` calls. Returns true when the node
    /// could not be reached, so the caller stops for this tick.
    fn set_deltas(&self, batch: &[Txid]) -> bool {
        let knots = self.state.lock().knots;
        for txid in batch {
            match self.rpc.prioritise_transaction(
                &txid.to_string(),
                priority_for(knots, POOL_FEE_DELTA),
                POOL_FEE_DELTA,
            ) {
                Ok(()) => {
                    let mut s = self.state.lock();
                    s.pending.remove(txid);
                    s.deprioritised.insert(*txid, Instant::now());
                    s.deltas_set_total += 1;
                    metrics::template_deltas_set(1);
                    metrics::template_deltas_active(s.deprioritised.len() as u64);
                    debug!(%txid, "Template policy (enforce): deprioritised");
                }
                Err(e) if is_refusal(&e) => {
                    // The node answered for this transaction alone: asking
                    // again gets the same answer. Include it and go on.
                    let mut s = self.state.lock();
                    s.pending.remove(txid);
                    s.unenforceable.insert(*txid);
                    s.deltas_refused_total += 1;
                    metrics::template_delta_refused();
                    warn!(
                        %txid,
                        "Template policy (enforce): the node refused a delta ({e}); \
                         the transaction stays eligible for its templates"
                    );
                }
                Err(e) => {
                    warn!("Template policy (enforce): prioritisetransaction failed: {e}");
                    return true;
                }
            }
        }
        false
    }

    /// Classify every mempool transaction not classified yet, in batches,
    /// setting deltas between batches.
    async fn sweep(self: &Arc<Self>) {
        let rpc = self.rpc.clone();
        let mempool = match tokio::task::spawn_blocking(move || rpc.raw_mempool()).await {
            Ok(Ok(m)) => m,
            Ok(Err(e)) => {
                warn!("Template policy (enforce): mempool sweep: getrawmempool failed: {e}");
                return;
            }
            Err(e) => {
                warn!("Template policy (enforce): mempool sweep task failed: {e}");
                return;
            }
        };
        let in_mempool: HashSet<Txid> = mempool
            .iter()
            .filter_map(|t| Txid::from_str(t).ok())
            .collect();
        let todo: Vec<Txid> = {
            let mut s = self.state.lock();
            s.seen.retain(|t| in_mempool.contains(t));
            s.rule_of.retain(|t, _| in_mempool.contains(t));
            s.unenforceable.retain(|t| in_mempool.contains(t));
            in_mempool
                .iter()
                .filter(|t| !s.seen.contains(*t))
                .copied()
                .collect()
        };
        let started = Instant::now();
        let total = todo.len();
        let mut declined = 0usize;
        for chunk in todo.chunks(SWEEP_BATCH) {
            let me = self.clone();
            let chunk = chunk.to_vec();
            declined += tokio::task::spawn_blocking(move || me.classify_fetched(&chunk))
                .await
                .unwrap_or(0);
            self.flush().await;
        }
        self.blocking(|e| e.release_deltas()).await;
        if total > 0 {
            info!(
                classified = total,
                declined,
                ms = started.elapsed().as_millis() as u64,
                "Template policy (enforce): mempool sweep"
            );
        }
    }

    /// Fetch and classify a batch of mempool transactions. Returns how many
    /// were declined.
    fn classify_fetched(&self, txids: &[Txid]) -> usize {
        let mut declined = 0;
        for txid in txids {
            // A transaction that left the mempool in the meantime fails to
            // fetch; it is marked seen anyway and pruned by the next sweep.
            let raw = self.rpc.raw_transaction(&txid.to_string()).ok();
            let tx = raw.and_then(|r| deserialize::<Transaction>(&r).ok());
            let mut s = self.state.lock();
            s.seen.insert(*txid);
            if let Some(tx) = tx {
                if self.record(&mut s, *txid, &tx) {
                    declined += 1;
                }
            }
        }
        declined
    }

    /// Enforce mode stopped: cancel every pool delta so the node is left as
    /// it was.
    async fn stop(self: &Arc<Self>) {
        let me = self.clone();
        let res = tokio::task::spawn_blocking(move || {
            let knots = me.state.lock().knots;
            let cancelled = cancel_pool_deltas(&me.rpc, knots)?;
            let mut s = me.state.lock();
            s.deprioritised.clear();
            s.pending.clear();
            s.release.clear();
            s.rule_of.clear();
            s.deltas_cancelled_total += cancelled;
            metrics::template_deltas_cancelled(cancelled);
            metrics::template_deltas_active(0);
            Ok::<u64, crate::error::PoolError>(cancelled)
        })
        .await;
        match res {
            Ok(Ok(n)) => info!(cancelled = n, "Template policy (enforce): deltas cancelled"),
            Ok(Err(e)) => warn!(
                "Template policy (enforce): cancelling the deltas failed: {e}; they are \
                 cancelled at the next start with the policy off or in observe mode"
            ),
            Err(e) => warn!("Template policy (enforce): cancel task failed: {e}"),
        }
    }
}

/// Count the deprioritised transactions by rule, largest first, ties by name.
fn kept_out_by_rule(s: &State) -> Vec<KeptOut> {
    let mut counts: HashMap<&'static str, u64> = HashMap::new();
    for txid in s.deprioritised.keys() {
        *counts
            .entry(s.rule_of.get(txid).copied().unwrap_or(ADOPTED))
            .or_default() += 1;
    }
    let mut out: Vec<KeptOut> = counts
        .into_iter()
        .map(|(rule, txs)| KeptOut { rule, txs })
        .collect();
    out.sort_by(|a, b| b.txs.cmp(&a.txs).then(a.rule.cmp(b.rule)));
    out
}

async fn recv_opt(rx: &mut Option<mpsc::Receiver<Vec<u8>>>) -> Option<Vec<u8>> {
    match rx {
        Some(rx) => rx.recv().await,
        None => std::future::pending().await,
    }
}

/// Cancel each `(txid, fee_delta)` with the opposite delta. Returns how many
/// were cancelled; a failed call is logged and left for the next pass.
fn cancel_deltas(rpc: &RpcClient, knots: bool, entries: &[(String, i64)]) -> u64 {
    let mut n = 0;
    for (txid, fee_delta) in entries {
        match rpc.prioritise_transaction(txid, priority_for(knots, -fee_delta), -fee_delta) {
            Ok(()) => n += 1,
            Err(e) => {
                debug!(%txid, "Template policy: cancelling a delta failed: {e}");
                break;
            }
        }
    }
    n
}

/// Cancel every pool delta the node holds.
fn cancel_pool_deltas(rpc: &RpcClient, knots: bool) -> Result<u64, crate::error::PoolError> {
    let entries: Vec<(String, i64)> = rpc
        .prioritised_transactions()?
        .into_iter()
        .filter(|e| is_pool_delta(e.fee_delta))
        .map(|e| (e.txid, e.fee_delta))
        .collect();
    Ok(cancel_deltas(rpc, knots, &entries))
}

/// At start with the policy not in enforce mode: cancel any delta an earlier
/// enforce run left on the node, so turning enforce off leaves nothing
/// behind. Runs only when the stats database says enforce mode ran, or when
/// there is no stats database to ask. Silent when the node is unreachable or
/// lacks the RPC, so a healthy install never gets a boot warning from it.
pub async fn clear_leftover_deltas(rpc: Arc<RpcClient>, stats: Arc<PoolStats>) {
    if stats.has_store() && !matches!(stats.load_setting(MARKER_KEY), Ok(Some(v)) if v == "1") {
        return;
    }
    let res = tokio::task::spawn_blocking(move || {
        let knots = rpc.subversion()?.contains("Knots");
        let n = cancel_pool_deltas(&rpc, knots)?;
        Ok::<(u64, Arc<PoolStats>), crate::error::PoolError>((n, stats))
    })
    .await;
    match res {
        Ok(Ok((n, stats))) => {
            if n > 0 {
                info!(
                    cancelled = n,
                    "Template policy: cancelled the fee deltas a previous \
                      enforce run left on the node"
                );
            }
            stats.save_setting(MARKER_KEY, "0");
        }
        Ok(Err(e)) => debug!("Template policy: leftover delta cleanup skipped: {e}"),
        Err(e) => debug!("Template policy: leftover delta cleanup task failed: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::hashes::Hash;

    #[test]
    fn pool_deltas_are_any_nonzero_multiple() {
        assert!(is_pool_delta(POOL_FEE_DELTA));
        assert!(is_pool_delta(2 * POOL_FEE_DELTA), "set twice");
        assert!(is_pool_delta(-POOL_FEE_DELTA), "a cancel overshoot");
        assert!(!is_pool_delta(0));
        assert!(!is_pool_delta(-1_000_000_000), "an operator's round delta");
        assert!(!is_pool_delta(POOL_FEE_DELTA + 1));
    }

    #[test]
    fn knots_gets_a_matching_priority_delta_and_core_none() {
        assert_eq!(priority_for(false, POOL_FEE_DELTA), 0.0);
        assert_eq!(priority_for(true, POOL_FEE_DELTA), KNOTS_PRIORITY_DELTA);
        // Cancelling a doubled delta undoes both priority deltas too.
        assert_eq!(
            priority_for(true, -2 * POOL_FEE_DELTA),
            -2.0 * KNOTS_PRIORITY_DELTA
        );
    }

    /// An enforcer whose RPC client points nowhere; the tests below never
    /// reach the node.
    fn enforcer() -> Enforcer {
        let cfg = crate::config::RpcConfig {
            url: "http://127.0.0.1:1".into(),
            cookie_path: None,
            user: Some("u".into()),
            password: Some("p".into()),
            timeout_secs: 5,
        };
        let rpc = Arc::new(RpcClient::new(&cfg).unwrap());
        Enforcer::new(
            Rules::default(),
            rpc,
            PoolStats::new_with_store(None),
            false,
        )
    }

    fn txid(n: u8) -> Txid {
        Txid::from_byte_array([n; 32])
    }

    /// A stand-in node that answers `prioritisetransaction` with
    /// `answer(txid)`: None for success, Some((code, message)) for a
    /// JSON-RPC error. Errors come back as HTTP 500 with the error object in
    /// the body, as Core sends them. Returns an enforcer pointed at it.
    fn enforcer_against(answer: fn(&str) -> Option<(i32, &'static str)>) -> Enforcer {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { return };
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut stream = stream;
                    loop {
                        let mut len = 0usize;
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                                return;
                            }
                            let lower = line.to_ascii_lowercase();
                            if let Some(v) = lower.strip_prefix("content-length:") {
                                len = v.trim().parse().unwrap();
                            }
                            if line == "\r\n" {
                                break;
                            }
                        }
                        let mut body = vec![0; len];
                        reader.read_exact(&mut body).unwrap();
                        let req: serde_json::Value = serde_json::from_slice(&body).unwrap();
                        let txid = req["params"][0].as_str().unwrap_or_default();
                        let (status, reply) = match answer(txid) {
                            None => (
                                "200 OK",
                                serde_json::json!({"result": null, "error": null, "id": req["id"]}),
                            ),
                            Some((code, message)) => (
                                "500 Internal Server Error",
                                serde_json::json!({
                                    "result": null,
                                    "error": {"code": code, "message": message},
                                    "id": req["id"],
                                }),
                            ),
                        };
                        let reply = reply.to_string();
                        let head = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\n\
                             Content-Length: {}\r\n\r\n",
                            reply.len()
                        );
                        if stream.write_all(head.as_bytes()).is_err()
                            || stream.write_all(reply.as_bytes()).is_err()
                        {
                            return;
                        }
                    }
                });
            }
        });
        let cfg = crate::config::RpcConfig {
            url: format!("http://127.0.0.1:{port}"),
            cookie_path: None,
            user: Some("u".into()),
            password: Some("p".into()),
            timeout_secs: 5,
        };
        Enforcer::new(
            Rules::default(),
            Arc::new(RpcClient::new(&cfg).unwrap()),
            PoolStats::new_with_store(None),
            false,
        )
    }

    /// Core 32.1 refuses a delta for a transaction with dust outputs. That
    /// answer is about one transaction: it is included, never asked about
    /// again, and the rest of the batch still gets its deltas. (1.1.0
    /// stopped the batch and retried it four times a second, so the
    /// transaction never left the template.)
    #[test]
    fn a_transaction_the_node_refuses_is_included_and_the_batch_goes_on() {
        fn answer(asked: &str) -> Option<(i32, &'static str)> {
            (asked == txid(1).to_string()).then_some((
                -8,
                "Priority is not supported for transactions with dust outputs.",
            ))
        }
        let e = enforcer_against(answer);
        e.state.lock().pending.extend([txid(1), txid(2)]);
        assert!(!e.set_deltas(&[txid(1), txid(2)]), "the node answered");
        let s = e.state.lock();
        assert!(s.pending.is_empty());
        assert_eq!(s.unenforceable, HashSet::from([txid(1)]));
        assert!(s.deprioritised.contains_key(&txid(2)), "the batch went on");
        assert_eq!(s.deltas_refused_total, 1);
        drop(s);
        assert_eq!(e.snapshot().deltas_refused_total, 1);
    }

    /// A node still starting refuses every call; that is retried, not
    /// taken as a refusal of the transaction.
    #[test]
    fn a_node_warming_up_is_retried_not_refused() {
        fn answer(_: &str) -> Option<(i32, &'static str)> {
            Some((-28, "Loading block index..."))
        }
        let e = enforcer_against(answer);
        e.state.lock().pending.insert(txid(1));
        assert!(e.set_deltas(&[txid(1)]), "stop for this tick");
        let s = e.state.lock();
        assert_eq!(s.pending, HashSet::from([txid(1)]));
        assert!(s.unenforceable.is_empty());
    }

    #[test]
    fn an_unreachable_node_is_retried_not_refused() {
        let e = enforcer();
        e.state.lock().pending.insert(txid(1));
        assert!(e.set_deltas(&[txid(1)]));
        let s = e.state.lock();
        assert_eq!(s.pending, HashSet::from([txid(1)]));
        assert!(s.unenforceable.is_empty());
    }

    /// A template whose only declined transactions are ones the node
    /// refused a delta for cannot be cleared by waiting: it is mined, and
    /// nothing is queued again.
    #[test]
    fn a_template_holding_only_refused_transactions_is_mined() {
        let e = enforcer();
        e.state.lock().unenforceable.insert(txid(1));
        let now = Instant::now();
        assert_eq!(
            e.on_dirty_template(&[(txid(1), "datacarrier")], now, false),
            Verdict::Mine
        );
        assert_eq!(
            e.on_dirty_template(&[(txid(1), "datacarrier")], now, true),
            Verdict::Mine,
            "no refetch at a new tip either: it would find the same template"
        );
        // One the node may still take a delta for keeps the hold.
        assert_eq!(
            e.on_dirty_template(
                &[(txid(1), "datacarrier"), (txid(2), "tokens-runes")],
                now,
                false
            ),
            Verdict::Hold
        );
        let s = e.state.lock();
        assert_eq!(s.pending, HashSet::from([txid(2)]));
        assert_eq!(s.templates_held_total, 1);
    }

    /// Whatever keeps a template dirty, miners get a fresh job within
    /// `MAX_HOLD` at one tip. A clean template or a new tip starts the
    /// clock again.
    #[test]
    fn a_hold_ends_after_max_hold() {
        let e = enforcer();
        let roots = [(txid(1), "tokens-runes")];
        let t0 = Instant::now();
        assert_eq!(e.on_dirty_template(&roots, t0, false), Verdict::Hold);
        let almost = t0 + MAX_HOLD - Duration::from_millis(1);
        assert_eq!(e.on_dirty_template(&roots, almost, false), Verdict::Hold);
        assert_eq!(
            e.on_dirty_template(&roots, t0 + MAX_HOLD, false),
            Verdict::Mine
        );
        assert_eq!(
            e.on_dirty_template(&roots, t0 + MAX_HOLD * 2, false),
            Verdict::Mine,
            "still mined until something clears it"
        );

        e.note_clean_template();
        let t1 = t0 + MAX_HOLD * 3;
        assert_eq!(e.on_dirty_template(&roots, t1, false), Verdict::Hold);
        assert_eq!(
            e.on_dirty_template(&roots, t1 + MAX_HOLD, true),
            Verdict::MineAndRefetch
        );
        let t2 = t1 + MAX_HOLD + Duration::from_secs(1);
        assert_eq!(
            e.on_dirty_template(&roots, t2, false),
            Verdict::Hold,
            "a new tip starts the clock again"
        );
    }

    #[test]
    fn a_dirty_template_queues_deltas_and_is_held() {
        let e = enforcer();
        let now = Instant::now();
        assert_eq!(
            e.on_dirty_template(
                &[(txid(1), "tokens-runes"), (txid(2), "datacarrier")],
                now,
                false
            ),
            Verdict::Hold
        );
        let s = e.state.lock();
        assert_eq!(s.pending.len(), 2);
        assert!(s.suspects.is_empty(), "no delta yet, nothing to suspect");
        assert_eq!(s.templates_held_total, 1);
        assert_eq!(s.dirty_tip_jobs_total, 0);
    }

    /// At a new tip the dirty template is mined rather than held: miners
    /// move on with every payment in it. Its declined transactions still get
    /// their deltas, and the job is counted so a leak stays visible.
    #[test]
    fn a_dirty_template_at_a_new_tip_is_mined_and_counted() {
        let e = enforcer();
        assert_eq!(
            e.on_dirty_template(&[(txid(1), "tokens-runes")], Instant::now(), true),
            Verdict::MineAndRefetch
        );
        let s = e.state.lock();
        assert_eq!(s.pending, HashSet::from([txid(1)]));
        assert_eq!(s.templates_held_total, 0, "not held");
        assert_eq!(s.dirty_tip_jobs_total, 1);
    }

    #[test]
    fn a_delta_older_than_the_cache_window_is_suspect_and_a_fresh_one_is_not() {
        let e = enforcer();
        let fetched = Instant::now();
        {
            let mut s = e.state.lock();
            s.deprioritised
                .insert(txid(1), fetched - IGNORED_AFTER - Duration::from_millis(1));
            // Inside the cache window with the node's whole-second rounding.
            s.deprioritised
                .insert(txid(2), fetched - Duration::from_millis(5_900));
        }
        e.on_dirty_template(
            &[(txid(1), "tokens-runes"), (txid(2), "datacarrier")],
            fetched,
            false,
        );
        let s = e.state.lock();
        assert_eq!(s.suspects, HashSet::from([txid(1)]));
        assert!(s.pending.is_empty(), "never two deltas for one txid");
    }

    #[test]
    fn once_refused_templates_are_mined_as_they_are() {
        let e = enforcer();
        e.state.lock().status = Some(Status::Refused("test".into()));
        assert!(!e.active());
        assert_eq!(
            e.on_dirty_template(&[(txid(1), "tokens-runes")], Instant::now(), false),
            Verdict::Mine
        );
        assert!(e.state.lock().pending.is_empty());
        let snap = e.snapshot();
        assert_eq!(snap.status, "refused");
        assert_eq!(snap.refused_reason.as_deref(), Some("test"));
    }

    #[test]
    fn kept_out_is_counted_by_rule_with_adopted_deltas_apart() {
        let e = enforcer();
        {
            let mut s = e.state.lock();
            for n in 1..=3 {
                s.deprioritised.insert(txid(n), Instant::now());
                s.rule_of.insert(txid(n), "tokens-runes");
            }
            s.deprioritised.insert(txid(4), Instant::now());
            s.rule_of.insert(txid(4), "datacarrier");
            // Adopted from the node after a restart: no rule recorded.
            s.deprioritised.insert(txid(5), Instant::now());
            // Declined but not deprioritised yet: not kept out.
            s.rule_of.insert(txid(6), "datacarrier");
        }
        let snap = e.snapshot();
        assert_eq!(snap.deltas_active, 5);
        assert_eq!(
            snap.kept_out_by_rule,
            vec![
                KeptOut {
                    rule: "tokens-runes",
                    txs: 3
                },
                KeptOut {
                    rule: ADOPTED,
                    txs: 1
                },
                KeptOut {
                    rule: "datacarrier",
                    txs: 1
                },
            ]
        );
    }

    #[test]
    fn rawtx_classifies_each_transaction_once() {
        use bitcoin::{
            absolute::LockTime, consensus::serialize, script::PushBytesBuf, transaction::Version,
            Amount, OutPoint, ScriptBuf, Sequence, TxIn, TxOut, Witness,
        };
        let e = enforcer();
        let tx = Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::new(txid(9), 0),
                script_sig: ScriptBuf::new(),
                sequence: Sequence::MAX,
                witness: Witness::from_slice(&[vec![0x30; 71], vec![0x02; 33]]),
            }],
            output: vec![TxOut {
                value: Amount::ZERO,
                script_pubkey: ScriptBuf::new_op_return(
                    PushBytesBuf::try_from(vec![0xAB; 200]).unwrap(),
                ),
            }],
        };
        let raw = serialize(&tx);
        e.on_rawtx(&raw);
        assert_eq!(e.state.lock().pending.len(), 1);
        // The same transaction again (the connected-block burst) is skipped.
        e.state.lock().pending.clear();
        e.on_rawtx(&raw);
        assert!(e.state.lock().pending.is_empty());
        // Garbage is ignored.
        e.on_rawtx(&[0xFF]);
    }

    #[test]
    fn the_node_record_is_the_truth() {
        let e = enforcer();
        let a = txid(1);
        let b = txid(2);
        {
            let mut s = e.state.lock();
            // The pool thinks both are deprioritised; the node lists only a.
            s.deprioritised.insert(a, Instant::now());
            s.deprioritised.insert(b, Instant::now());
            s.seen.insert(a);
            s.seen.insert(b);
        }
        let entries = vec![
            PrioritisedEntry {
                txid: a.to_string(),
                fee_delta: POOL_FEE_DELTA,
                in_mempool: true,
            },
            // An operator's own delta is never touched or adopted.
            PrioritisedEntry {
                txid: txid(3).to_string(),
                fee_delta: 5_000,
                in_mempool: true,
            },
        ];
        e.apply_node_record(&entries, true);
        let s = e.state.lock();
        assert!(s.deprioritised.contains_key(&a));
        assert!(!s.deprioritised.contains_key(&b), "lost delta is forgotten");
        assert!(!s.seen.contains(&b), "and classified again by the sweep");
        assert!(!s.deprioritised.contains_key(&txid(3)));
    }

    #[test]
    fn an_adopted_delta_is_classified_again_to_learn_its_rule() {
        let e = enforcer();
        let entries = vec![PrioritisedEntry {
            txid: txid(1).to_string(),
            fee_delta: POOL_FEE_DELTA,
            in_mempool: true,
        }];
        e.apply_node_record(&entries, true);
        let s = e.state.lock();
        assert!(s.deprioritised.contains_key(&txid(1)));
        assert!(!s.seen.contains(&txid(1)), "left for the sweep");
    }

    /// A one-input transaction paying `script_pubkey`.
    fn tx_paying(script_pubkey: bitcoin::ScriptBuf) -> Transaction {
        use bitcoin::{
            absolute::LockTime, transaction::Version, Amount, OutPoint, ScriptBuf, Sequence, TxIn,
            TxOut, Witness,
        };
        Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::new(txid(9), 0),
                script_sig: ScriptBuf::new(),
                sequence: Sequence::MAX,
                witness: Witness::from_slice(&[vec![0x30; 71], vec![0x02; 33]]),
            }],
            output: vec![TxOut {
                value: Amount::from_sat(50_000),
                script_pubkey,
            }],
        }
    }

    /// Rules loosened between runs: an adopted delta on a transaction the
    /// current rules accept is queued for release, one they still decline
    /// keeps its delta and learns its rule.
    #[test]
    fn an_adopted_delta_the_rules_now_accept_is_released() {
        use bitcoin::{script::PushBytesBuf, ScriptBuf, WPubkeyHash};
        let e = enforcer();
        let payment = tx_paying(ScriptBuf::new_p2wpkh(&WPubkeyHash::from_byte_array(
            [7; 20],
        )));
        let data = tx_paying(ScriptBuf::new_op_return(
            PushBytesBuf::try_from(vec![0xAB; 200]).unwrap(),
        ));
        let (p, d) = (payment.compute_txid(), data.compute_txid());
        let entries: Vec<PrioritisedEntry> = [p, d]
            .iter()
            .map(|t| PrioritisedEntry {
                txid: t.to_string(),
                fee_delta: POOL_FEE_DELTA,
                in_mempool: true,
            })
            .collect();
        e.apply_node_record(&entries, true);

        let mut s = e.state.lock();
        assert!(!e.record(&mut s, p, &payment));
        assert!(!e.record(&mut s, d, &data), "already deprioritised");
        assert_eq!(s.release, HashSet::from([p]));
        assert!(s.pending.is_empty());
        assert_eq!(s.rule_of.get(&d), Some(&"datacarrier"));
        assert!(!s.rule_of.contains_key(&p));
    }

    /// A transaction released and then declined again (a rule change cannot
    /// do that within one run, but a stale queue must not cancel a delta the
    /// rules want) leaves the release queue.
    #[test]
    fn a_declined_transaction_is_never_released() {
        use bitcoin::{script::PushBytesBuf, ScriptBuf};
        let e = enforcer();
        let data = tx_paying(ScriptBuf::new_op_return(
            PushBytesBuf::try_from(vec![0xAB; 200]).unwrap(),
        ));
        let d = data.compute_txid();
        let mut s = e.state.lock();
        s.deprioritised.insert(d, Instant::now());
        s.release.insert(d);
        e.record(&mut s, d, &data);
        assert!(s.release.is_empty());
    }
}
