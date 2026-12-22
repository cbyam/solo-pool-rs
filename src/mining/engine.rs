use crate::metrics;
/// mining/engine.rs
///
/// The TemplateEngine:
///  - Holds the current best StratumJob (updated on each new block)
///  - Broadcasts new jobs to all connected miner sessions
///  - Maintains a job history window for stale-share accounting
///  - Is the single writer to block template state; sessions are read-only
use crate::{
    bitcoin::{
        rpc::{BlockFate, RpcClient},
        template,
        zmq::NewBlockReceiver,
    },
    config::PoolConfig,
    error::PoolError,
    mining::{
        enforce::{Enforcer, Verdict, REFETCH_AFTER},
        policy::{Classified, PolicySnapshot, TemplateObserver},
    },
    settings::RuntimeSettings,
    stats::PoolStats,
};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{broadcast, RwLock},
    task,
};
use tracing::{debug, error, info, warn};

// ─────────────────────────────────────────────────────────────────────────────
// Constants
// ─────────────────────────────────────────────────────────────────────────────

/// How many past jobs to remember for stale-share lookups.
///
/// Each entry pins a whole `StratumJob`, including `transactions` — the full
/// raw tx data needed to assemble a block if a winning share arrives against
/// that job. On mainnet that is megabytes per entry, so this is a memory knob
/// as much as a correctness one, and it must stay small enough for the
/// single-board machines this pool targets.
///
/// At `NTIME_REFRESH_SECS` this covers roughly the last four minutes. Work
/// older than that is rejected as job-not-found, which is accounted as a stale
/// share and deliberately does NOT count toward the invalid-share disconnect
/// counter (see `handle_submit`) — that accounting, not the window size, was
/// what made an aged-out job disconnect an otherwise healthy miner.
const JOB_HISTORY_DEPTH: usize = 8;

/// Channel capacity for new-job broadcasts
const JOB_BROADCAST_CAP: usize = 64;

/// Whether the chain tip moved between the job being replaced and the new one.
///
/// A prevhash change must retire outstanding work even when the caller asked for
/// a non-clean refresh. The periodic ntime tick calls `refresh(false)`, so a tip
/// change first noticed there — a missed or late ZMQ signal — would otherwise go
/// out as "you may keep your current work". Miners would keep grinding the dead
/// prevhash, their shares would keep validating against the retired job, and a
/// block found on it would be rejected by the node.
///
/// No current job (first refresh after boot) counts as moved: there is no
/// outstanding work to preserve, and a clean job is the correct opening state.
fn tip_moved(current_prev_hash: Option<&str>, new_prev_hash: &str) -> bool {
    current_prev_hash != Some(new_prev_hash)
}

/// Broadcast payload: the new job plus whether miners should discard current work.
#[derive(Clone, Debug)]
pub struct JobBroadcast {
    pub job: Arc<template::StratumJob>,
    /// true  = new block, miners MUST abandon old work (clean_jobs=true in notify)
    /// false = ntime refresh only, miners MAY continue current work
    pub clean: bool,
}

/// How often to push a new job with refreshed ntime even without a new block.
/// This keeps Avalon/ASIC hardware fed — at 5 TH/s the 32-bit nonce space
/// exhausts in <1ms, so miners need periodic work updates to stay active.
const NTIME_REFRESH_SECS: u64 = 30;

/// First and longest wait before fetching again after a refresh that built no
/// job (`getblocktemplate` failed, or its template was unusable); the wait
/// doubles in between. A new tip is signalled once, so without this one failed
/// call would leave miners on the old tip until the next ntime tick.
const FAILED_RETRY_MIN: Duration = Duration::from_secs(1);
const FAILED_RETRY_MAX: Duration = Duration::from_secs(NTIME_REFRESH_SECS);

/// The wait after `failures` failed refreshes in a row (0 = the first one).
fn failed_retry_delay(failures: u32) -> Duration {
    FAILED_RETRY_MIN
        .saturating_mul(2u32.saturating_pow(failures))
        .min(FAILED_RETRY_MAX)
}

/// In-line submitblock attempts before handing off to the background retrier.
/// Kept small so the miner still gets a timely share response.
const SUBMIT_INLINE_ATTEMPTS: u32 = 3;

/// Background retrier cadence and give-up horizon. Past the deadline the block
/// is almost certainly orphaned, but its hex stays archived on disk either way.
const SUBMIT_RETRY_INTERVAL: Duration = Duration::from_secs(10);
const SUBMIT_RETRY_DEADLINE: Duration = Duration::from_secs(2 * 60 * 60);

// ─────────────────────────────────────────────────────────────────────────────
// Types
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct JobEntry {
    pub job: Arc<template::StratumJob>,
    #[allow(dead_code)]
    pub created_at: Instant,
    pub clean: bool, // true = miners should abandon previous work
    pub superseded_by_clean: bool,
}

// ─────────────────────────────────────────────────────────────────────────────
// TemplateEngine
// ─────────────────────────────────────────────────────────────────────────────

pub struct TemplateEngine {
    rpc: Arc<RpcClient>,
    pool_cfg: PoolConfig,
    /// Runtime-mutable settings (payout address); read on every refresh so a
    /// dashboard-driven change applies to the next job built.
    settings: Arc<RuntimeSettings>,

    /// Dashboard stats. The engine is the single writer of template state,
    /// so it also publishes the template facts the dashboard shows (chain
    /// tip, coinbase value, transaction count, network difficulty). Sessions
    /// used to do this when they forwarded a job, which left every one of
    /// those values at zero on a pool with no miner connected.
    stats: Arc<PoolStats>,

    /// Current best job (Arc so sessions can hold a cheap reference)
    current_job: RwLock<Option<Arc<template::StratumJob>>>,

    /// Circular history for stale-share lookups: job_id → JobEntry
    job_history: RwLock<VecDeque<JobEntry>>,

    /// Broadcast channel — sessions subscribe on connect
    job_tx: broadcast::Sender<JobBroadcast>,

    /// Inline `submitblock` attempts currently in progress. Shutdown waits
    /// for this to drain so a block found seconds before `systemctl stop`
    /// still reaches the node.
    inflight_submits: AtomicUsize,

    /// When a job was last built from a fresh getblocktemplate, and why the
    /// last refresh produced no job if it did not. Together they are the
    /// dashboard's node-health signal: a refresh runs on every block and
    /// every ntime tick, so a healthy node keeps the age under a minute,
    /// and a dead RPC leaves the old job in place while the age climbs.
    last_template_ok: parking_lot::Mutex<Option<Instant>>,
    last_template_error: parking_lot::Mutex<Option<String>>,

    /// Template policy (experimental); None when the policy is off. In
    /// observe mode it reads each template after its job has gone out and
    /// never changes one.
    policy_observer: Option<Arc<TemplateObserver>>,

    /// Template policy in enforce mode; None otherwise. With it, a template
    /// that still holds a declined transaction may be held (see `refresh`).
    enforcer: Option<Arc<Enforcer>>,
}

/// What a refresh asks of the engine loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refresh {
    Done,
    /// The template was held back (enforce mode): fetch again after this.
    RefetchIn(Duration),
    /// No job was built: fetch again after `failed_retry_delay`.
    Failed,
}

/// Snapshot of the engine's template health for the dashboard.
#[derive(Debug, Clone, Default)]
pub struct TemplateHealth {
    /// Seconds since the last job was built; None before the first.
    pub age_secs: Option<u64>,
    /// Why the last refresh built no job, if it did not.
    pub error: Option<String>,
}

/// RAII count of an in-progress inline submission.
struct InflightSubmit<'a>(&'a AtomicUsize);

impl<'a> InflightSubmit<'a> {
    fn new(counter: &'a AtomicUsize) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(counter)
    }
}

impl Drop for InflightSubmit<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl TemplateEngine {
    pub fn new(
        rpc: Arc<RpcClient>,
        pool_cfg: PoolConfig,
        settings: Arc<RuntimeSettings>,
        stats: Arc<PoolStats>,
        policy_observer: Option<Arc<TemplateObserver>>,
        enforcer: Option<Arc<Enforcer>>,
    ) -> Arc<Self> {
        let (job_tx, _) = broadcast::channel(JOB_BROADCAST_CAP);
        Arc::new(Self {
            rpc,
            pool_cfg,
            settings,
            stats,
            current_job: RwLock::new(None),
            job_history: RwLock::new(VecDeque::with_capacity(JOB_HISTORY_DEPTH)),
            job_tx,
            inflight_submits: AtomicUsize::new(0),
            last_template_ok: parking_lot::Mutex::new(None),
            last_template_error: parking_lot::Mutex::new(None),
            policy_observer,
            enforcer,
        })
    }

    /// What the template policy makes of the current template, for the
    /// dashboard. None when the policy is off or no template has been
    /// checked yet.
    pub fn policy_snapshot(&self) -> Option<PolicySnapshot> {
        let mut snap = self.policy_observer.as_ref()?.snapshot()?;
        snap.enforce = self.enforcer.as_ref().map(|e| e.snapshot());
        Some(snap)
    }

    /// Template freshness and the last refresh failure, for the dashboard.
    pub fn template_health(&self) -> TemplateHealth {
        TemplateHealth {
            age_secs: self.last_template_ok.lock().map(|t| t.elapsed().as_secs()),
            error: self.last_template_error.lock().clone(),
        }
    }

    fn note_template_failure(&self, why: String) {
        *self.last_template_error.lock() = Some(why);
    }

    /// Push the facts of a freshly built job into the dashboard stats and
    /// Prometheus, whether or not any miner is connected to receive it.
    fn publish_template_stats(&self, job: &template::StratumJob) {
        metrics::update_job_height(job.height);
        self.stats.update_height(
            job.height,
            job.coinbase_value,
            job.transactions.len() as u64,
        );
        if let Ok(net_diff) = template::bits_to_difficulty(&job.bits) {
            self.stats.set_network_difficulty(net_diff);
        }
    }

    /// Wait up to `timeout` for inline block submissions to finish. Called on
    /// shutdown; returns whether the count reached zero.
    pub async fn wait_for_inflight_submits(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while self.inflight_submits.load(Ordering::SeqCst) > 0 {
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        true
    }

    /// Resubmit every archived block whose acceptance was never confirmed.
    ///
    /// `submit_found_block` archives the hex before the first attempt and
    /// moves the file to `submitted/` once the node has it. Anything still at
    /// the top level when the pool boots is a block whose confirmation this
    /// process never saw: a crash mid-submit, a restart while the two-hour
    /// retrier was still trying, or a node that was down. `submitblock` on a
    /// block the node already has answers "duplicate", which counts as
    /// success, so the replay can be dumb and safe. Blocks the node rejects
    /// outright move to `rejected/` so they are not retried forever.
    ///
    /// A confirmed replay is credited to the block counter if the block is on
    /// the best chain. Every path that
    /// credits a block also moves its file out of this directory, so a file
    /// still here was normally never counted; `PoolStats` ignores a hash it
    /// already has.
    pub async fn replay_archived_blocks(self: &Arc<Self>) {
        let dir = self.pool_cfg.found_block_dir.clone();
        let pending = {
            let dir = dir.clone();
            task::spawn_blocking(move || list_archived_blocks(&dir))
                .await
                .unwrap_or_default()
        };
        if pending.is_empty() {
            return;
        }
        warn!(
            "{} archived block(s) in {dir} were never confirmed submitted; replaying",
            pending.len()
        );
        // Submit every file before settling any: settling writes to the stats
        // database, and nothing may hold up a submission.
        let mut confirmed = Vec::new();
        for path in pending {
            let block_hex = match std::fs::read_to_string(&path) {
                Ok(h) => Arc::new(h.trim().to_string()),
                Err(e) => {
                    error!("Cannot read archived block {}: {e}", path.display());
                    continue;
                }
            };
            let named = parse_archive_name(&path);
            let found = FoundRef {
                credit: named.is_some().then(|| {
                    let (found_ts, network_difficulty) = header_time_and_difficulty(&block_hex);
                    BlockCredit::Replayed {
                        found_ts,
                        network_difficulty,
                    }
                }),
                height: named.as_ref().map_or(0, |(height, _)| *height),
                hash_hex: named.map_or_else(|| path.display().to_string(), |(_, hash)| hash),
                path,
            };
            match self.try_submit(block_hex.clone()).await {
                Ok(()) => confirmed.push((found, block_hex)),
                Err(e) if is_permanent_reject(&e) || is_node_side_error(&e) => {
                    error!(
                        "Archived block {} (height {}) rejected on replay: {e}; \
                         filing under rejected/",
                        found.hash_hex, found.height
                    );
                    file_archived_block(&dir, &found.path, "rejected");
                }
                Err(e) => {
                    warn!(
                        "Replay of archived block {} (height {}) failed: {e}; \
                         retrying in the background",
                        found.hash_hex, found.height
                    );
                    self.spawn_resubmit_task(found, block_hex);
                }
            }
        }
        for (found, block_hex) in confirmed {
            let found = Arc::new(found);
            match self.settle_confirmed(found.clone()).await {
                Ok(true) => {}
                Ok(false) => self.spawn_resubmit_task(found, block_hex),
                Err(e) => {
                    warn!(
                        "Archived block {} (height {}) is with the node, but could \
                         not be checked: {e}; retrying in the background",
                        found.hash_hex, found.height
                    );
                    self.spawn_resubmit_task(found, block_hex);
                }
            }
        }
    }

    /// Build and broadcast a fresh clean job immediately — used after a
    /// settings change so miners switch to the new payout address without
    /// waiting for the next block or ntime tick.
    pub async fn force_refresh(&self) {
        // A held template is fetched again by the loop's next ntime tick.
        let _ = self.refresh(true).await;
    }

    /// Subscribe to new-job broadcasts. Call this when a miner session connects.
    pub fn subscribe(&self) -> broadcast::Receiver<JobBroadcast> {
        self.job_tx.subscribe()
    }

    /// Return the current best job, if any.
    pub async fn current_job(&self) -> Option<Arc<template::StratumJob>> {
        self.current_job.read().await.clone()
    }

    /// Look up a job by ID (for stale-share accounting).
    pub async fn find_job(&self, job_id: &str) -> Option<JobEntry> {
        let history = self.job_history.read().await;
        let idx = history.iter().position(|e| e.job.job_id == job_id)?;
        let mut entry = history.get(idx)?.clone();
        entry.superseded_by_clean = history.iter().skip(idx + 1).any(|e| e.clean);
        Some(entry)
    }

    /// Main loop: refresh the template whenever a new block arrives,
    /// and periodically push a ntime-updated job to keep ASIC hardware active.
    pub async fn run(self: Arc<Self>, mut new_block: NewBlockReceiver) {
        // When to fetch again, after a held template (enforce mode only) or a
        // refresh that failed. `failures` counts failed refreshes in a row.
        let refetch_at = |r: Refresh, failures: &mut u32| {
            let wait = match r {
                Refresh::Done => None,
                Refresh::RefetchIn(d) => Some(d),
                Refresh::Failed => {
                    let d = failed_retry_delay(*failures);
                    *failures = failures.saturating_add(1);
                    return Some(tokio::time::Instant::now() + d);
                }
            };
            *failures = 0;
            wait.map(|d| tokio::time::Instant::now() + d)
        };
        let mut failures = 0;

        // Do an immediate fetch on startup
        let mut refetch = refetch_at(self.refresh(true).await, &mut failures);

        let mut ntime_tick = tokio::time::interval(Duration::from_secs(NTIME_REFRESH_SECS));
        ntime_tick.tick().await; // discard the immediate first tick

        loop {
            tokio::select! {
                result = new_block.changed() => {
                    if result.is_err() {
                        warn!("New-block channel closed; stopping template engine");
                        break;
                    }
                    // New block: full GBT refresh. Not refresh(true): the
                    // tip check in refresh makes the job clean when the
                    // prevhash moved, and only then. A signal for a tip the
                    // current job already has (the poll confirming what ZMQ
                    // announced, or the poll's first reading at boot) must
                    // not retire work on it: a clean job marks the earlier
                    // jobs superseded, and the validator rejects their
                    // shares as stale before the block check.
                    failures = 0; // a new tip is worth a quick retry
                    refetch = refetch_at(self.refresh(false).await, &mut failures);
                    // Reset the ntime timer so we don't send a redundant notify
                    // right after the block notify
                    ntime_tick.reset();
                }
                _ = ntime_tick.tick() => {
                    // Periodic ntime refresh: new job_id + current wall-clock time,
                    // but miners may keep working on current nonce ranges (clean=false)
                    refetch = refetch_at(self.refresh(false).await, &mut failures);
                }
                _ = async { tokio::time::sleep_until(refetch.unwrap()).await }, if refetch.is_some() => {
                    // A held template: the deltas set since have had the
                    // cache window to reach the node's template. Or a failed
                    // refresh: try again.
                    refetch = refetch_at(self.refresh(false).await, &mut failures);
                }
            }
        }
    }

    /// Fetch a fresh GBT and push it out to all connected sessions.
    ///
    /// In enforce mode a template that still holds a declined transaction is
    /// held at an unchanged tip while a delta could still clear it: the
    /// current job stays, for at most `enforce::MAX_HOLD`, after which the
    /// template is mined as it is so miners get fresh work. At a new tip (or
    /// with no job yet) it is mined as it is, so miners move to the new tip
    /// with every payment in it; a declined transaction slipping into a block
    /// is acceptable, keeping payments out is not. After a hold or a dirty
    /// new tip the engine fetches again once GBT's cache window has passed
    /// (`Refresh::RefetchIn`), and the job that replaces the dirty one goes
    /// out with clean = false: the work on it stays valid on the same tip.
    async fn refresh(&self, clean_jobs: bool) -> Refresh {
        // Hard safety gate: never build a job unless the payout address
        // validates against the node's chain. A wrong-network address would
        // still produce a *valid* coinbase script (the script encodes no
        // network), silently mining to a script the operator may not control.
        let Some(coinbase_address) = self.settings.valid_coinbase_address() else {
            warn!(
                network = %self.settings.network(),
                "Mining paused: no valid payout address for the node's network — \
                 set one in the dashboard Settings page"
            );
            self.note_template_failure(
                "mining paused: no valid payout address for the node's network".to_string(),
            );
            return Refresh::Done;
        };

        let fetched_at = Instant::now();
        match self.rpc.get_block_template() {
            Ok(gbt) => {
                // Enforce mode: classify before anything is built from it.
                let mut outcome = Refresh::Done;
                let mut classified: Option<Classified> = None;
                if let (Some(enforcer), Some(observer)) = (&self.enforcer, &self.policy_observer) {
                    if enforcer.active() {
                        let c = observer.classify(&gbt);
                        if c.is_clean() {
                            enforcer.note_clean_template();
                            classified = Some(c);
                        } else {
                            let new_tip = tip_moved(
                                self.current_job
                                    .read()
                                    .await
                                    .as_ref()
                                    .map(|j| j.prev_hash.as_str()),
                                &template::stratum_prev_hash(&gbt.prev_hash).unwrap_or_default(),
                            );
                            match enforcer.on_dirty_template(&c.roots(), fetched_at, new_tip) {
                                Verdict::Hold => {
                                    // The node answered: holding a template is
                                    // not a node problem, so the dashboard's
                                    // template age must not climb towards
                                    // "Node stale".
                                    *self.last_template_ok.lock() = Some(Instant::now());
                                    *self.last_template_error.lock() = None;
                                    debug!(
                                        height = gbt.height,
                                        declined = c.declined.len(),
                                        "Template policy (enforce): template holds declined \
                                         transactions; keeping the current job"
                                    );
                                    return Refresh::RefetchIn(REFETCH_AFTER);
                                }
                                Verdict::MineAndRefetch => {
                                    info!(
                                        height = gbt.height,
                                        declined = c.declined.len(),
                                        "Template policy (enforce): new tip's template still \
                                         holds declined transactions; mining it as it is \
                                         until a clean template arrives"
                                    );
                                    outcome = Refresh::RefetchIn(REFETCH_AFTER);
                                    classified = Some(c);
                                }
                                Verdict::Mine => classified = Some(c),
                            }
                        }
                    }
                }

                match template::build_job(
                    &gbt,
                    &coinbase_address,
                    &self.pool_cfg.coinbase_tag,
                    self.pool_cfg.extranonce1_size,
                    self.pool_cfg.extranonce2_size,
                ) {
                    Ok(job) => {
                        let job = Arc::new(job);
                        self.publish_template_stats(&job);
                        debug!(
                            height = job.height,
                            job_id = %job.job_id,
                            bits = %job.bits,
                            "New job built"
                        );

                        // Update current job. The write guard is held across the
                        // compare-and-set so two concurrent refreshes cannot both
                        // conclude the tip is unchanged.
                        let mut current = self.current_job.write().await;
                        let tip_changed = tip_moved(
                            current.as_ref().map(|c| c.prev_hash.as_str()),
                            &job.prev_hash,
                        );
                        let clean_jobs = clean_jobs || tip_changed;
                        *current = Some(job.clone());
                        drop(current);
                        *self.last_template_ok.lock() = Some(Instant::now());
                        *self.last_template_error.lock() = None;

                        if tip_changed {
                            info!(
                                height = job.height,
                                prev_hash = %job.prev_hash,
                                "Chain tip changed — broadcasting clean job"
                            );
                            if let Some(enforcer) = &self.enforcer {
                                enforcer.note_new_tip();
                            }
                        }

                        // Push into history
                        let mut history = self.job_history.write().await;
                        if history.len() >= JOB_HISTORY_DEPTH {
                            history.pop_front();
                        }
                        history.push_back(JobEntry {
                            job: job.clone(),
                            created_at: Instant::now(),
                            clean: clean_jobs,
                            superseded_by_clean: false,
                        });
                        drop(history);

                        // Broadcast — ignore "no receivers" errors (normal before first miner)
                        let receiver_count = self.job_tx.receiver_count();
                        let _ = self.job_tx.send(JobBroadcast {
                            job,
                            clean: clean_jobs,
                        });
                        metrics::job_broadcast(receiver_count);

                        // Template policy, observe mode. The job is already
                        // with the miners, and the check runs on the blocking
                        // pool, so it adds nothing to the time a new tip
                        // takes to reach them and cannot hold up the next
                        // refresh or a block submission.
                        if let Some(observer) = self.policy_observer.clone() {
                            task::spawn_blocking(move || match classified {
                                // Enforce mode classified it already.
                                Some(c) => observer.record(&gbt, c),
                                None => observer.observe(&gbt),
                            });
                        }
                    }
                    Err(e) => {
                        error!("Failed to build job: {e}");
                        self.note_template_failure(format!("failed to build job: {e}"));
                        return Refresh::Failed;
                    }
                }
                outcome
            }
            Err(e) => {
                error!("getblocktemplate failed: {e}");
                self.note_template_failure(format!("getblocktemplate failed: {e}"));
                Refresh::Failed
            }
        }
    }

    /// Submit a found block, guaranteeing it cannot be silently lost: the raw
    /// hex is archived to disk in parallel with the first attempt, transient
    /// RPC failures are retried in-line a few times, and if those fail a
    /// detached background task keeps retrying while the caller reports the
    /// failure.
    pub async fn submit_found_block(
        self: &Arc<Self>,
        height: u64,
        hash_hex: &str,
        block_hex: String,
        worker: &str,
        stats: Arc<crate::stats::PoolStats>,
    ) -> Result<(), PoolError> {
        let block_hex = Arc::new(block_hex);

        // Archive concurrently on a blocking thread — submission is in a race
        // against the rest of the network and must not wait on disk; the
        // archive only matters if submission fails, and it still lands within
        // milliseconds of the submit going out.
        {
            let dir = self.pool_cfg.found_block_dir.clone();
            let hash = hash_hex.to_owned();
            let hex = block_hex.clone();
            task::spawn_blocking(move || archive_found_block(&dir, height, &hash, &hex));
        }

        let _inflight = InflightSubmit::new(&self.inflight_submits);
        let mut last_err = None;
        for attempt in 1..=SUBMIT_INLINE_ATTEMPTS {
            match self.try_submit(block_hex.clone()).await {
                Ok(()) => {
                    // After the submit, never before it: the archive file is
                    // moved aside so a later boot does not replay it.
                    self.mark_archived_submitted(height, hash_hex);
                    return Ok(());
                }
                Err(e) if is_permanent_reject(&e) => return Err(e),
                Err(e) => {
                    warn!(
                        "submitblock attempt {attempt}/{SUBMIT_INLINE_ATTEMPTS} \
                         failed for block {hash_hex} (height {height}): {e}"
                    );
                    last_err = Some(e);
                }
            }
            if attempt < SUBMIT_INLINE_ATTEMPTS {
                tokio::time::sleep(Duration::from_millis(500 << attempt)).await;
            }
        }

        self.spawn_resubmit_task(
            FoundRef {
                height,
                hash_hex: hash_hex.to_owned(),
                path: archive_path(&self.pool_cfg.found_block_dir, height, hash_hex),
                credit: Some(BlockCredit::Live {
                    worker: worker.to_owned(),
                    stats,
                }),
            },
            block_hex,
        );
        Err(last_err
            .unwrap_or_else(|| PoolError::Other(anyhow::anyhow!("submitblock never attempted"))))
    }

    /// One submitblock attempt, off the async runtime (the RPC client blocks).
    async fn try_submit(&self, block_hex: Arc<String>) -> Result<(), PoolError> {
        let rpc = self.rpc.clone();
        task::spawn_blocking(move || rpc.submit_block(&block_hex))
            .await
            .map_err(|e| PoolError::Other(anyhow::anyhow!("submitblock task panicked: {e}")))?
    }

    /// Move the archive file for a confirmed block into `submitted/` on a
    /// blocking thread. Never awaited on the block-found path.
    fn mark_archived_submitted(&self, height: u64, hash_hex: &str) {
        let dir = self.pool_cfg.found_block_dir.clone();
        let path = archive_path(&dir, height, hash_hex);
        task::spawn_blocking(move || {
            // The archive write runs on its own blocking thread and can land a
            // moment after a fast submit; give it a beat before giving up. A
            // file that is still missed here is simply replayed on the next
            // boot, where the node answers "duplicate".
            if !path.exists() {
                std::thread::sleep(Duration::from_secs(1));
            }
            if path.exists() {
                file_archived_block(&dir, &path, "submitted");
            }
        });
    }

    /// Finish off a block the node has, outside the inline submit path: count
    /// it, then file its archive. These blocks are late, so another block may
    /// have taken the height first; one the best chain has left behind earned
    /// nothing and is not counted. `Ok(false)` means it is too early to tell.
    /// That and an error, when the node cannot be asked, change nothing: call
    /// again later.
    async fn settle_confirmed(self: &Arc<Self>, found: Arc<FoundRef>) -> Result<bool, PoolError> {
        let engine = self.clone();
        task::spawn_blocking(move || engine.settle_confirmed_blocking(&found))
            .await
            .map_err(|e| PoolError::Other(anyhow::anyhow!("settling task panicked: {e}")))?
    }

    fn settle_confirmed_blocking(&self, found: &FoundRef) -> Result<bool, PoolError> {
        let FoundRef {
            height,
            hash_hex,
            path,
            credit,
        } = found;
        let Some(credit) = credit else {
            warn!(
                "The node has archived block {hash_hex}, but the file name does not \
                 give its hash; not adding it to the found blocks"
            );
            file_archived_block(&self.pool_cfg.found_block_dir, path, "submitted");
            return Ok(true);
        };
        let fate = self.rpc.block_fate(hash_hex, *height)?;
        if fate == BlockFate::Undecided {
            return Ok(false);
        }
        let mut on_disk = true;
        if fate == BlockFate::OnBestChain {
            let stats = match credit {
                BlockCredit::Live { stats, .. } => stats,
                BlockCredit::Replayed { .. } => &self.stats,
            };
            let counted = match credit {
                BlockCredit::Live { worker, .. } => stats.block_found(worker, hash_hex, *height),
                BlockCredit::Replayed {
                    found_ts,
                    network_difficulty,
                } => stats.replayed_block_found(hash_hex, *height, *found_ts, *network_difficulty),
            };
            if counted {
                metrics::block_found();
                metrics::block_submission_success();
            }
            on_disk = stats.found_block_on_disk(hash_hex);
            info!("🏆 Block {hash_hex} (height {height}) is on the node's best chain");
        } else {
            warn!(
                "Block {hash_hex} (height {height}) reached the node too late: it is \
                 valid but another block has its height. Not counted as found"
            );
        }
        // Until the count is on disk the file stays, so the next start replays
        // it and counts it then. A hash already counted is ignored.
        if !on_disk {
            warn!(
                "Leaving {} in place: the stats database has not recorded the block",
                path.display()
            );
        } else if path.exists() {
            file_archived_block(&self.pool_cfg.found_block_dir, path, "submitted");
        }
        Ok(true)
    }

    /// Keep resubmitting a found block in the background after the in-line
    /// attempts failed — e.g. while bitcoind restarts. `submit_block` treats
    /// "duplicate" as success, so racing an earlier attempt is harmless.
    fn spawn_resubmit_task(
        self: &Arc<Self>,
        found: impl Into<Arc<FoundRef>>,
        block_hex: Arc<String>,
    ) {
        let engine = self.clone();
        let found = found.into();
        tokio::spawn(async move {
            let FoundRef {
                hash_hex, height, ..
            } = &*found;
            let deadline = Instant::now() + SUBMIT_RETRY_DEADLINE;
            let mut attempt = SUBMIT_INLINE_ATTEMPTS;
            // Once the node has the block, only its place in the chain is
            // left to ask about. An error there starts over with a submit.
            let mut at_node = false;
            while Instant::now() < deadline {
                tokio::time::sleep(SUBMIT_RETRY_INTERVAL).await;
                if at_node {
                    match engine.settle_confirmed(found.clone()).await {
                        Ok(true) => return,
                        Ok(false) => {}
                        Err(e) => {
                            warn!("Could not check block {hash_hex} (height {height}): {e}");
                            at_node = false;
                        }
                    }
                    continue;
                }
                attempt += 1;
                match engine.try_submit(block_hex.clone()).await {
                    Ok(()) => match engine.settle_confirmed(found.clone()).await {
                        Ok(true) => {
                            info!(
                                "Block {hash_hex} (height {height}) reached the node on \
                                 retry attempt {attempt}"
                            );
                            return;
                        }
                        Ok(false) => {
                            info!(
                                "The node has block {hash_hex} (height {height}), but not \
                                 on its best chain yet; waiting for that to be decided"
                            );
                            at_node = true;
                        }
                        Err(e) => warn!(
                            "Block {hash_hex} (height {height}) is with the node, but \
                             could not be checked: {e}"
                        ),
                    },
                    Err(e) if is_permanent_reject(&e) => {
                        error!(
                            "Block {hash_hex} (height {height}) permanently \
                             rejected on retry attempt {attempt}: {e}"
                        );
                        return;
                    }
                    Err(e) => {
                        warn!(
                            "submitblock retry attempt {attempt} for block \
                             {hash_hex} (height {height}) failed: {e}"
                        );
                    }
                }
            }
            if at_node {
                warn!(
                    "Block {hash_hex} (height {height}) is still not on the node's best \
                     chain; the next start checks it again"
                );
                return;
            }
            error!(
                "Giving up resubmitting block {hash_hex} (height {height}) after {:?}; \
                 its hex remains archived in {} — submit manually with \
                 `bitcoin-cli submitblock`",
                SUBMIT_RETRY_DEADLINE, engine.pool_cfg.found_block_dir
            );
        });
    }
}

/// A found block handled outside the inline submit path.
struct FoundRef {
    height: u64,
    hash_hex: String,
    /// Its archive file at the top level of `found_block_dir`.
    path: PathBuf,
    /// How to count it. `None` when a replayed file's name does not give its
    /// hash.
    credit: Option<BlockCredit>,
}

/// How to count a found block once the node confirms it.
enum BlockCredit {
    /// Found by a miner connected to this process.
    Live {
        worker: String,
        stats: Arc<crate::stats::PoolStats>,
    },
    /// Found by an earlier run and read back from the archive.
    Replayed {
        found_ts: u64,
        network_difficulty: f64,
    },
}

/// When a raw block was found and the network difficulty it met, from its
/// header: `nTime` and `nBits`, little-endian at bytes 68 and 72. The archive
/// file's own timestamp is no use for this, since a plain copy resets it.
fn header_time_and_difficulty(block_hex: &str) -> (u64, f64) {
    let field = |at: usize| {
        let bytes = hex::decode(block_hex.get(at..at + 8)?).ok()?;
        Some(u32::from_le_bytes(bytes.try_into().ok()?))
    };
    let found_ts = field(136).map_or(u64::MAX, u64::from);
    let difficulty = field(144)
        .and_then(|bits| template::bits_to_difficulty(&format!("{bits:08x}")).ok())
        .unwrap_or(0.0);
    (found_ts, difficulty)
}

/// A consensus-level rejection: the block itself is invalid or outdated, so
/// resubmitting the same bytes can never succeed. Everything else (transport
/// errors, node restarting, unexpected responses) is worth retrying.
fn is_permanent_reject(e: &PoolError) -> bool {
    matches!(e, PoolError::SubmitBlockRejected(_))
}

/// The node answered with a JSON-RPC error object (for example -22, block
/// decode failed) rather than the call failing in transport. Only the
/// boot-time replay treats this as permanent: hex the pool built itself never
/// fails to decode, but a truncated or hand-edited archive file would, and
/// retrying it for two hours on every boot helps nobody.
fn is_node_side_error(e: &PoolError) -> bool {
    matches!(
        e,
        PoolError::Rpc(bitcoincore_rpc::Error::JsonRpc(
            bitcoincore_rpc::jsonrpc::Error::Rpc(_)
        ))
    )
}

/// `<found_block_dir>/block_<height>_<hash>.hex`
fn archive_path(dir: &str, height: u64, hash_hex: &str) -> PathBuf {
    Path::new(dir).join(format!("block_{height}_{hash_hex}.hex"))
}

/// Recover `(height, hash)` from an archive file name; `None` if the name
/// was not written by `archive_path`.
fn parse_archive_name(path: &Path) -> Option<(u64, String)> {
    let stem = path.file_name()?.to_str()?.strip_suffix(".hex")?;
    let rest = stem.strip_prefix("block_")?;
    let (height, hash) = rest.split_once('_')?;
    let height = height.parse().ok()?;
    (hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()))
        .then(|| (height, hash.to_string()))
}

/// Archive files at the top level of `dir`: blocks whose submission was never
/// confirmed. `submitted/` and `rejected/` hold the ones already dealt with.
fn list_archived_blocks(dir: &str) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return vec![];
    };
    let mut paths: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file() && p.extension().is_some_and(|x| x == "hex"))
        .collect();
    paths.sort();
    paths
}

/// Move an archive file into `<dir>/<bucket>/`. Failure is logged; the file
/// stays where it is and is retried on the next boot.
fn file_archived_block(dir: &str, path: &Path, bucket: &str) {
    let target_dir = Path::new(dir).join(bucket);
    let Some(name) = path.file_name() else { return };
    let target = target_dir.join(name);
    if let Err(e) =
        std::fs::create_dir_all(&target_dir).and_then(|_| std::fs::rename(path, &target))
    {
        warn!(
            "Could not move archived block {} to {}: {e}",
            path.display(),
            target.display()
        );
    }
}

/// Write the block hex to `<found_block_dir>/block_<height>_<hash>.hex` so the
/// block survives a crash or node outage and is replayed on the next boot if
/// its acceptance is never confirmed. Runs on a blocking thread in parallel
/// with submission. Failure is loud but non-fatal — submission proceeds
/// regardless.
fn archive_found_block(dir: &str, height: u64, hash_hex: &str, block_hex: &str) -> Option<PathBuf> {
    let path = archive_path(dir, height, hash_hex);
    let res = std::fs::create_dir_all(dir).and_then(|_| std::fs::write(&path, block_hex));
    match res {
        Ok(()) => {
            info!("Archived found block to {}", path.display());
            Some(path)
        }
        Err(e) => {
            error!(
                "Failed to archive found block {hash_hex} to {}: {e}",
                path.display()
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        archive_found_block, archive_path, failed_retry_delay, file_archived_block,
        list_archived_blocks, parse_archive_name, tip_moved, TemplateEngine,
    };
    use std::time::Duration;

    const H: &str = "00000000000000000001b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f607";

    fn temp_dir(name: &str) -> String {
        let d =
            std::env::temp_dir().join(format!("solo-pool-archive-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d.to_string_lossy().into_owned()
    }

    #[test]
    fn archive_names_round_trip() {
        let p = archive_path("d", 961_633, H);
        assert_eq!(parse_archive_name(&p), Some((961_633, H.to_string())));
        for bad in [
            "notes.txt",
            "block_x_y.hex",
            "block_1_abc.hex",
            "1_hash.hex",
        ] {
            assert_eq!(parse_archive_name(std::path::Path::new(bad)), None, "{bad}");
        }
    }

    #[test]
    fn only_unconfirmed_archives_are_listed_for_replay() {
        // A boot sees the top-level files only; a block filed under
        // submitted/ or rejected/ is done and must never be replayed.
        let dir = temp_dir("list");
        let a = archive_found_block(&dir, 1, H, "aa").unwrap();
        let b = archive_found_block(&dir, 2, H, "bb").unwrap();
        std::fs::write(std::path::Path::new(&dir).join("README"), "not a block").unwrap();
        assert_eq!(list_archived_blocks(&dir), vec![a.clone(), b.clone()]);

        file_archived_block(&dir, &a, "submitted");
        file_archived_block(&dir, &b, "rejected");
        assert!(list_archived_blocks(&dir).is_empty());
        assert!(std::path::Path::new(&dir)
            .join("submitted")
            .join(a.file_name().unwrap())
            .exists());
        assert_eq!(
            std::fs::read_to_string(
                std::path::Path::new(&dir)
                    .join("rejected")
                    .join(b.file_name().unwrap())
            )
            .unwrap(),
            "bb"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn listing_a_missing_directory_is_empty_not_fatal() {
        assert!(list_archived_blocks("/nonexistent/solo-pool-archive").is_empty());
    }

    const A: &str = "00000000000000000001b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f607";
    const B: &str = "00000000000000000002c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718";

    #[test]
    fn tip_change_forces_a_clean_job_even_on_a_non_clean_refresh() {
        // The 30s ntime tick calls refresh(false). If ZMQ missed the block, this
        // is the only thing standing between miners and a dead prevhash.
        assert!(tip_moved(Some(A), B), "a moved tip must retire old work");
        assert!(!tip_moved(Some(A), A), "an unchanged tip must not");
    }

    /// Mirrors how `refresh` combines the caller's request with the tip check.
    fn clean_for(requested: bool, current: Option<&str>, new: &str) -> bool {
        requested || tip_moved(current, new)
    }

    #[test]
    fn clean_escalation_is_one_way() {
        // The ntime tick asks for a non-clean refresh; a tip change overrides it.
        assert!(clean_for(false, Some(A), B), "ntime tick must escalate");
        // A steady tip on the ntime tick stays non-clean, so miners keep working.
        assert!(
            !clean_for(false, Some(A), A),
            "steady tip must not escalate"
        );
        // An explicit clean request is never downgraded.
        assert!(clean_for(true, Some(A), A), "explicit clean is preserved");
    }

    #[test]
    fn first_job_after_boot_is_clean() {
        assert!(tip_moved(None, A));
    }

    #[test]
    fn failed_refreshes_back_off_to_the_ntime_cadence() {
        let secs: Vec<u64> = (0..7).map(|n| failed_retry_delay(n).as_secs()).collect();
        assert_eq!(secs, [1, 2, 4, 8, 16, 30, 30]);
        assert_eq!(failed_retry_delay(u32::MAX).as_secs(), 30);
    }

    /// A node that answers every RPC with `reply(method)`; `None` is a 503.
    fn fake_rpc(
        mut reply: impl FnMut(&str) -> Option<serde_json::Value> + Send + 'static,
    ) -> String {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                loop {
                    let mut len = 0;
                    let mut line = String::new();
                    while reader.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
                        if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                            len = v.trim().parse().unwrap();
                        }
                        line.clear();
                    }
                    if len == 0 {
                        break; // the client closed the connection
                    }
                    let mut body = vec![0; len];
                    reader.read_exact(&mut body).unwrap();
                    let req: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let (status, body) = match reply(req["method"].as_str().unwrap()) {
                        None => (
                            "503 Service Unavailable",
                            "Work queue depth exceeded".to_string(),
                        ),
                        Some(result) => (
                            "200 OK",
                            serde_json::json!({
                                "id": req["id"], "error": null, "result": result
                            })
                            .to_string(),
                        ),
                    };
                    write!(
                        stream,
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    )
                    .unwrap();
                }
            }
        });
        url
    }

    /// A node whose `getblocktemplate` answers are, in order, a template on the
    /// given tip or a failure. The last answer repeats.
    fn fake_node(replies: Vec<Option<&'static str>>) -> String {
        let mut call = 0;
        fake_rpc(move |method| {
            assert_eq!(method, "getblocktemplate");
            let reply = replies[call.min(replies.len() - 1)].map(|prev| {
                serde_json::json!({
                    "version": 0x2000_0000, "previousblockhash": prev,
                    "bits": "207fffff", "curtime": 1_797_900_000,
                    "mintime": 1_797_800_000, "height": 200 + call,
                    "coinbasevalue": 5_000_000_000u64,
                    "transactions": [], "rules": ["segwit"],
                })
            });
            call += 1;
            reply
        })
    }

    fn test_config(rpc_url: String) -> crate::config::Config {
        let mut cfg: crate::config::Config =
            toml::from_str(include_str!("../../config.toml.example")).unwrap();
        cfg.pool.coinbase_address = "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080".into();
        cfg.bitcoin_rpc.url = rpc_url;
        cfg.bitcoin_rpc.cookie_path = Some("/nonexistent/.cookie".into());
        cfg.bitcoin_rpc.user = Some("u".into());
        cfg.bitcoin_rpc.password = Some("p".into());
        cfg
    }

    /// Difficulty 1 (nBits 0x1d00ffff), nTime 1,700,000,000.
    fn raw_block() -> String {
        format!("{}00f15365ffff001d00000000", "00".repeat(68))
    }

    /// Archive a block, replay it with a pool on `db_path`, and return the
    /// stats. The node has the block at `confirmations` and its tip at `tip`.
    async fn replay_with(
        dir: &str,
        db_path: Option<String>,
        confirmations: i64,
        tip: u64,
    ) -> std::sync::Arc<crate::stats::PoolStats> {
        let mut cfg = test_config(fake_rpc(move |method| {
            Some(match method {
                "submitblock" => serde_json::json!("duplicate"),
                "getblockheader" => serde_json::json!({ "confirmations": confirmations }),
                "getblockcount" => serde_json::json!(tip),
                other => panic!("unexpected call {other}"),
            })
        }));
        cfg.pool.found_block_dir = dir.to_string();
        let stats = crate::stats::PoolStats::new_with_store(db_path);
        let engine = TemplateEngine::new(
            std::sync::Arc::new(crate::bitcoin::rpc::RpcClient::new(&cfg.bitcoin_rpc).unwrap()),
            cfg.pool.clone(),
            crate::settings::RuntimeSettings::new(&cfg.pool, "regtest").unwrap(),
            stats.clone(),
            None,
            None,
        );
        engine.replay_archived_blocks().await;
        stats
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_block_confirmed_by_the_boot_replay_is_counted_once() {
        let dir = temp_dir("replay-credit");
        let db = Some(format!("{dir}/stats.sqlite"));
        let path = archive_found_block(&dir, 5, H, &raw_block()).unwrap();
        let snap = replay_with(&dir, db.clone(), 3, 7).await.snapshot();
        assert_eq!(snap.blocks_found, 1);
        assert_eq!(snap.last_block_hash, H);
        assert_eq!(snap.found_blocks[0].height, 5);
        assert_eq!(snap.found_blocks[0].ts, 1_700_000_000);
        assert_eq!(snap.found_blocks[0].network_difficulty, 1.0);
        assert!(!path.exists());

        // The same file again, as after a failed move: not counted twice.
        archive_found_block(&dir, 5, H, &raw_block()).unwrap();
        assert_eq!(replay_with(&dir, db, 3, 7).await.snapshot().blocks_found, 1);
        assert!(!path.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_replayed_block_that_lost_its_height_is_not_counted() {
        let dir = temp_dir("replay-stale");
        let path = archive_found_block(&dir, 5, H, &raw_block()).unwrap();
        let stats = replay_with(&dir, None, -1, 11).await;
        assert_eq!(stats.snapshot().blocks_found, 0);
        assert!(!path.exists(), "the node has it; no reason to replay again");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_replayed_block_the_chain_may_still_reach_is_kept() {
        // A node still catching up has not connected the block's parent; one
        // in a same-height race may switch to it.
        for tip in [3, 5, 10] {
            let dir = temp_dir(&format!("replay-undecided-{tip}"));
            let path = archive_found_block(&dir, 5, H, &raw_block()).unwrap();
            let stats = replay_with(&dir, None, -1, tip).await;
            assert_eq!(stats.snapshot().blocks_found, 0);
            assert!(path.exists(), "gave up on a block that can still win");
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_replayed_block_stays_archived_until_the_database_has_it() {
        let dir = temp_dir("replay-no-db");
        let path = archive_found_block(&dir, 5, H, &raw_block()).unwrap();
        let broken = format!("{dir}/missing/stats.sqlite");
        let stats = replay_with(&dir, Some(broken), 3, 7).await;
        assert_eq!(stats.snapshot().blocks_found, 1);
        assert!(path.exists(), "filed away with no record of it on disk");

        let stats = replay_with(&dir, Some(format!("{dir}/stats.sqlite")), 3, 7).await;
        assert_eq!(stats.snapshot().blocks_found, 1);
        assert!(!path.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_fetch_at_a_new_tip_is_retried_before_the_ntime_tick() {
        let cfg = test_config(fake_node(vec![Some(A), None, Some(B)]));
        let engine = TemplateEngine::new(
            std::sync::Arc::new(crate::bitcoin::rpc::RpcClient::new(&cfg.bitcoin_rpc).unwrap()),
            cfg.pool.clone(),
            crate::settings::RuntimeSettings::new(&cfg.pool, "regtest").unwrap(),
            crate::stats::PoolStats::new_with_store(None),
            None,
            None,
        );
        let mut jobs = engine.subscribe();
        let (tip, new_block) = tokio::sync::watch::channel(String::new());
        tokio::spawn(engine.run(new_block));

        let soon = Duration::from_secs(10);
        let first = tokio::time::timeout(soon, jobs.recv()).await.unwrap();
        let first = first.unwrap();
        // One signal for the new tip, as both detectors now share it, and the
        // fetch it causes fails.
        tip.send(B.to_string()).unwrap();
        let next = tokio::time::timeout(soon, jobs.recv())
            .await
            .expect("miners were left on the old tip until the ntime tick")
            .unwrap();
        assert_ne!(first.job.prev_hash, next.job.prev_hash);
        assert!(next.clean, "the retried job must retire the old tip's work");
    }
}
