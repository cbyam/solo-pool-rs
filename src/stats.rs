/// stats.rs
///
/// In-process pool statistics — updated by session tasks, read by the dashboard.
///
/// Uses atomics and DashMap so updates are lock-free from any async task.
use crate::mining::vardiff::ShareHistory;
use dashmap::DashMap;
use parking_lot::Mutex;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::net::IpAddr;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};
use std::time::Instant;
use tracing::{error, info, warn};

/// Offline workers idle longer than this are evicted from the in-memory stats
/// maps (their persisted best share survives, subject to the cap below). Keeps
/// per-message stats work and dashboard payloads bounded against connections
/// that mint many distinct worker names.
const IDLE_WORKER_EVICT_SECS: u64 = 86_400;

/// Maximum rows kept in `worker_best_shares` (in memory and in SQLite), keeping
/// the highest difficulties. Bounds boot-time load and dashboard growth; a solo
/// operator's real fleet is far below this.
const MAX_WORKER_BEST_SHARES: usize = 512;

/// Worker name recorded for a block credited by the boot-time replay.
const REPLAYED_BLOCK_WORKER: &str = "unknown";

/// The trailing windows (seconds) behind the 60s / 10m / 3h / 24h hashrate
/// estimates. Must match the windows the session loops pass to
/// `Vardiff::estimated_hashrate_in_window`.
const HASHRATE_WINDOW_60S: u64 = 60;
const HASHRATE_WINDOW_10M: u64 = 600;
const HASHRATE_WINDOW_3H: u64 = 10_800;
const HASHRATE_WINDOW_24H: u64 = 86_400;

/// Fraction of a trailing window still covered by an estimate computed
/// `elapsed` seconds ago, assuming shares were spread evenly across it.
/// Reaches 0.0 once the whole window postdates the estimate.
fn window_overlap(elapsed: u64, window_secs: u64) -> f64 {
    (1.0 - elapsed as f64 / window_secs as f64).max(0.0)
}

/// Minutes in the trailing window behind each worker's reject health: long
/// enough to judge a stale rate (about 240 shares at the 15 s target), short
/// enough that a miner that recovers clears the same afternoon.
const REJECT_WINDOW_MINUTES: u64 = 60;

/// Non-stale rejects remembered per worker inside the window. Honest hardware
/// sends none, so this only bounds a device that is failing badly.
const MAX_RECENT_OTHER_REJECTS: usize = 256;

/// Reject reasons caused by timing rather than by the device: work that
/// outlived its job, found after a new block or after the job aged out of the
/// history. They cannot reach zero. Every other reason is a device fault
/// (failing chip, firmware bug, config mismatch) and should never happen.
pub fn is_stale_reason(reason: &str) -> bool {
    matches!(reason, "stale" | "job_not_found")
}

/// Accepted and stale-class counts for one wall-clock minute.
#[derive(Clone, Copy, Default)]
struct MinuteCounts {
    minute: u64,
    accepted: u32,
    stale: u32,
}

/// A worker's accepted shares and rejects over the last
/// `REJECT_WINDOW_MINUTES` whole minutes (the current one included). Counts
/// live in a ring of minute buckets, so
/// memory is fixed and old minutes drop out on their own: a miner that stops
/// misbehaving clears without anyone resetting it.
#[derive(Clone)]
struct RejectWindow {
    minutes: [MinuteCounts; REJECT_WINDOW_MINUTES as usize],
    /// (unix seconds, reason) of each non-stale reject, oldest first.
    other: VecDeque<(u64, &'static str)>,
}

impl Default for RejectWindow {
    fn default() -> Self {
        Self {
            minutes: [MinuteCounts::default(); REJECT_WINDOW_MINUTES as usize],
            other: VecDeque::new(),
        }
    }
}

impl RejectWindow {
    fn bucket(&mut self, now: u64) -> &mut MinuteCounts {
        let minute = now / 60;
        let b = &mut self.minutes[(minute % REJECT_WINDOW_MINUTES) as usize];
        if b.minute != minute {
            *b = MinuteCounts {
                minute,
                ..Default::default()
            };
        }
        b
    }

    fn record_accepted(&mut self, now: u64) {
        let b = self.bucket(now);
        b.accepted = b.accepted.saturating_add(1);
    }

    fn record_stale(&mut self, now: u64) {
        let b = self.bucket(now);
        b.stale = b.stale.saturating_add(1);
    }

    fn record_other(&mut self, now: u64, reason: &'static str) {
        self.prune(now);
        if self.other.len() == MAX_RECENT_OTHER_REJECTS {
            self.other.pop_front();
        }
        self.other.push_back((now, reason));
    }

    fn prune(&mut self, now: u64) {
        let cutoff = now.saturating_sub(REJECT_WINDOW_MINUTES * 60);
        while self.other.front().is_some_and(|(ts, _)| *ts <= cutoff) {
            self.other.pop_front();
        }
    }

    /// (accepted, stale-class rejects, other rejects by reason) in the window
    /// ending at `now`.
    fn summary(&self, now: u64) -> (u64, u64, BTreeMap<String, u64>) {
        let now_minute = now / 60;
        let (mut accepted, mut stale) = (0u64, 0u64);
        for b in &self.minutes {
            if b.minute + REJECT_WINDOW_MINUTES > now_minute && b.minute <= now_minute {
                accepted += u64::from(b.accepted);
                stale += u64::from(b.stale);
            }
        }
        let cutoff = now.saturating_sub(REJECT_WINDOW_MINUTES * 60);
        let mut other = BTreeMap::new();
        for (_, reason) in self.other.iter().filter(|(ts, _)| *ts > cutoff) {
            *other.entry((*reason).to_string()).or_insert(0) += 1;
        }
        (accepted, stale, other)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Persistent store for all-time metrics
// ─────────────────────────────────────────────────────────────────────────────

/// Make the stats database readable by the pool's user only. SQLite creates
/// it under the process umask, typically 0644, and it holds the payout
/// address and per-worker history; nothing but this process needs to read it.
#[cfg(unix)]
fn restrict_to_owner(path: &str) {
    use std::os::unix::fs::PermissionsExt;
    if let Err(e) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
        warn!("Could not restrict permissions on {path}: {e}");
    }
}

#[cfg(not(unix))]
fn restrict_to_owner(_path: &str) {}

/// SQLite integers are i64 and rusqlite (0.30+) refuses `u64` at the
/// boundary rather than wrap it. Timestamps and difficulties are stored as
/// u64 everywhere else, so convert only at the read and write edges.
/// Saturating on write keeps the `?1 > column` monotonic guards correct: a
/// wrapped negative would compare below every stored value.
fn db_u64(v: u64) -> i64 {
    i64::try_from(v).unwrap_or(i64::MAX)
}

/// Read a u64 column. A negative value cannot have been written by this
/// store, so treat it as corruption and fail the read rather than clamp.
fn get_u64(row: &rusqlite::Row<'_>, idx: usize) -> Result<u64, rusqlite::Error> {
    let v = row.get::<_, i64>(idx)?;
    u64::try_from(v).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(idx, rusqlite::types::Type::Integer, Box::new(e))
    })
}

struct StatsStore {
    conn: Mutex<Connection>,
    /// The most recent write failure. Surfaced on the dashboard: a store that
    /// stops accepting writes silently loses found blocks, the round and the
    /// best shares. Cleared by a routine write that succeeds, but only while
    /// no record is missing from disk (see `lost_records`).
    write_error: Mutex<Option<String>>,
    /// How many record writes (found block, round, best values, setting) have
    /// failed, and the count that the last complete rewrite covered. While
    /// they differ, something held in memory is not on disk.
    lost_records: AtomicU64,
    rewritten_records: AtomicU64,
    /// Settings whose write failed, waiting for the rewrite. Locked only while
    /// `conn` is held, so a newer save cannot be overwritten by an older one.
    unsaved_settings: Mutex<BTreeMap<String, String>>,
}

/// The single-row values of a record rewrite, read while the connection is
/// locked (see `StatsStore::rewrite_records`).
struct LiveRecords {
    best_share_difficulty: u64,
    best_hashrate_hps: f64,
    round_work: f64,
    round_start_ts: u64,
}

const INSERT_FOUND_BLOCK: &str = "INSERT OR IGNORE INTO found_blocks
     (hash, height, worker, ts, round_work, network_difficulty)
     VALUES (?1, ?2, ?3, ?4, ?5, ?6)";
const UPSERT_WORKER_BEST: &str =
    "INSERT INTO worker_best_shares (worker, best_share_difficulty) VALUES (?1, ?2)
     ON CONFLICT(worker) DO UPDATE SET best_share_difficulty = excluded.best_share_difficulty
     WHERE excluded.best_share_difficulty > worker_best_shares.best_share_difficulty";
const UPSERT_SETTING: &str = "INSERT INTO settings (key, value) VALUES (?1, ?2)
     ON CONFLICT(key) DO UPDATE SET value = excluded.value";

fn insert_found_block_row(conn: &Connection, block: &FoundBlock) -> Result<(), rusqlite::Error> {
    conn.prepare_cached(INSERT_FOUND_BLOCK)?.execute(params![
        block.hash,
        db_u64(block.height),
        block.worker,
        db_u64(block.ts),
        block.round_work,
        block.network_difficulty
    ])?;
    Ok(())
}

/// Read one setting. No row is `Ok(None)`; a failed read is an error, so the
/// caller can tell "never saved" from "cannot tell".
fn read_setting(conn: &Connection, key: &str) -> Result<Option<String>, rusqlite::Error> {
    conn.query_row(
        "SELECT value FROM settings WHERE key = ?1",
        params![key],
        |row| row.get::<_, String>(0),
    )
    .optional()
}

/// Read one setting from a database the store could not be opened on. A
/// read-only connection gets past what usually stops the store: a file or
/// filesystem the pool cannot write, a full disk, another program's write
/// lock, or a damaged row in some other table.
fn read_setting_read_only(path: &str, key: &str) -> Result<Option<String>, rusqlite::Error> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    // A first start on a full disk leaves a database without tables. Nothing
    // was ever saved in it.
    let has_settings = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'settings'",
            [],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !has_settings {
        return Ok(None);
    }
    read_setting(&conn, key)
}

impl StatsStore {
    /// Record a failed write. The first failure after a healthy stretch logs
    /// at error level; repeats while it stays broken log as warnings.
    fn failed(&self, msg: String) {
        let mut err = self.write_error.lock();
        if err.is_none() {
            error!("Stats store write failed, persistence at risk: {msg}");
        } else {
            warn!("{msg}");
        }
        *err = Some(msg);
    }

    /// Record a failed write of something that must reach the disk later: it
    /// stays reported until `rewrite_records` has written it.
    fn record_lost(&self, msg: String) {
        self.lost_records.fetch_add(1, Ordering::SeqCst);
        self.failed(msg);
    }

    /// Whether a record held in memory is missing from disk.
    fn has_lost_records(&self) -> bool {
        self.lost_records.load(Ordering::SeqCst) != self.rewritten_records.load(Ordering::SeqCst)
    }

    /// Clear a recorded failure after a write went through. Does nothing while
    /// a record is missing from disk: this write succeeding does not mean that
    /// one was saved.
    fn succeeded(&self) {
        if self.has_lost_records() {
            return;
        }
        let mut err = self.write_error.lock();
        if err.take().is_some() {
            info!("Stats store writes recovered");
        }
    }

    fn open(path: &str) -> Result<Self, rusqlite::Error> {
        let conn = Connection::open(path)?;
        restrict_to_owner(path);
        // An operator poking at the file with the sqlite3 CLI holds a write
        // lock for the length of their transaction. Without this, every pool
        // write in that window fails immediately with SQLITE_BUSY (logged,
        // not fatal, but a lost best-share update is still lost). Wait a
        // little instead.
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute(
            "CREATE TABLE IF NOT EXISTS pool_stats (
             id INTEGER PRIMARY KEY CHECK(id = 1),
             best_share_difficulty INTEGER NOT NULL,
             best_hashrate_hps REAL NOT NULL
             )",
            [],
        )?;
        conn.execute(
            "INSERT OR IGNORE INTO pool_stats (id, best_share_difficulty, best_hashrate_hps)
             VALUES (1, 0, 0.0)",
            [],
        )?;

        // Round accounting lives on the single pool_stats row. Existing
        // databases predate these columns, so add them in place; SQLite has
        // no ADD COLUMN IF NOT EXISTS, and a duplicate-column error is the
        // expected outcome on every boot after the first.
        for ddl in [
            "ALTER TABLE pool_stats ADD COLUMN round_work REAL NOT NULL DEFAULT 0",
            "ALTER TABLE pool_stats ADD COLUMN round_start_ts INTEGER NOT NULL DEFAULT 0",
        ] {
            if let Err(e) = conn.execute(ddl, []) {
                if !e.to_string().contains("duplicate column") {
                    return Err(e);
                }
            }
        }

        conn.execute(
            "CREATE TABLE IF NOT EXISTS worker_best_shares (
             worker TEXT PRIMARY KEY,
             best_share_difficulty INTEGER NOT NULL
             )",
            [],
        )?;

        // One row per block this pool found, in the order found. The hash
        // is the key so a block credited twice (inline success racing the
        // background retrier) cannot be counted twice. round_work and
        // network_difficulty are captured at the moment the round closed,
        // so the effort of a past round survives without recomputation.
        conn.execute(
            "CREATE TABLE IF NOT EXISTS found_blocks (
             hash TEXT PRIMARY KEY,
             height INTEGER NOT NULL,
             worker TEXT NOT NULL,
             ts INTEGER NOT NULL,
             round_work REAL NOT NULL,
             network_difficulty REAL NOT NULL
             )",
            [],
        )?;

        conn.execute(
            "CREATE TABLE IF NOT EXISTS hashrate_history (
             ts INTEGER PRIMARY KEY,
             hashrate_hps REAL NOT NULL
             )",
            [],
        )?;

        conn.execute(
            "CREATE TABLE IF NOT EXISTS settings (
             key TEXT PRIMARY KEY,
             value TEXT NOT NULL
             )",
            [],
        )?;

        // One row per accepted share, kept for the longest hashrate window,
        // so a worker's 3h/24h estimates survive a pool restart (see
        // `ShareHistory`). Appended in batches by the flush task, never from
        // the share path itself.
        conn.execute(
            "CREATE TABLE IF NOT EXISTS share_log (
             worker TEXT NOT NULL,
             ts INTEGER NOT NULL,
             credited_difficulty INTEGER NOT NULL
             )",
            [],
        )?;
        conn.execute(
            "CREATE INDEX IF NOT EXISTS share_log_worker_ts ON share_log (worker, ts)",
            [],
        )?;

        let store = Self {
            conn: Mutex::new(conn),
            write_error: Mutex::new(None),
            lost_records: AtomicU64::new(0),
            rewritten_records: AtomicU64::new(0),
            unsaved_settings: Mutex::new(BTreeMap::new()),
        };
        // Enforce the row cap at boot so an attacker-inflated table from a
        // previous run is trimmed before load_values pulls it into RAM.
        store.prune_worker_best_shares(MAX_WORKER_BEST_SHARES);
        Ok(store)
    }

    fn get_setting(&self, key: &str) -> Result<Option<String>, rusqlite::Error> {
        read_setting(&self.conn.lock(), key)
    }

    fn set_setting(&self, key: &str, value: &str) -> bool {
        let conn = self.conn.lock();
        match conn.execute(UPSERT_SETTING, params![key, value]) {
            Ok(_) => {
                self.unsaved_settings.lock().remove(key);
                true
            }
            Err(e) => {
                self.unsaved_settings
                    .lock()
                    .insert(key.to_string(), value.to_string());
                self.record_lost(format!("Failed to persist setting {key}: {e}"));
                false
            }
        }
    }

    /// Keep only the `keep` highest-difficulty rows in `worker_best_shares`.
    fn prune_worker_best_shares(&self, keep: usize) {
        match self.conn.lock().execute(
            "DELETE FROM worker_best_shares WHERE worker NOT IN (
               SELECT worker FROM worker_best_shares
               ORDER BY best_share_difficulty DESC LIMIT ?1
             )",
            params![keep as i64],
        ) {
            Ok(0) => {}
            Ok(n) => info!("Pruned {n} stale worker_best_shares rows (cap {keep})"),
            Err(e) => self.failed(format!("Failed to prune worker_best_shares: {e}")),
        }
    }

    fn load_values(&self) -> Result<LoadedStats, rusqlite::Error> {
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT best_share_difficulty, best_hashrate_hps, round_work, round_start_ts
             FROM pool_stats WHERE id = 1",
        )?;
        let mut rows = stmt.query([])?;
        let mut loaded = LoadedStats::default();
        if let Some(row) = rows.next()? {
            loaded.best_share_difficulty = get_u64(row, 0)?;
            loaded.best_hashrate_hps = row.get::<_, f64>(1)?;
            loaded.round_work = row.get::<_, f64>(2)?;
            loaded.round_start_ts = get_u64(row, 3)?;
        }

        let mut stmt =
            conn.prepare("SELECT worker, best_share_difficulty FROM worker_best_shares")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let worker = row.get::<_, String>(0)?;
            let difficulty = get_u64(row, 1)?;
            loaded.worker_best_shares.insert(worker, difficulty);
        }

        let mut stmt = conn.prepare(
            "SELECT hash, height, worker, ts, round_work, network_difficulty
             FROM found_blocks ORDER BY ts ASC, height ASC",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            loaded.found_blocks.push(FoundBlock {
                hash: row.get(0)?,
                height: get_u64(row, 1)?,
                worker: row.get(2)?,
                ts: get_u64(row, 3)?,
                round_work: row.get(4)?,
                network_difficulty: row.get(5)?,
            });
        }

        Ok(loaded)
    }

    fn set_round(&self, round_work: f64, round_start_ts: u64) {
        match self.conn.lock().execute(
            "UPDATE pool_stats SET round_work = ?1, round_start_ts = ?2 WHERE id = 1",
            params![round_work, db_u64(round_start_ts)],
        ) {
            Ok(_) => self.succeeded(),
            Err(e) => self.record_lost(format!("Failed to persist round state: {e}")),
        }
    }

    fn insert_found_block(&self, block: &FoundBlock) {
        let res = insert_found_block_row(&self.conn.lock(), block);
        if let Err(e) = res {
            self.record_lost(format!("Failed to persist found block {}: {e}", block.hash));
        }
    }

    fn has_found_block(&self, hash: &str) -> bool {
        self.conn
            .lock()
            .query_row(
                "SELECT 1 FROM found_blocks WHERE hash = ?1",
                params![hash],
                |_| Ok(()),
            )
            .is_ok()
    }

    /// Write every record again from memory, in one transaction, after some
    /// write of them failed. `lost` is `lost_records` as read before the
    /// caller copied `blocks` and `workers`: memory is always updated before
    /// the write is attempted, so those copies hold everything lost up to it.
    ///
    /// `live` is called with the connection locked. A concurrent update that
    /// already reached the disk is then included, and one that has not waits
    /// for the lock and lands after this.
    fn rewrite_records(
        &self,
        lost: u64,
        blocks: &[FoundBlock],
        workers: &[(String, u64)],
        live: impl FnOnce() -> LiveRecords,
    ) {
        let mut conn = self.conn.lock();
        let mut unsaved = self.unsaved_settings.lock();
        let written = (|| -> Result<(), rusqlite::Error> {
            let tx = conn.transaction()?;
            for block in blocks {
                insert_found_block_row(&tx, block)?;
            }
            for (worker, difficulty) in workers {
                tx.prepare_cached(UPSERT_WORKER_BEST)?
                    .execute(params![worker, db_u64(*difficulty)])?;
            }
            for (key, value) in unsaved.iter() {
                tx.execute(UPSERT_SETTING, params![key, value])?;
            }
            // The best hashrate has no monotonic guard here: the failed write
            // may have been the operator's reset, which lowers it.
            let live = live();
            tx.execute(
                "UPDATE pool_stats SET
                   best_share_difficulty = MAX(best_share_difficulty, ?1),
                   best_hashrate_hps = ?2, round_work = ?3, round_start_ts = ?4
                 WHERE id = 1",
                params![
                    db_u64(live.best_share_difficulty),
                    live.best_hashrate_hps,
                    live.round_work,
                    db_u64(live.round_start_ts)
                ],
            )?;
            tx.commit()
        })();
        match written {
            Ok(()) => {
                unsaved.clear();
                self.rewritten_records.fetch_max(lost, Ordering::SeqCst);
                self.succeeded();
            }
            Err(e) => self.failed(format!("Failed to rewrite unsaved records: {e}")),
        }
    }

    // The `?1 > ...` guards (matching set_worker_best_share) make the writes
    // monotonic at the SQL level: two racing writers can call these out of
    // order, and a stale lower value must not overwrite a higher one already
    // persisted.
    fn set_best_share_difficulty(&self, difficulty: u64) {
        if let Err(e) = self.conn.lock().execute(
            "UPDATE pool_stats SET best_share_difficulty = ?1
             WHERE id = 1 AND ?1 > best_share_difficulty",
            params![db_u64(difficulty)],
        ) {
            self.record_lost(format!("Failed to persist best_share_difficulty: {e}"));
        }
    }

    fn set_best_hashrate_hps(&self, hps: f64) {
        if let Err(e) = self.conn.lock().execute(
            "UPDATE pool_stats SET best_hashrate_hps = ?1
             WHERE id = 1 AND ?1 > best_hashrate_hps",
            params![hps],
        ) {
            self.record_lost(format!("Failed to persist best_hashrate_hps: {e}"));
        }
    }

    /// Force the persisted watermark to `hps`, ignoring the monotonic guard on
    /// `set_best_hashrate_hps`. Only for an operator-initiated reset: a
    /// watermark recorded from a bad estimate can never be undone otherwise,
    /// because every normal write path refuses to lower it.
    fn force_best_hashrate_hps(&self, hps: f64) {
        if let Err(e) = self.conn.lock().execute(
            "UPDATE pool_stats SET best_hashrate_hps = ?1 WHERE id = 1",
            params![hps],
        ) {
            self.record_lost(format!("Failed to reset best_hashrate_hps: {e}"));
        }
    }

    fn record_hashrate_snapshot(&self, ts: u64, hps: f64) {
        let conn = self.conn.lock();
        if let Err(e) = conn.execute(
            "INSERT OR REPLACE INTO hashrate_history (ts, hashrate_hps) VALUES (?1, ?2)",
            params![db_u64(ts), hps],
        ) {
            self.failed(format!("Failed to record hashrate snapshot: {e}"));
            return;
        }
        self.succeeded();
        // Prune entries older than 6 months
        let cutoff = ts.saturating_sub(6 * 30 * 24 * 3600);
        let _ = conn.execute(
            "DELETE FROM hashrate_history WHERE ts < ?1",
            params![db_u64(cutoff)],
        );
    }

    fn get_hashrate_history(&self, since_ts: u64) -> Vec<(u64, f64)> {
        let conn = self.conn.lock();
        let mut stmt = match conn
            .prepare("SELECT ts, hashrate_hps FROM hashrate_history WHERE ts >= ?1 ORDER BY ts ASC")
        {
            Ok(s) => s,
            Err(_) => return vec![],
        };
        stmt.query_map(params![db_u64(since_ts)], |row| {
            Ok((get_u64(row, 0)?, row.get::<_, f64>(1)?))
        })
        .map(|rows| rows.filter_map(|r| r.ok()).collect())
        .unwrap_or_default()
    }

    /// Append a batch of shares in one transaction and drop rows older than
    /// the longest window. Returns false if the batch was not written.
    fn append_shares(&self, batch: &[LoggedShare], now: u64) -> bool {
        let mut conn = self.conn.lock();
        let tx = match conn.transaction() {
            Ok(tx) => tx,
            Err(e) => {
                self.failed(format!("Failed to open share_log transaction: {e}"));
                return false;
            }
        };
        let written = (|| -> Result<(), rusqlite::Error> {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO share_log (worker, ts, credited_difficulty) VALUES (?1, ?2, ?3)",
            )?;
            for s in batch {
                stmt.execute(params![s.worker, db_u64(s.ts), db_u64(s.credited)])?;
            }
            drop(stmt);
            tx.execute(
                "DELETE FROM share_log WHERE ts < ?1",
                params![db_u64(now.saturating_sub(HASHRATE_WINDOW_24H))],
            )?;
            Ok(())
        })();
        match written.and_then(|_| tx.commit()) {
            Ok(()) => {
                self.succeeded();
                true
            }
            Err(e) => {
                self.failed(format!(
                    "Failed to write {} shares to share_log: {e}",
                    batch.len()
                ));
                false
            }
        }
    }

    /// Every logged share for `worker` since `since_ts`, oldest first.
    fn get_shares(&self, worker: &str, since_ts: u64) -> Vec<(u64, u64)> {
        let conn = self.conn.lock();
        let mut stmt = match conn.prepare_cached(
            "SELECT ts, credited_difficulty FROM share_log
             WHERE worker = ?1 AND ts >= ?2 ORDER BY ts ASC",
        ) {
            Ok(s) => s,
            Err(e) => {
                warn!("Failed to read share_log for {worker}: {e}");
                return vec![];
            }
        };
        stmt.query_map(params![worker, db_u64(since_ts)], |row| {
            Ok((get_u64(row, 0)?, get_u64(row, 1)?))
        })
        .map(|rows| rows.filter_map(|r| r.ok()).collect())
        .unwrap_or_default()
    }

    fn set_worker_best_share(&self, worker: &str, difficulty: u64) {
        if let Err(e) = self
            .conn
            .lock()
            .execute(UPSERT_WORKER_BEST, params![worker, db_u64(difficulty)])
        {
            self.record_lost(format!(
                "Failed to persist worker_best_share for {worker}: {e}"
            ));
        }
    }
}

/// An accepted share waiting for the next `share_log` flush.
struct LoggedShare {
    worker: String,
    ts: u64,
    credited: u64,
}

/// Shares buffered past this count are dropped with a warning rather than
/// held. The flush runs every few seconds and a solo fleet logs a share
/// every several seconds per miner, so reaching this means the flush task
/// is stuck, not that the fleet is large.
const MAX_PENDING_SHARES: usize = 65_536;

/// Everything the store hands back at boot.
#[derive(Default)]
struct LoadedStats {
    best_share_difficulty: u64,
    best_hashrate_hps: f64,
    worker_best_shares: std::collections::HashMap<String, u64>,
    round_work: f64,
    round_start_ts: u64,
    found_blocks: Vec<FoundBlock>,
}

/// A block this pool found, with the round it closed.
#[derive(Clone, Debug, Serialize)]
pub struct FoundBlock {
    pub height: u64,
    pub hash: String,
    pub worker: String,
    pub ts: u64,
    /// Difficulty-work submitted in the round this block closed (the sum of
    /// credited share difficulties since the previous block, or since the
    /// pool first ran).
    pub round_work: f64,
    /// Network difficulty when the block was found; `round_work` over this
    /// is the round's effort, 1.0 being average luck.
    pub network_difficulty: f64,
}

// ─────────────────────────────────────────────────────────────────────────────
// PoolStats
// ─────────────────────────────────────────────────────────────────────────────

pub struct PoolStats {
    pub shares_accepted: AtomicU64,
    pub shares_rejected: AtomicU64,
    pub blocks_found: AtomicU64,
    pub connected_miners: AtomicU64,
    pub current_height: AtomicU64,
    pub current_coinbase_value: AtomicU64,
    pub current_block_transaction_count: AtomicU64,
    pub best_share_difficulty: AtomicU64,
    pub session_best_share_difficulty: AtomicU64,
    pub best_hashrate_hps: AtomicU64,
    pub session_best_hashrate_hps: AtomicU64,
    pub network_hashrate_hps: AtomicU64,
    pub network_difficulty: AtomicU64,
    /// Estimated difficulty change (%) at the next retarget, from epoch timestamps.
    /// Stored as f64::to_bits; NaN until first polled / right after a retarget.
    pub est_difficulty_change_pct: AtomicU64,
    pub last_block_worker: Mutex<Option<String>>,
    pub last_block_hash: Mutex<Option<String>>,
    pub last_block_ts: AtomicU64,
    /// Credited share difficulty summed since the last block this pool found
    /// (f64 bits). Divided by network difficulty it is the round's effort.
    /// Persisted on the periodic snapshot tick and when a block closes the
    /// round, so a restart loses at most one tick of work.
    round_work: AtomicU64,
    /// When the current round opened: the last found block, or the first
    /// boot with a stats store. Zero only when there is no store.
    round_start_ts: AtomicU64,
    /// Every block this pool has found, oldest first. Loaded from the store
    /// at boot, so the count and the last-block card survive restarts.
    found_blocks: Mutex<Vec<FoundBlock>>,
    // Stored as f64::to_bits so we can use AtomicU64
    worker_hashrates_60s: DashMap<String, u64>,
    worker_hashrates_10m: DashMap<String, u64>,
    worker_hashrates_3h: DashMap<String, u64>,
    worker_hashrates_24h: DashMap<String, u64>,
    /// When each worker's hashrate estimates were last recomputed. Estimates
    /// only refresh while a session is delivering traffic, so this is the
    /// anchor for decaying an offline worker's frozen values out of each
    /// window (see `worker_hashrates`).
    worker_hashrate_updated_ts: DashMap<String, u64>,
    /// Share records parked by a closed session for the worker's next one, so
    /// the 3h/24h windows carry across a miner restart (see
    /// `ShareHistory`). Present only while the worker has no live session
    /// holding the record; evicted with the rest of the worker's maps.
    worker_share_history: DashMap<String, ShareHistory>,
    /// Accepted shares not yet written to `share_log`. The share path only
    /// pushes here; `flush_share_log` drains it off the hot path.
    pending_shares: Mutex<Vec<LoggedShare>>,
    worker_protocol: DashMap<String, String>,
    /// Addresses each worker is connected from, with the number of sessions on
    /// each. Only live connections: another device may hold an old address.
    worker_addresses: DashMap<String, BTreeMap<IpAddr, usize>>,
    worker_last_submit_ts: DashMap<String, u64>,
    worker_best_shares: DashMap<String, u64>,
    worker_states: DashMap<String, WorkerState>,
    start_time: Instant,
    store: Option<StatsStore>,
    /// Why a configured store could not be opened or loaded at boot. The pool
    /// runs without persistence rather than refusing to mine, and the
    /// dashboard shows this until the next restart.
    store_open_error: Option<String>,
    /// The configured database path, for reading a setting when the store
    /// could not be opened.
    store_path: Option<String>,
}

#[derive(Clone, Serialize)]
pub struct WorkerState {
    pub worker: String,
    /// Connection protocol: "sv1" or "sv2".
    pub protocol: String,
    pub online: bool,
    pub current_vardiff: u64,
    pub shares_accepted: u64,
    pub shares_rejected: u64,
    pub shares_stale: u64,
    /// Rejected shares broken down by reason ("stale", "duplicate",
    /// "low_difficulty", ...). Keys come from the fixed reason strings at the
    /// reject sites, so cardinality is bounded. Session-lifetime, not persisted.
    pub reject_reasons: BTreeMap<String, u64>,
    pub best_share_difficulty: u64,
    pub active_sessions: u64,
    pub connected_ts: u64,
    pub last_submit_ts: u64,
    pub hashrate_60s_hps: f64,
    pub hashrate_10m_hps: f64,
    pub hashrate_3h_hps: f64,
    pub hashrate_24h_hps: f64,
    /// Accepted shares in the last hour.
    pub last_hour_accepted: u64,
    /// Stale-class rejects (stale, unknown job) in the last hour.
    pub last_hour_stale: u64,
    /// Every other reject in the last hour, by reason. Honest hardware sends
    /// none of these, so any entry points at this worker.
    pub last_hour_other_rejects: BTreeMap<String, u64>,
    /// When this worker's most recent non-stale reject arrived (unix seconds,
    /// 0 if none since the pool started) and its reason. Outlives the hour so
    /// the dashboard can show that a miner recovered.
    pub last_other_reject_ts: u64,
    pub last_other_reject_reason: Option<String>,
    #[serde(skip)]
    reject_window: RejectWindow,
}

impl PoolStats {
    pub fn new_with_store(stats_db_path: Option<String>) -> Arc<Self> {
        let store_path = stats_db_path.filter(|p| !p.is_empty());
        let (store, loaded, store_open_error) = match &store_path {
            Some(path) => match StatsStore::open(path) {
                Ok(store) => match store.load_values() {
                    Ok(loaded) => (Some(store), loaded, None),
                    Err(e) => {
                        let msg = format!("could not load stats from {path}: {e}");
                        error!("{msg}; running without persistence");
                        (None, LoadedStats::default(), Some(msg))
                    }
                },
                Err(e) => {
                    let msg = format!("could not open stats database {path}: {e}");
                    error!("{msg}; running without persistence");
                    (None, LoadedStats::default(), Some(msg))
                }
            },
            None => (None, LoadedStats::default(), None),
        };

        let worker_best_shares = DashMap::new();
        for (worker, best_share) in loaded.worker_best_shares {
            worker_best_shares.insert(worker, best_share);
        }

        // The first boot with a store opens the first round now; without a
        // store there is no round start worth reporting.
        let mut round_start_ts = loaded.round_start_ts;
        if round_start_ts == 0 {
            if let Some(store) = &store {
                round_start_ts = Self::now_secs();
                store.set_round(loaded.round_work, round_start_ts);
            }
        }
        let last_block = loaded.found_blocks.last().cloned();

        Arc::new(Self {
            shares_accepted: AtomicU64::new(0),
            shares_rejected: AtomicU64::new(0),
            blocks_found: AtomicU64::new(loaded.found_blocks.len() as u64),
            connected_miners: AtomicU64::new(0),
            current_height: AtomicU64::new(0),
            current_coinbase_value: AtomicU64::new(0),
            current_block_transaction_count: AtomicU64::new(0),
            best_share_difficulty: AtomicU64::new(loaded.best_share_difficulty),
            session_best_share_difficulty: AtomicU64::new(0),
            best_hashrate_hps: AtomicU64::new(loaded.best_hashrate_hps.to_bits()),
            session_best_hashrate_hps: AtomicU64::new(0),
            network_hashrate_hps: AtomicU64::new(0),
            network_difficulty: AtomicU64::new(f64::to_bits(0.0)),
            est_difficulty_change_pct: AtomicU64::new(f64::to_bits(f64::NAN)),
            worker_hashrates_60s: DashMap::new(),
            worker_hashrates_10m: DashMap::new(),
            worker_hashrates_3h: DashMap::new(),
            worker_hashrates_24h: DashMap::new(),
            worker_hashrate_updated_ts: DashMap::new(),
            worker_share_history: DashMap::new(),
            pending_shares: Mutex::new(Vec::new()),
            worker_protocol: DashMap::new(),
            worker_addresses: DashMap::new(),
            worker_last_submit_ts: DashMap::new(),
            worker_best_shares,
            worker_states: DashMap::new(),
            last_block_worker: Mutex::new(last_block.as_ref().map(|b| b.worker.clone())),
            last_block_hash: Mutex::new(last_block.as_ref().map(|b| b.hash.clone())),
            last_block_ts: AtomicU64::new(last_block.as_ref().map(|b| b.ts).unwrap_or(0)),
            round_work: AtomicU64::new(loaded.round_work.to_bits()),
            round_start_ts: AtomicU64::new(round_start_ts),
            found_blocks: Mutex::new(loaded.found_blocks),
            start_time: Instant::now(),
            store,
            store_open_error,
            store_path,
        })
    }

    /// Why persistence is not working, if it was configured and is not: the
    /// boot-time open failure, else the latest unrecovered write failure.
    pub fn store_error(&self) -> Option<String> {
        self.store_open_error.clone().or_else(|| {
            self.store
                .as_ref()
                .and_then(|s| s.write_error.lock().clone())
        })
    }

    /// (worker, online, last share unix seconds) for every worker still in
    /// the stats maps, for the Prometheus liveness gauges.
    pub fn worker_liveness(&self) -> Vec<(String, bool, u64)> {
        self.worker_states
            .iter()
            .map(|e| {
                let last = self
                    .worker_last_submit_ts
                    .get(e.key())
                    .map(|v| *v.value())
                    .unwrap_or(0);
                (e.key().clone(), e.value().online, last)
            })
            .collect()
    }

    /// Whether a stats database is configured at all (open or not).
    pub fn store_configured(&self) -> bool {
        self.store.is_some() || self.store_open_error.is_some()
    }

    fn persist_best_share_difficulty(&self, difficulty: u64) {
        if let Some(store) = &self.store {
            store.set_best_share_difficulty(difficulty);
        }
    }

    fn persist_best_hashrate_hps(&self, hps: f64) {
        if let Some(store) = &self.store {
            store.set_best_hashrate_hps(hps);
        }
    }

    /// Clear the all-time best-hashrate watermark, in memory and on disk.
    ///
    /// Operator-initiated only. The watermark is a monotonic maximum, so a
    /// reading produced by a faulty estimate would otherwise stand forever and
    /// no honest measurement could ever reach it. Deliberately not automatic:
    /// silently rewriting an all-time record is not something an upgrade should
    /// do on the operator's behalf.
    ///
    /// Leaves best-share records alone; those are proof of work actually done
    /// and are never invalidated by an estimator change.
    pub fn reset_best_hashrate(&self) {
        self.best_hashrate_hps
            .store(0f64.to_bits(), Ordering::Relaxed);
        self.session_best_hashrate_hps
            .store(0f64.to_bits(), Ordering::Relaxed);
        if let Some(store) = &self.store {
            store.force_best_hashrate_hps(0.0);
        }
        tracing::info!("All-time best-hashrate watermark reset by operator request");
    }

    pub fn miner_connected(&self) {
        self.connected_miners.fetch_add(1, Ordering::Relaxed);
    }

    pub fn miner_disconnected(&self) {
        self.connected_miners.fetch_sub(1, Ordering::Relaxed);
    }

    /// `difficulty` is the hash's actual difficulty (drives the best-share
    /// records); `credited` is the difficulty the share was credited at (see
    /// `Vardiff::credit_for`) and is what the round's effort sums. Summing
    /// hash difficulty instead would let one lucky share add terahashes of
    /// "work" the miner never did.
    pub fn share_accepted(&self, difficulty: u64, credited: u64) {
        self.shares_accepted.fetch_add(1, Ordering::Relaxed);

        let mut prev = self.round_work.load(Ordering::Relaxed);
        loop {
            let next = (f64::from_bits(prev) + credited as f64).to_bits();
            match self.round_work.compare_exchange_weak(
                prev,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(x) => prev = x,
            }
        }

        // CAS loop to track all-time best share
        let mut prev = self.best_share_difficulty.load(Ordering::Relaxed);
        while difficulty > prev {
            match self.best_share_difficulty.compare_exchange_weak(
                prev,
                difficulty,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    self.persist_best_share_difficulty(difficulty);
                    break;
                }
                Err(x) => prev = x,
            }
        }

        // Session best share
        let mut prev_session_best = self.session_best_share_difficulty.load(Ordering::Relaxed);
        while difficulty > prev_session_best {
            match self.session_best_share_difficulty.compare_exchange_weak(
                prev_session_best,
                difficulty,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(x) => prev_session_best = x,
            }
        }
    }

    pub fn share_rejected(&self) {
        self.shares_rejected.fetch_add(1, Ordering::Relaxed);
    }

    /// Record a block this pool found. Closes the current round: its work
    /// and the network difficulty at this moment are stored with the block,
    /// and a new round opens now. Runs after `submitblock` has succeeded,
    /// never on the path to it.
    /// Returns false if the block was already counted.
    pub fn block_found(&self, worker: &str, hash: &str, height: u64) -> bool {
        let network_difficulty = f64::from_bits(self.network_difficulty.load(Ordering::Relaxed));
        self.credit_block(worker, hash, height, None, network_difficulty)
    }

    /// Record a block found by an earlier run whose submission was only
    /// confirmed by the boot-time replay. `found_ts` and `network_difficulty`
    /// come from its header: it was found some time ago, and this process may
    /// not have built a job yet. The archive does not say which worker found
    /// it. Returns false if the block was already counted.
    pub fn replayed_block_found(
        &self,
        hash: &str,
        height: u64,
        found_ts: u64,
        network_difficulty: f64,
    ) -> bool {
        self.credit_block(
            REPLAYED_BLOCK_WORKER,
            hash,
            height,
            Some(found_ts),
            network_difficulty,
        )
    }

    fn credit_block(
        &self,
        worker: &str,
        hash: &str,
        height: u64,
        replayed_ts: Option<u64>,
        network_difficulty: f64,
    ) -> bool {
        let now = Self::now_secs();
        let ts = replayed_ts.map_or(now, |ts| ts.min(now));
        let (block, newest) = {
            let mut blocks = self.found_blocks.lock();
            // Inline success, the background retrier and the boot replay all
            // credit; the same block must not close two rounds or count twice.
            if blocks.iter().any(|b| b.hash == hash) {
                return false;
            }
            // A replayed block can be older than one already counted. That
            // later block closed the round, so this one closes nothing.
            // A live block is always the newest, whatever the clock said when
            // the others were recorded.
            let at = match replayed_ts {
                Some(_) => blocks.iter().position(|b| b.ts > ts),
                None => None,
            }
            .unwrap_or(blocks.len());
            let newest = at == blocks.len();
            let round_work = if newest {
                f64::from_bits(self.round_work.swap(0f64.to_bits(), Ordering::Relaxed))
            } else {
                0.0
            };
            let block = FoundBlock {
                height,
                hash: hash.to_string(),
                worker: worker.to_string(),
                ts,
                round_work,
                network_difficulty,
            };
            blocks.insert(at, block.clone());
            (block, newest)
        };
        self.blocks_found.fetch_add(1, Ordering::Relaxed);
        if newest {
            *self.last_block_worker.lock() = Some(worker.to_string());
            *self.last_block_hash.lock() = Some(hash.to_string());
            self.last_block_ts.store(ts, Ordering::Relaxed);
            // Now, also for a replayed block: the work counted from here on
            // starts from zero, and the start has to match it.
            self.round_start_ts.store(now, Ordering::Relaxed);
        }
        if let Some(store) = &self.store {
            store.insert_found_block(&block);
            if newest {
                store.set_round(0.0, now);
            }
        }
        true
    }

    /// Whether a counted block will still be counted after a restart: it is in
    /// the database, or there is no database configured to put it in.
    pub fn found_block_on_disk(&self, hash: &str) -> bool {
        match &self.store {
            Some(store) => store.has_found_block(hash),
            None => self.store_open_error.is_none(),
        }
    }

    /// If any record write has failed, write them all again from memory. The
    /// dashboard's alarm stays up until this succeeds. Costs two atomic loads
    /// when nothing is missing.
    pub fn rewrite_lost_records(&self) {
        let Some(store) = &self.store else { return };
        let lost = store.lost_records.load(Ordering::SeqCst);
        if !store.has_lost_records() {
            return;
        }
        // Copied before the connection is locked: the share path holds a
        // worker's map entry while it waits for the connection.
        let blocks = self.found_blocks.lock().clone();
        let workers: Vec<(String, u64)> = self
            .worker_best_shares
            .iter()
            .map(|e| (e.key().clone(), *e.value()))
            .collect();
        store.rewrite_records(lost, &blocks, &workers, || LiveRecords {
            best_share_difficulty: self.best_share_difficulty.load(Ordering::Relaxed),
            best_hashrate_hps: f64::from_bits(self.best_hashrate_hps.load(Ordering::Relaxed)),
            round_work: f64::from_bits(self.round_work.load(Ordering::Relaxed)),
            round_start_ts: self.round_start_ts.load(Ordering::Relaxed),
        });
    }

    /// Persist the running round work. Called from the periodic snapshot
    /// tick rather than per share: the value only needs to survive a restart
    /// to within one tick, and a per-share write would cost a SQLite
    /// transaction on the hot path.
    fn persist_round_state(&self) {
        if let Some(store) = &self.store {
            store.set_round(
                f64::from_bits(self.round_work.load(Ordering::Relaxed)),
                self.round_start_ts.load(Ordering::Relaxed),
            );
        }
    }

    pub fn update_height(&self, height: u64, coinbase_value: u64, transaction_count: u64) {
        self.current_height.store(height, Ordering::Relaxed);
        self.current_coinbase_value
            .store(coinbase_value, Ordering::Relaxed);
        self.current_block_transaction_count
            .store(transaction_count, Ordering::Relaxed);
    }

    pub fn update_worker_hashrate(
        &self,
        worker: &str,
        hps_60s: f64,
        hps_10m: f64,
        hps_3h: f64,
        hps_24h: f64,
    ) {
        self.worker_hashrates_60s
            .insert(worker.to_string(), hps_60s.to_bits());
        self.worker_hashrates_10m
            .insert(worker.to_string(), hps_10m.to_bits());
        self.worker_hashrates_3h
            .insert(worker.to_string(), hps_3h.to_bits());
        self.worker_hashrates_24h
            .insert(worker.to_string(), hps_24h.to_bits());
        let now = Self::now_secs();
        self.worker_hashrate_updated_ts
            .insert(worker.to_string(), now);

        // Decayed sum, so a worker that went offline at high hashrate can't
        // keep inflating the pool total (and the best-hashrate watermark).
        let total_10m: f64 = self
            .worker_hashrates_10m
            .iter()
            .map(|e| self.worker_hashrates(e.key(), now).1)
            .sum();

        // Track all-time best (persistent) and session-best (since boot).
        // CAS loops (like share_accepted's best-share tracking) so two racing
        // updaters cannot let a lower value overwrite a higher one that landed
        // between the load and the store.
        let mut prev = self.best_hashrate_hps.load(Ordering::Relaxed);
        while total_10m > f64::from_bits(prev) {
            match self.best_hashrate_hps.compare_exchange_weak(
                prev,
                total_10m.to_bits(),
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    self.persist_best_hashrate_hps(total_10m);
                    break;
                }
                Err(x) => prev = x,
            }
        }

        let mut prev_session = self.session_best_hashrate_hps.load(Ordering::Relaxed);
        while total_10m > f64::from_bits(prev_session) {
            match self.session_best_hashrate_hps.compare_exchange_weak(
                prev_session,
                total_10m.to_bits(),
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(x) => prev_session = x,
            }
        }
    }

    fn now_secs() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    /// The four windowed hashrate estimates for `worker`: (60s, 10m, 3h, 24h).
    ///
    /// Estimates only refresh while the miner's session is delivering traffic,
    /// so an offline worker's stored values would otherwise freeze at their
    /// last computed level. To keep each window honest, an offline worker's
    /// values decay linearly by the fraction of the window that has passed
    /// since the last recompute: the 60s figure reads zero after a minute
    /// offline, the 24h figure after a day. Online workers are returned as
    /// stored, since their session recomputes on every message.
    fn worker_hashrates(&self, worker: &str, now: u64) -> (f64, f64, f64, f64) {
        let get = |map: &DashMap<String, u64>| {
            map.get(worker)
                .map(|h| f64::from_bits(*h.value()))
                .unwrap_or(0.0)
        };
        let hr_60s = get(&self.worker_hashrates_60s);
        let hr_10m = get(&self.worker_hashrates_10m);
        let hr_3h = get(&self.worker_hashrates_3h);
        let hr_24h = get(&self.worker_hashrates_24h);

        let online = self
            .worker_states
            .get(worker)
            .map(|s| s.online)
            .unwrap_or(false);
        if online {
            return (hr_60s, hr_10m, hr_3h, hr_24h);
        }

        let updated = self
            .worker_hashrate_updated_ts
            .get(worker)
            .map(|v| *v.value())
            .unwrap_or(0);
        let elapsed = now.saturating_sub(updated);
        (
            hr_60s * window_overlap(elapsed, HASHRATE_WINDOW_60S),
            hr_10m * window_overlap(elapsed, HASHRATE_WINDOW_10M),
            hr_3h * window_overlap(elapsed, HASHRATE_WINDOW_3H),
            hr_24h * window_overlap(elapsed, HASHRATE_WINDOW_24H),
        )
    }

    /// Decayed 10m hashrate for every offline worker still tracked in stats.
    ///
    /// The per-worker Prometheus gauge is pushed from the session loop, so it
    /// would otherwise freeze at its last value when a miner disconnects. The
    /// background metrics task re-pushes these decayed values to keep the
    /// scrape surface in line with the dashboard. Online workers are excluded:
    /// their sessions refresh the gauge on every message, and a periodic push
    /// could overwrite a fresher session value with a stale one.
    pub fn offline_worker_hashrates_10m(&self) -> Vec<(String, f64)> {
        let now = Self::now_secs();
        let workers: Vec<String> = self
            .worker_hashrates_10m
            .iter()
            .map(|e| e.key().clone())
            .collect();
        workers
            .into_iter()
            .filter(|w| !self.worker_states.get(w).map(|s| s.online).unwrap_or(false))
            .map(|w| {
                let (_, hr_10m, _, _) = self.worker_hashrates(&w, now);
                (w, hr_10m)
            })
            .collect()
    }

    /// Record the connection protocol ("sv1" / "sv2") for a worker.
    pub fn set_worker_protocol(&self, worker: &str, protocol: &str) {
        self.worker_protocol
            .insert(worker.to_string(), protocol.to_string());
        if let Some(mut state) = self.worker_states.get_mut(worker) {
            state.protocol = protocol.to_string();
        }
    }

    pub fn mark_worker_submit(&self, worker: &str) {
        let now = Self::now_secs();
        self.worker_last_submit_ts.insert(worker.to_string(), now);
        if let Some(mut state) = self.worker_states.get_mut(worker) {
            state.last_submit_ts = now;
        }
    }

    pub fn mark_worker_online(&self, worker: &str, current_vardiff: u64) {
        let now = Self::now_secs();
        if let Some(mut state) = self.worker_states.get_mut(worker) {
            state.online = true;
            state.current_vardiff = current_vardiff;
            state.connected_ts = now;
            state.active_sessions = state.active_sessions.saturating_add(1);
        } else {
            let best_share_difficulty = self
                .worker_best_shares
                .get(worker)
                .map(|v| *v.value())
                .unwrap_or(0);

            let protocol = self
                .worker_protocol
                .get(worker)
                .map(|p| p.value().clone())
                .unwrap_or_else(|| "sv1".to_string());

            self.worker_states.insert(
                worker.to_string(),
                WorkerState {
                    worker: worker.to_string(),
                    protocol,
                    online: true,
                    current_vardiff,
                    shares_accepted: 0,
                    shares_rejected: 0,
                    shares_stale: 0,
                    reject_reasons: BTreeMap::new(),
                    best_share_difficulty,
                    active_sessions: 1,
                    connected_ts: now,
                    last_submit_ts: 0,
                    hashrate_60s_hps: 0.0,
                    hashrate_10m_hps: 0.0,
                    hashrate_3h_hps: 0.0,
                    hashrate_24h_hps: 0.0,
                    last_hour_accepted: 0,
                    last_hour_stale: 0,
                    last_hour_other_rejects: BTreeMap::new(),
                    last_other_reject_ts: 0,
                    last_other_reject_reason: None,
                    reject_window: RejectWindow::default(),
                },
            );
        }
    }

    pub fn mark_worker_offline(&self, worker: &str) {
        if let Some(mut state) = self.worker_states.get_mut(worker) {
            if state.active_sessions > 1 {
                state.active_sessions -= 1;
            } else {
                state.active_sessions = 0;
                state.online = false;
            }
        }
    }

    /// A session for `worker` opened from `address`.
    pub fn worker_at_address(&self, worker: &str, address: IpAddr) {
        *self
            .worker_addresses
            .entry(worker.to_string())
            .or_default()
            .entry(address.to_canonical())
            .or_insert(0) += 1;
    }

    /// A session for `worker` from `address` closed.
    pub fn worker_left_address(&self, worker: &str, address: IpAddr) {
        let address = address.to_canonical();
        if let Some(mut addresses) = self.worker_addresses.get_mut(worker) {
            if let Some(sessions) = addresses.get_mut(&address) {
                *sessions -= 1;
                if *sessions == 0 {
                    addresses.remove(&address);
                }
            }
        }
        self.worker_addresses
            .remove_if(worker, |_, addresses| addresses.is_empty());
    }

    /// The addresses `worker` is connected from right now.
    pub fn worker_addresses(&self, worker: &str) -> Vec<IpAddr> {
        self.worker_addresses
            .get(worker)
            .map(|a| a.keys().copied().collect())
            .unwrap_or_default()
    }

    /// Every address a worker is connected from right now, each once.
    pub fn connected_addresses(&self) -> Vec<IpAddr> {
        let all: BTreeSet<IpAddr> = self
            .worker_addresses
            .iter()
            .flat_map(|a| a.keys().copied().collect::<Vec<_>>())
            .collect();
        all.into_iter().collect()
    }

    /// Park a closing session's share record for `worker`'s next session.
    pub fn stash_share_history(&self, worker: &str, history: ShareHistory) {
        self.worker_share_history
            .insert(worker.to_string(), history);
    }

    /// Hand a parked share record to `worker`'s new session, if one exists.
    ///
    /// A record parked by a session this boot wins. Failing that, the
    /// persisted share log is consulted, which is how a worker returning
    /// after a pool restart gets its windows back. The log is read only on
    /// this first return: from then on the record lives in memory, and the
    /// log keeps growing for the next restart. A worker running two sessions
    /// under one name has both sessions' shares in the log, so the one that
    /// returns first after a restart briefly reads as both.
    pub fn take_share_history(&self, worker: &str) -> Option<ShareHistory> {
        if let Some((_, history)) = self.worker_share_history.remove(worker) {
            return Some(history);
        }
        let store = self.store.as_ref()?;
        let now = Self::now_secs();
        let rows = store.get_shares(worker, now.saturating_sub(HASHRATE_WINDOW_24H));
        let history = ShareHistory::from_unix_rows(&rows, now);
        if history.is_some() {
            info!(
                worker,
                shares = rows.len(),
                "Restored share history from the stats store"
            );
        }
        history
    }

    /// Queue an accepted share for the persisted share log. Cheap and
    /// non-blocking: a push under an uncontended mutex, and nothing at all
    /// when the pool runs without a stats store.
    pub fn log_share(&self, worker: &str, credited: u64) {
        if self.store.is_none() {
            return;
        }
        let mut pending = self.pending_shares.lock();
        if pending.len() >= MAX_PENDING_SHARES {
            warn!(
                "share_log buffer full ({} shares); dropping this share",
                pending.len()
            );
            return;
        }
        pending.push(LoggedShare {
            worker: worker.to_string(),
            ts: Self::now_secs(),
            credited,
        });
    }

    /// Write every queued share to `share_log` in one transaction and prune
    /// rows older than the longest window. Called from the background flush
    /// task and once more at shutdown. A failed write drops the batch: the
    /// log is an estimate input, and holding it would only grow the buffer.
    /// Records are different: this also writes again any that failed.
    pub fn flush_share_log(&self) {
        self.rewrite_lost_records();
        let Some(store) = &self.store else {
            return;
        };
        let batch = std::mem::take(&mut *self.pending_shares.lock());
        if batch.is_empty() {
            return;
        }
        store.append_shares(&batch, Self::now_secs());
    }

    pub fn update_worker_vardiff(&self, worker: &str, vardiff: u64) {
        if let Some(mut state) = self.worker_states.get_mut(worker) {
            state.current_vardiff = vardiff;
        } else {
            self.mark_worker_online(worker, vardiff);
        }
    }

    pub fn worker_share_accepted(&self, worker: &str, difficulty: u64) {
        if let Some(mut state) = self.worker_states.get_mut(worker) {
            state.shares_accepted += 1;
            state.reject_window.record_accepted(Self::now_secs());
            if difficulty > state.best_share_difficulty {
                state.best_share_difficulty = difficulty;
            }
        }

        let mut entry = self
            .worker_best_shares
            .entry(worker.to_string())
            .or_insert(0);
        if difficulty > *entry {
            *entry = difficulty;
            if let Some(store) = &self.store {
                store.set_worker_best_share(worker, difficulty);
            }
        }
    }

    pub fn worker_share_rejected(&self, worker: &str, reason: &'static str) {
        if let Some(mut state) = self.worker_states.get_mut(worker) {
            state.shares_rejected += 1;
            *state.reject_reasons.entry(reason.to_string()).or_insert(0) += 1;
            if reason == "stale" {
                state.shares_stale += 1;
            }
            let now = Self::now_secs();
            if is_stale_reason(reason) {
                state.reject_window.record_stale(now);
            } else {
                state.reject_window.record_other(now, reason);
                state.last_other_reject_ts = now;
                state.last_other_reject_reason = Some(reason.to_string());
            }
        }
    }

    /// Evict offline workers idle past `IDLE_WORKER_EVICT_SECS` from the
    /// in-memory maps, and bound `worker_best_shares` (memory + SQLite) to the
    /// top `MAX_WORKER_BEST_SHARES` by difficulty. Called from the background
    /// pruner task. A reconnecting evicted worker is recreated on authorize;
    /// only its session counters (accepted/rejected this boot) reset.
    pub fn prune_idle_workers(&self) {
        let cutoff = Self::now_secs().saturating_sub(IDLE_WORKER_EVICT_SECS);

        let stale: Vec<String> = self
            .worker_states
            .iter()
            .filter(|e| {
                let s = e.value();
                if s.online {
                    return false;
                }
                let last_submit = self
                    .worker_last_submit_ts
                    .get(e.key())
                    .map(|v| *v.value())
                    .unwrap_or(s.last_submit_ts);
                last_submit.max(s.connected_ts) < cutoff
            })
            .map(|e| e.key().clone())
            .collect();

        for w in &stale {
            self.worker_states.remove(w);
            self.worker_hashrates_60s.remove(w);
            self.worker_hashrates_10m.remove(w);
            self.worker_hashrates_3h.remove(w);
            self.worker_hashrates_24h.remove(w);
            self.worker_hashrate_updated_ts.remove(w);
            self.worker_share_history.remove(w);
            self.worker_protocol.remove(w);
            self.worker_last_submit_ts.remove(w);
        }
        if !stale.is_empty() {
            info!("Evicted {} idle offline workers from stats", stale.len());
        }

        // Best shares survive eviction (the dashboard still lists all-time
        // bests), bounded by count so they can't grow without limit.
        if self.worker_best_shares.len() > MAX_WORKER_BEST_SHARES {
            let mut all: Vec<(String, u64)> = self
                .worker_best_shares
                .iter()
                .map(|e| (e.key().clone(), *e.value()))
                .collect();
            all.sort_unstable_by_key(|e| std::cmp::Reverse(e.1));
            for (w, _) in all.drain(MAX_WORKER_BEST_SHARES..) {
                self.worker_best_shares.remove(&w);
            }
            if let Some(store) = &self.store {
                store.prune_worker_best_shares(MAX_WORKER_BEST_SHARES);
            }
        }
    }

    /// Read a persisted runtime setting (dashboard Settings page). `Ok(None)`
    /// means it was never saved, or that no stats database is configured. An
    /// error means it may have been saved and cannot be read. When the store
    /// did not open, the file is still tried read-only.
    pub fn load_setting(&self, key: &str) -> Result<Option<String>, String> {
        match (&self.store, &self.store_path) {
            (Some(store), _) => store.get_setting(key),
            (None, Some(path)) => read_setting_read_only(path, key),
            (None, None) => Ok(None),
        }
        .map_err(|e| e.to_string())
    }

    /// Persist a runtime setting. Returns false when it is not on disk: no
    /// stats database, or the write failed. The value still applies in memory,
    /// and a failed write is tried again with the other lost records.
    pub fn save_setting(&self, key: &str, value: &str) -> bool {
        self.store
            .as_ref()
            .map(|s| s.set_setting(key, value))
            .unwrap_or(false)
    }

    /// Whether a SQLite store backs this instance (settings persistence).
    pub fn has_store(&self) -> bool {
        self.store.is_some()
    }

    pub fn record_hashrate_snapshot(&self) {
        if let Some(store) = &self.store {
            let ts = Self::now_secs();
            let hps: f64 = self
                .worker_hashrates_10m
                .iter()
                .map(|e| self.worker_hashrates(e.key(), ts).1)
                .sum();
            store.record_hashrate_snapshot(ts, hps);
        }
        self.persist_round_state();
    }

    pub fn get_hashrate_history(&self, since_ts: u64) -> Vec<(u64, f64)> {
        self.store
            .as_ref()
            .map(|s| s.get_hashrate_history(since_ts))
            .unwrap_or_default()
    }

    pub fn set_network_hashrate(&self, hps: f64) {
        self.network_hashrate_hps
            .store(hps.to_bits(), Ordering::Relaxed);
    }

    pub fn set_network_difficulty(&self, difficulty: f64) {
        self.network_difficulty
            .store(difficulty.to_bits(), Ordering::Relaxed);
    }

    pub fn set_est_difficulty_change_pct(&self, pct: f64) {
        self.est_difficulty_change_pct
            .store(pct.to_bits(), Ordering::Relaxed);
    }

    pub fn snapshot(&self) -> StatsSnapshot {
        let now = Self::now_secs();
        let worker_hashrates: Vec<WorkerHashrate> = self
            .worker_hashrates_10m
            .iter()
            .map(|e| {
                let worker = e.key().clone();
                let (hr_60s, hr_10m, hr_3h, hr_24h) = self.worker_hashrates(&worker, now);
                WorkerHashrate {
                    worker: worker.clone(),
                    last_submit_ts: self
                        .worker_last_submit_ts
                        .get(&worker)
                        .map(|v| *v.value())
                        .unwrap_or(0),
                    hashrate_60s_hps: hr_60s,
                    hashrate_10m_hps: hr_10m,
                    hashrate_3h_hps: hr_3h,
                    hashrate_24h_hps: hr_24h,
                }
            })
            .collect();

        let total_hashrate_10m: f64 = worker_hashrates.iter().map(|w| w.hashrate_10m_hps).sum();
        let total_hashrate_60s: f64 = worker_hashrates.iter().map(|w| w.hashrate_60s_hps).sum();
        let total_hashrate_3h: f64 = worker_hashrates.iter().map(|w| w.hashrate_3h_hps).sum();
        let total_hashrate_24h: f64 = worker_hashrates.iter().map(|w| w.hashrate_24h_hps).sum();

        let best_hashrate_hps = f64::from_bits(self.best_hashrate_hps.load(Ordering::Relaxed));

        let mut seen = std::collections::HashSet::new();
        let mut worker_states: Vec<WorkerState> = self
            .worker_states
            .iter()
            .map(|e| {
                let mut state = e.value().clone();
                let worker = e.key();
                seen.insert(worker.clone());
                state.worker = worker.clone();
                let (hr_60s, hr_10m, hr_3h, hr_24h) = self.worker_hashrates(worker, now);
                state.hashrate_60s_hps = hr_60s;
                state.hashrate_10m_hps = hr_10m;
                state.hashrate_3h_hps = hr_3h;
                state.hashrate_24h_hps = hr_24h;
                if let Some(p) = self.worker_protocol.get(worker) {
                    state.protocol = p.value().clone();
                }
                state.last_submit_ts = self
                    .worker_last_submit_ts
                    .get(worker)
                    .map(|v| *v.value())
                    .unwrap_or(0);
                state.best_share_difficulty = self
                    .worker_best_shares
                    .get(worker)
                    .map(|v| *v.value())
                    .unwrap_or(state.best_share_difficulty);
                let (accepted, stale, other) = state.reject_window.summary(now);
                state.last_hour_accepted = accepted;
                state.last_hour_stale = stale;
                state.last_hour_other_rejects = other;
                state
            })
            .collect();

        for entry in self.worker_best_shares.iter() {
            let worker = entry.key();
            if seen.contains(worker) {
                continue;
            }
            worker_states.push(WorkerState {
                worker: worker.clone(),
                protocol: self
                    .worker_protocol
                    .get(worker)
                    .map(|p| p.value().clone())
                    .unwrap_or_else(|| "sv1".to_string()),
                online: false,
                current_vardiff: 0,
                shares_accepted: 0,
                shares_rejected: 0,
                shares_stale: 0,
                reject_reasons: BTreeMap::new(),
                best_share_difficulty: *entry.value(),
                active_sessions: 0,
                connected_ts: 0,
                last_submit_ts: 0,
                hashrate_60s_hps: 0.0,
                hashrate_10m_hps: 0.0,
                hashrate_3h_hps: 0.0,
                hashrate_24h_hps: 0.0,
                last_hour_accepted: 0,
                last_hour_stale: 0,
                last_hour_other_rejects: BTreeMap::new(),
                last_other_reject_ts: 0,
                last_other_reject_reason: None,
                reject_window: RejectWindow::default(),
            });
        }

        StatsSnapshot {
            shares_accepted: self.shares_accepted.load(Ordering::Relaxed),
            shares_rejected: self.shares_rejected.load(Ordering::Relaxed),
            blocks_found: self.blocks_found.load(Ordering::Relaxed),
            connected_miners: self.connected_miners.load(Ordering::Relaxed),
            current_height: self.current_height.load(Ordering::Relaxed),
            current_coinbase_value: self.current_coinbase_value.load(Ordering::Relaxed),
            current_block_transaction_count: self
                .current_block_transaction_count
                .load(Ordering::Relaxed),
            template_version: 0,
            best_share_difficulty: self.best_share_difficulty.load(Ordering::Relaxed),
            session_best_share_difficulty: self
                .session_best_share_difficulty
                .load(Ordering::Relaxed),
            best_hashrate_hps,
            total_hashrate_60s,
            total_hashrate_10m,
            total_hashrate_3h,
            total_hashrate_24h,
            worker_hashrates,
            worker_states,
            network_hashrate_hps: f64::from_bits(self.network_hashrate_hps.load(Ordering::Relaxed)),
            network_difficulty: f64::from_bits(self.network_difficulty.load(Ordering::Relaxed)),
            est_difficulty_change_pct: f64::from_bits(
                self.est_difficulty_change_pct.load(Ordering::Relaxed),
            ),
            uptime_secs: self.start_time.elapsed().as_secs(),
            session_best_hashrate_hps: f64::from_bits(
                self.session_best_hashrate_hps.load(Ordering::Relaxed),
            ),
            last_block_worker: self
                .last_block_worker
                .lock()
                .clone()
                .unwrap_or_else(|| "—".to_string()),
            last_block_hash: self
                .last_block_hash
                .lock()
                .clone()
                .unwrap_or_else(|| "—".to_string()),
            last_block_ts: self.last_block_ts.load(Ordering::Relaxed),
            round_work: f64::from_bits(self.round_work.load(Ordering::Relaxed)),
            round_start_ts: self.round_start_ts.load(Ordering::Relaxed),
            found_blocks: self.found_blocks.lock().clone(),
            template_age_secs: None,
            template_error: None,
            stats_store_error: self.store_error(),
            template_policy: None,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Snapshot (serialised as JSON for /stats)
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Serialize)]
pub struct StatsSnapshot {
    pub shares_accepted: u64,
    pub shares_rejected: u64,
    pub blocks_found: u64,
    pub connected_miners: u64,
    pub current_height: u64,
    pub current_coinbase_value: u64,
    pub current_block_transaction_count: u64,
    /// Block version of the current template. PoolStats does not track this;
    /// the dashboard fills it from the TemplateEngine (the single writer of
    /// template state) when serving /stats, so it stays 0 elsewhere. Version
    /// bits reflect the node's soft-fork signaling; exposed as raw data, no
    /// dashboard card reads it since the BIP110/RDTS one was removed.
    pub template_version: u32,
    pub best_share_difficulty: u64,
    pub session_best_share_difficulty: u64,
    pub best_hashrate_hps: f64,
    pub total_hashrate_60s: f64,
    pub total_hashrate_10m: f64,
    pub total_hashrate_3h: f64,
    pub total_hashrate_24h: f64,
    pub network_hashrate_hps: f64,
    pub network_difficulty: f64,
    pub est_difficulty_change_pct: f64,
    pub worker_hashrates: Vec<WorkerHashrate>,
    pub worker_states: Vec<WorkerState>,
    pub uptime_secs: u64,
    pub session_best_hashrate_hps: f64,
    pub last_block_worker: String,
    pub last_block_hash: String,
    pub last_block_ts: u64,
    /// Credited share difficulty summed since the last block this pool
    /// found. Over `network_difficulty` it is the current round's effort.
    pub round_work: f64,
    /// When the current round opened (unix seconds); 0 without a stats DB.
    pub round_start_ts: u64,
    /// Every block this pool has found, oldest first.
    pub found_blocks: Vec<FoundBlock>,
    /// Seconds since the template engine last built a job from a fresh
    /// getblocktemplate. PoolStats does not track this; the dashboard fills
    /// it from the TemplateEngine, like `template_version`. None before the
    /// first job.
    pub template_age_secs: Option<u64>,
    /// Why the engine could not build its last job, when it could not.
    /// Filled by the dashboard from the TemplateEngine.
    pub template_error: Option<String>,
    /// Why the stats database is not saving, when one is configured and is
    /// not: it failed to open at boot, or its latest write failed. Null when
    /// persistence is healthy or not configured.
    pub stats_store_error: Option<String>,
    /// What the template policy would decline from the current template
    /// (experimental, `[template_policy]`). Filled by the dashboard from the
    /// TemplateEngine. The key is absent while the policy is off, so `/stats`
    /// is unchanged for anyone who has not turned it on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub template_policy: Option<crate::mining::policy::PolicySnapshot>,
}

#[derive(Serialize)]
pub struct WorkerHashrate {
    pub worker: String,
    pub last_submit_ts: u64,
    pub hashrate_60s_hps: f64,
    pub hashrate_10m_hps: f64,
    pub hashrate_3h_hps: f64,
    pub hashrate_24h_hps: f64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_db() -> String {
        static TEST_DB_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let mut path = std::env::temp_dir();
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_micros();
        let id = TEST_DB_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        path.push(format!("solo_pool_rs_stats_test_{}_{}.db", ts, id));
        path.to_string_lossy().into_owned()
    }

    #[cfg(unix)]
    #[test]
    fn stats_database_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let db_path = make_temp_db();
        let _stats = PoolStats::new_with_store(Some(db_path.clone()));
        let mode = std::fs::metadata(&db_path).unwrap().permissions().mode();
        assert_eq!(
            mode & 0o777,
            0o600,
            "stats db must not be group/world readable"
        );
        std::fs::remove_file(&db_path).ok();
    }

    #[test]
    fn resetting_the_hashrate_watermark_beats_the_monotonic_guard() {
        // The watermark only ever moves up, so a reading produced by a faulty
        // estimate stands forever and no honest measurement can reach it. The
        // reset has to defeat the SQL guard and survive a restart.
        let db_path = make_temp_db();

        {
            let stats = PoolStats::new_with_store(Some(db_path.clone()));
            // An absurd reading of the kind the old share-anchored estimator
            // produced, hundreds of times above real hardware.
            stats.update_worker_hashrate("ghost", 2.27e17, 2.27e17, 2.27e17, 2.27e17);
            assert!(stats.snapshot().best_hashrate_hps > 1e17);

            stats.reset_best_hashrate();
            assert_eq!(
                stats.snapshot().best_hashrate_hps,
                0.0,
                "reset must clear the in-memory watermark"
            );
        }

        // And it must not come back on restart.
        let stats = PoolStats::new_with_store(Some(db_path.clone()));
        assert_eq!(
            stats.snapshot().best_hashrate_hps,
            0.0,
            "reset must clear the persisted watermark, not just the in-memory one"
        );

        // A later honest reading still sets a fresh watermark.
        stats.update_worker_hashrate("nerdqaxe", 4.0e13, 4.0e13, 4.0e13, 4.0e13);
        assert!(stats.snapshot().best_hashrate_hps > 0.0);

        std::fs::remove_file(db_path).ok();
    }

    #[test]
    fn resetting_the_hashrate_watermark_keeps_best_shares() {
        // Best shares are proof of work actually done; an estimator bug must
        // not be an excuse to drop them.
        let db_path = make_temp_db();
        let stats = PoolStats::new_with_store(Some(db_path.clone()));
        stats.worker_share_accepted("nerdqaxe", 794_568_949_760);
        stats.share_accepted(794_568_949_760, 4096);

        stats.reset_best_hashrate();

        assert_eq!(stats.snapshot().best_share_difficulty, 794_568_949_760);
        let states = stats.snapshot().worker_states;
        assert!(
            states
                .iter()
                .any(|w| w.best_share_difficulty == 794_568_949_760),
            "worker best share must survive a hashrate reset"
        );
        std::fs::remove_file(db_path).ok();
    }

    #[test]
    fn best_hashrate_is_persisted_across_instances() {
        let db_path = make_temp_db();
        let expected;

        {
            let stats = PoolStats::new_with_store(Some(db_path.clone()));
            stats.update_worker_hashrate(
                "nerdqaxe",
                6_000_000_000_000.0,
                6_000_000_000_000.0,
                6_000_000_000_000.0,
                6_000_000_000_000.0,
            );
            assert_eq!(stats.snapshot().best_hashrate_hps, 6_000_000_000_000.0);
            stats.update_worker_hashrate(
                "nano",
                4_000_000_000_000.0,
                4_000_000_000_000.0,
                4_000_000_000_000.0,
                4_000_000_000_000.0,
            );
            // Both workers are offline here, so their stored estimates decay by
            // `window_overlap`. If these two updates straddle a wall-clock second
            // the total lands just under 10 TH/s — so assert the watermark is in
            // range and carry the observed value across the restart, rather than
            // pinning an exact figure that depends on second boundaries.
            let live = stats.snapshot().best_hashrate_hps;
            assert!(
                (9_900_000_000_000.0..=10_000_000_000_000.0).contains(&live),
                "unexpected watermark before restart: {live}"
            );
            expected = live;
        }

        let stats = PoolStats::new_with_store(Some(db_path.clone()));
        assert_eq!(stats.snapshot().best_hashrate_hps, expected);

        std::fs::remove_file(db_path).ok();
    }

    #[test]
    fn best_share_is_persisted_across_instances() {
        let db_path = make_temp_db();

        {
            let stats = PoolStats::new_with_store(Some(db_path.clone()));
            stats.share_accepted(1_000_000, 1_000_000);
            assert_eq!(stats.snapshot().best_share_difficulty, 1_000_000);
            stats.share_accepted(1_500_000, 1_000_000);
            assert_eq!(stats.snapshot().best_share_difficulty, 1_500_000);
        }

        let stats = PoolStats::new_with_store(Some(db_path.clone()));
        assert_eq!(stats.snapshot().best_share_difficulty, 1_500_000);

        std::fs::remove_file(db_path).ok();
    }

    #[test]
    fn round_work_sums_credited_difficulty_and_a_block_closes_the_round() {
        let stats = PoolStats::new_with_store(None);
        stats.set_network_difficulty(1_000_000.0);
        // Hash difficulty is luck; only the credited difficulty is work.
        stats.share_accepted(900_000_000, 4_096);
        stats.share_accepted(5_000, 4_096);
        let snap = stats.snapshot();
        assert_eq!(snap.round_work, 8_192.0);
        assert_eq!(snap.blocks_found, 0);
        assert!(snap.found_blocks.is_empty());
        assert_eq!(snap.last_block_worker, "—");

        stats.block_found("bitaxe", "00ab", 912_401);
        let snap = stats.snapshot();
        assert_eq!(snap.round_work, 0.0, "a found block opens a fresh round");
        assert_eq!(snap.blocks_found, 1);
        assert_eq!(snap.last_block_worker, "bitaxe");
        assert_eq!(snap.last_block_hash, "00ab");
        assert!(snap.last_block_ts > 0);
        assert_eq!(snap.round_start_ts, snap.last_block_ts);
        let block = &snap.found_blocks[0];
        assert_eq!(block.height, 912_401);
        assert_eq!(
            block.round_work, 8_192.0,
            "the closed round's work rides with the block"
        );
        assert_eq!(block.network_difficulty, 1_000_000.0);
    }

    #[test]
    fn found_blocks_and_round_work_are_persisted_across_instances() {
        let db_path = make_temp_db();

        let first_round_start;
        {
            let stats = PoolStats::new_with_store(Some(db_path.clone()));
            first_round_start = stats.snapshot().round_start_ts;
            assert!(
                first_round_start > 0,
                "first boot with a store opens a round"
            );
            stats.set_network_difficulty(50.0);
            stats.share_accepted(10, 10);
            stats.block_found("w1", "aa", 100);
            stats.share_accepted(7, 7);
            // Round work reaches disk on the snapshot tick, not per share.
            stats.record_hashrate_snapshot();
        }

        let stats = PoolStats::new_with_store(Some(db_path.clone()));
        let snap = stats.snapshot();
        assert_eq!(snap.blocks_found, 1);
        assert_eq!(snap.last_block_worker, "w1");
        assert_eq!(snap.last_block_hash, "aa");
        assert_eq!(snap.found_blocks.len(), 1);
        assert_eq!(snap.found_blocks[0].height, 100);
        assert_eq!(snap.found_blocks[0].round_work, 10.0);
        assert_eq!(snap.found_blocks[0].network_difficulty, 50.0);
        assert_eq!(snap.round_work, 7.0);
        assert!(
            snap.round_start_ts >= first_round_start,
            "the round reopened at the block, not at boot"
        );

        // The same block credited again (inline success racing the retrier)
        // is not counted twice, in memory or on disk.
        stats.share_accepted(3, 3);
        stats.block_found("w1", "aa", 100);
        assert_eq!(stats.snapshot().blocks_found, 1);
        assert_eq!(
            stats.snapshot().round_work,
            10.0,
            "a duplicate must not close the round"
        );
        drop(stats);
        let stats = PoolStats::new_with_store(Some(db_path.clone()));
        assert_eq!(stats.snapshot().found_blocks.len(), 1);

        std::fs::remove_file(db_path).ok();
    }

    #[test]
    fn prune_evicts_idle_offline_workers_but_not_online_or_recent() {
        let stats = PoolStats::new_with_store(None);
        stats.mark_worker_online("online", 1_000);
        stats.mark_worker_online("idle", 1_000);
        stats.mark_worker_offline("idle");
        stats.mark_worker_online("recent", 1_000);
        stats.mark_worker_offline("recent");

        // Age "idle" past the TTL; "recent" went offline just now.
        stats.worker_states.get_mut("idle").unwrap().connected_ts =
            PoolStats::now_secs() - IDLE_WORKER_EVICT_SECS - 60;

        stats.prune_idle_workers();

        assert!(stats.worker_states.get("online").is_some());
        assert!(stats.worker_states.get("recent").is_some());
        assert!(stats.worker_states.get("idle").is_none());
    }

    #[test]
    fn parked_share_history_is_handed_over_once_and_evicted_with_the_worker() {
        use crate::config::VardiffConfig;
        use crate::mining::vardiff::Vardiff;

        let cfg = VardiffConfig {
            target_share_time_secs: 15,
            retarget_interval_secs: 60,
            min_difficulty: 1024,
            max_difficulty: 1_000_000_000,
            max_retarget_factor: 4.0,
        };
        let stats = PoolStats::new_with_store(None);
        let mut vd = Vardiff::new(cfg, 1_000);
        vd.record_share(1_000);

        stats.mark_worker_online("w", 1_000);
        stats.mark_worker_offline("w");
        stats.stash_share_history("w", vd.take_share_history());

        // The next session takes it; a second take finds nothing.
        assert!(stats.take_share_history("w").is_some());
        assert!(stats.take_share_history("w").is_none());
        assert!(stats.take_share_history("other").is_none());

        // A record the worker never came back for leaves with the worker.
        stats.stash_share_history("w", vd.take_share_history());
        stats.worker_states.get_mut("w").unwrap().connected_ts =
            PoolStats::now_secs() - IDLE_WORKER_EVICT_SECS - 60;
        stats.prune_idle_workers();
        assert!(stats.worker_share_history.get("w").is_none());
    }

    #[test]
    fn share_log_rebuilds_a_workers_windows_after_a_pool_restart() {
        use crate::config::VardiffConfig;
        use crate::mining::vardiff::Vardiff;

        let cfg = VardiffConfig {
            target_share_time_secs: 15,
            retarget_interval_secs: 60,
            min_difficulty: 1024,
            max_difficulty: 1_000_000_000,
            max_retarget_factor: 4.0,
        };
        let db_path = make_temp_db();
        let diff = 100_000u64;

        // Boot one: log some shares and shut down cleanly.
        {
            let stats = PoolStats::new_with_store(Some(db_path.clone()));
            for _ in 0..8 {
                stats.log_share("axe", diff);
            }
            // Another worker's shares must not bleed in.
            stats.log_share("other", diff);
            // Nothing is on disk until a flush.
            assert!(stats
                .store
                .as_ref()
                .unwrap()
                .get_shares("axe", 0)
                .is_empty());
            stats.flush_share_log();
            assert_eq!(stats.store.as_ref().unwrap().get_shares("axe", 0).len(), 8);

            // The eight above all carry this second's timestamp. Stand in
            // for an hour of steady mining before them so the restored
            // record has a real time base (the estimator reports nothing
            // for a record observed under 30 seconds).
            let now = PoolStats::now_secs();
            let hour: Vec<LoggedShare> = (0..240u64)
                .map(|i| LoggedShare {
                    worker: "axe".into(),
                    ts: now - 3_600 + i * 15,
                    credited: diff,
                })
                .collect();
            assert!(stats.store.as_ref().unwrap().append_shares(&hour, now));
        }

        // Boot two: the worker reconnects and its record comes back from disk.
        {
            let stats = PoolStats::new_with_store(Some(db_path.clone()));
            assert!(stats.worker_share_history.is_empty());
            let history = stats
                .take_share_history("axe")
                .expect("history restored from share_log");
            let mut vd = Vardiff::new(cfg.clone(), diff);
            vd.restore_share_history(history);
            // 248 shares over an observed hour, at full 3h-window width.
            let hps = vd.estimated_hashrate_in_window(std::time::Duration::from_secs(10_800));
            let expected = 248.0 * diff as f64 * 4_294_967_296.0 / 3_600.0;
            assert!(
                (hps - expected).abs() / expected < 0.02,
                "{hps} vs {expected}"
            );

            // The in-memory path now owns it: the log is not consulted again
            // while a parked record exists, but a worker with no parked
            // record and no rows gets nothing.
            assert!(stats.take_share_history("never-seen").is_none());
        }

        // Rows older than the longest window are pruned on flush.
        {
            let stats = PoolStats::new_with_store(Some(db_path.clone()));
            let store = stats.store.as_ref().unwrap();
            let old = PoolStats::now_secs() - HASHRATE_WINDOW_24H - 60;
            store.append_shares(
                &[LoggedShare {
                    worker: "axe".into(),
                    ts: old,
                    credited: diff,
                }],
                old,
            );
            assert_eq!(store.get_shares("axe", 0).len(), 249);
            stats.log_share("axe", diff);
            stats.flush_share_log();
            assert_eq!(
                store.get_shares("axe", 0).len(),
                249,
                "old row gone, new row in"
            );
            assert!(store.get_shares("axe", 0).iter().all(|&(ts, _)| ts > old));
        }

        // Without a store nothing is queued and nothing is restored.
        let stats = PoolStats::new_with_store(None);
        stats.log_share("axe", diff);
        assert!(stats.pending_shares.lock().is_empty());
        assert!(stats.take_share_history("axe").is_none());

        std::fs::remove_file(db_path).ok();
    }

    #[test]
    fn worker_rejects_are_counted_per_reason() {
        let stats = PoolStats::new_with_store(None);
        stats.mark_worker_online("w", 1_000);

        stats.worker_share_rejected("w", "stale");
        stats.worker_share_rejected("w", "stale");
        stats.worker_share_rejected("w", "low_difficulty");
        stats.worker_share_rejected("w", "duplicate");

        let state = stats.worker_states.get("w").unwrap();
        assert_eq!(state.shares_rejected, 4);
        assert_eq!(state.shares_stale, 2);
        assert_eq!(state.reject_reasons.get("stale"), Some(&2));
        assert_eq!(state.reject_reasons.get("low_difficulty"), Some(&1));
        assert_eq!(state.reject_reasons.get("duplicate"), Some(&1));
        assert_eq!(state.reject_reasons.get("invalid"), None);
    }

    #[test]
    fn a_store_that_will_not_open_raises_an_alarm() {
        let stats = PoolStats::new_with_store(Some(
            "/nonexistent-dir-for-solo-pool-test/pool_stats.sqlite".into(),
        ));
        assert!(stats.store_configured());
        let err = stats.snapshot().stats_store_error;
        assert!(
            err.as_deref().is_some_and(|e| e.contains("could not open")),
            "{err:?}"
        );

        let none = PoolStats::new_with_store(None);
        assert!(!none.store_configured());
        assert_eq!(none.snapshot().stats_store_error, None);
    }

    #[test]
    fn a_write_failure_is_reported_until_a_later_write_succeeds() {
        let db_path = make_temp_db();
        let stats = PoolStats::new_with_store(Some(db_path.clone()));
        assert_eq!(stats.store_error(), None);

        let store = stats.store.as_ref().unwrap();
        store.failed("Failed to persist round state: disk I/O error".into());
        assert!(stats.snapshot().stats_store_error.is_some());

        // The next routine write that goes through clears the alarm.
        store.set_round(1.0, 1);
        assert_eq!(stats.snapshot().stats_store_error, None);
        std::fs::remove_file(db_path).ok();
    }

    /// Make writes of the records fail while everything else still works, the
    /// way a brief lock or a full disk hits one write and not the next.
    fn break_record_writes(db_path: &str) {
        Connection::open(db_path)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER t1 BEFORE INSERT ON found_blocks
                   BEGIN SELECT RAISE(ABORT, 'broken'); END;
                 CREATE TRIGGER t2 BEFORE INSERT ON worker_best_shares
                   BEGIN SELECT RAISE(ABORT, 'broken'); END;
                 CREATE TRIGGER t3 BEFORE INSERT ON settings
                   BEGIN SELECT RAISE(ABORT, 'broken'); END;
                 CREATE TRIGGER t4 BEFORE UPDATE OF best_share_difficulty, best_hashrate_hps
                   ON pool_stats BEGIN SELECT RAISE(ABORT, 'broken'); END;",
            )
            .unwrap();
    }

    fn mend_record_writes(db_path: &str) {
        Connection::open(db_path)
            .unwrap()
            .execute_batch("DROP TRIGGER t1; DROP TRIGGER t2; DROP TRIGGER t3; DROP TRIGGER t4;")
            .unwrap();
    }

    #[test]
    fn records_lost_to_a_failed_write_are_written_again() {
        let db_path = make_temp_db();
        let stats = PoolStats::new_with_store(Some(db_path.clone()));
        break_record_writes(&db_path);
        stats.share_accepted(900, 10);
        stats.worker_share_accepted("axe", 900);
        stats.block_found("axe", "aa", 100);
        assert!(!stats.save_setting("coinbase_address", "old"));
        assert!(!stats.save_setting("coinbase_address", "new"));

        // Other writes still go through. They must not clear the alarm.
        stats.log_share("axe", 10);
        stats.flush_share_log();
        stats.record_hashrate_snapshot();
        assert!(
            stats.store_error().is_some(),
            "a found block is missing from disk and nothing says so"
        );

        mend_record_writes(&db_path);
        stats.flush_share_log();
        assert_eq!(stats.store_error(), None);
        drop(stats);

        let stats = PoolStats::new_with_store(Some(db_path.clone()));
        let snap = stats.snapshot();
        assert_eq!(snap.blocks_found, 1);
        assert_eq!(snap.last_block_worker, "axe");
        assert_eq!(snap.found_blocks[0].round_work, 10.0);
        assert_eq!(snap.best_share_difficulty, 900);
        assert_eq!(*stats.worker_best_shares.get("axe").unwrap(), 900);
        assert_eq!(
            stats.load_setting("coinbase_address"),
            Ok(Some("new".to_string()))
        );
        std::fs::remove_file(db_path).ok();
    }

    #[test]
    fn a_failed_best_hashrate_reset_is_written_again() {
        let db_path = make_temp_db();
        let stats = PoolStats::new_with_store(Some(db_path.clone()));
        stats.update_worker_hashrate("w", 5.0, 5.0, 5.0, 5.0);
        break_record_writes(&db_path);
        stats.reset_best_hashrate();
        mend_record_writes(&db_path);
        stats.flush_share_log();
        drop(stats);
        let stats = PoolStats::new_with_store(Some(db_path.clone()));
        assert_eq!(stats.snapshot().best_hashrate_hps, 0.0);
        std::fs::remove_file(db_path).ok();
    }

    #[test]
    fn a_setting_saved_after_a_failed_save_is_not_overwritten_by_it() {
        let db_path = make_temp_db();
        let stats = PoolStats::new_with_store(Some(db_path.clone()));
        break_record_writes(&db_path);
        assert!(!stats.save_setting("coinbase_address", "old"));
        mend_record_writes(&db_path);
        assert!(stats.save_setting("coinbase_address", "new"));
        stats.flush_share_log();
        assert_eq!(stats.store_error(), None);
        assert_eq!(
            stats.load_setting("coinbase_address"),
            Ok(Some("new".to_string()))
        );
        std::fs::remove_file(db_path).ok();
    }

    #[test]
    fn a_replayed_block_is_counted_once_and_in_order() {
        let db_path = make_temp_db();
        let stats = PoolStats::new_with_store(Some(db_path.clone()));
        stats.share_accepted(10, 10);
        let now = PoolStats::now_secs();
        assert!(stats.replayed_block_found("bb", 101, now - 50, 7.0));
        assert!(!stats.replayed_block_found("bb", 101, now - 50, 7.0));
        stats.share_accepted(3, 3);
        let round_start = stats.snapshot().round_start_ts;
        assert!(round_start >= now, "the open round starts with its work");
        // Older than a block already counted: it joins the list, and neither
        // the last block nor the running round changes.
        assert!(stats.replayed_block_found("aa", 100, now - 90, 7.0));

        stats.persist_round_state();
        for stats in [stats, PoolStats::new_with_store(Some(db_path.clone()))] {
            let snap = stats.snapshot();
            assert_eq!(snap.blocks_found, 2);
            assert_eq!(snap.last_block_hash, "bb");
            assert_eq!(snap.last_block_ts, now - 50);
            assert_eq!(snap.last_block_worker, REPLAYED_BLOCK_WORKER);
            assert_eq!(snap.round_work, 3.0);
            let rows: Vec<_> = snap
                .found_blocks
                .iter()
                .map(|b| (b.hash.as_str(), b.round_work))
                .collect();
            assert_eq!(rows, [("aa", 0.0), ("bb", 10.0)]);
        }
        std::fs::remove_file(db_path).ok();
    }

    #[test]
    fn a_live_block_closes_the_round_even_behind_a_future_timestamp() {
        let stats = PoolStats::new_with_store(None);
        stats.block_found("w", "ahead", 1);
        // Recorded while the host clock ran an hour fast.
        stats.found_blocks.lock()[0].ts += 3600;
        stats.share_accepted(5, 5);
        stats.block_found("w", "new", 2);
        let snap = stats.snapshot();
        assert_eq!(snap.last_block_hash, "new");
        assert_eq!(snap.round_work, 0.0);
        assert_eq!(snap.found_blocks[1].round_work, 5.0);
    }

    #[test]
    fn a_saved_setting_is_read_even_when_the_store_does_not_open() {
        let db_path = make_temp_db();
        let stats = PoolStats::new_with_store(Some(db_path.clone()));
        assert_eq!(stats.load_setting("coinbase_address"), Ok(None));
        assert!(stats.save_setting("coinbase_address", "saved"));
        drop(stats);
        // A damaged value elsewhere makes the store unusable.
        Connection::open(&db_path)
            .unwrap()
            .execute("UPDATE pool_stats SET best_share_difficulty = -1", [])
            .unwrap();
        let stats = PoolStats::new_with_store(Some(db_path.clone()));
        assert!(!stats.has_store());
        assert_eq!(
            stats.load_setting("coinbase_address"),
            Ok(Some("saved".to_string()))
        );
        std::fs::remove_file(db_path).ok();

        // An empty file proves nothing was saved. The store is kept from
        // opening here by asking for the read directly.
        let empty = make_temp_db();
        std::fs::write(&empty, "").unwrap();
        assert_eq!(read_setting_read_only(&empty, "coinbase_address"), Ok(None));
        std::fs::remove_file(empty).ok();

        // Nothing to read is an error, never "no address was saved".
        let gone = PoolStats::new_with_store(Some(
            "/nonexistent-dir-for-solo-pool-test/pool_stats.sqlite".into(),
        ));
        assert!(gone.load_setting("coinbase_address").is_err());
        let none = PoolStats::new_with_store(None);
        assert_eq!(none.load_setting("coinbase_address"), Ok(None));
    }

    #[test]
    fn a_worker_address_lasts_as_long_as_its_sessions() {
        let stats = PoolStats::new_with_store(None);
        let a: IpAddr = "192.168.1.5".parse().unwrap();
        let b: IpAddr = "192.168.1.6".parse().unwrap();
        // An Avalon opens several sessions; a dual-stack socket reports mapped
        // addresses.
        stats.worker_at_address("w", a);
        stats.worker_at_address("w", "::ffff:192.168.1.5".parse().unwrap());
        stats.worker_at_address("w", b);
        assert_eq!(stats.worker_addresses("w"), [a, b]);
        // Two names on one device are one address.
        stats.worker_at_address("v", a);
        assert_eq!(stats.connected_addresses(), [a, b]);
        stats.worker_left_address("v", a);
        stats.worker_left_address("w", a);
        assert_eq!(stats.worker_addresses("w"), [a, b]);
        stats.worker_left_address("w", a);
        stats.worker_left_address("w", b);
        assert!(stats.worker_addresses("w").is_empty());
        assert!(stats.worker_addresses.is_empty(), "nothing left behind");
    }

    #[test]
    fn reject_window_counts_the_last_hour_and_forgets_older_minutes() {
        let mut win = RejectWindow::default();
        // Start on a minute boundary: the window is 60 whole minutes, so the
        // oldest partial minute would otherwise be recycled for the newest.
        let t0 = 60 * 16_667;
        for i in 0..240 {
            win.record_accepted(t0 + i * 15);
        }
        win.record_stale(t0 + 100);
        win.record_other(t0 + 200, "invalid");
        win.record_other(t0 + 300, "duplicate");
        win.record_other(t0 + 400, "invalid");

        let (accepted, stale, other) = win.summary(t0 + 3_599);
        assert_eq!(accepted, 240);
        assert_eq!(stale, 1);
        assert_eq!(other.get("invalid"), Some(&2));
        assert_eq!(other.get("duplicate"), Some(&1));

        // An hour after the last fault the miner reads clean again: the
        // faults and the minutes they landed in have left the window.
        let (_, stale, other) = win.summary(t0 + 400 + 3_600);
        assert_eq!(stale, 0);
        assert!(other.is_empty(), "recovered miner still flagged: {other:?}");
    }

    #[test]
    fn reject_window_bounds_a_flood_of_device_faults() {
        let mut win = RejectWindow::default();
        for i in 0..(MAX_RECENT_OTHER_REJECTS as u64 + 50) {
            win.record_other(1_000_000 + i, "invalid");
        }
        assert_eq!(win.other.len(), MAX_RECENT_OTHER_REJECTS);
    }

    #[test]
    fn stale_class_rejects_do_not_mark_a_device_fault() {
        let stats = PoolStats::new_with_store(None);
        stats.mark_worker_online("w", 1_000);
        stats.worker_share_accepted("w", 2_000);
        stats.worker_share_rejected("w", "stale");
        stats.worker_share_rejected("w", "job_not_found");

        let snap = stats.snapshot();
        let w = snap.worker_states.iter().find(|w| w.worker == "w").unwrap();
        assert_eq!(w.last_hour_accepted, 1);
        assert_eq!(w.last_hour_stale, 2);
        assert!(w.last_hour_other_rejects.is_empty());
        assert_eq!(w.last_other_reject_ts, 0);

        stats.worker_share_rejected("w", "low_difficulty");
        let snap = stats.snapshot();
        let w = snap.worker_states.iter().find(|w| w.worker == "w").unwrap();
        assert_eq!(w.last_hour_other_rejects.get("low_difficulty"), Some(&1));
        assert!(w.last_other_reject_ts > 0);
        assert_eq!(
            w.last_other_reject_reason.as_deref(),
            Some("low_difficulty")
        );
    }

    #[test]
    fn worker_best_shares_bounded_in_memory_and_on_disk() {
        let db_path = make_temp_db();
        {
            let stats = PoolStats::new_with_store(Some(db_path.clone()));
            for i in 0..MAX_WORKER_BEST_SHARES + 100 {
                stats.worker_share_accepted(&format!("w{i}"), i as u64 + 1);
            }
            stats.prune_idle_workers();
            assert_eq!(stats.worker_best_shares.len(), MAX_WORKER_BEST_SHARES);
            // Highest difficulties survive.
            assert!(stats
                .worker_best_shares
                .get(&format!("w{}", MAX_WORKER_BEST_SHARES + 99))
                .is_some());
            assert!(stats.worker_best_shares.get("w0").is_none());
        }
        // Reopen: boot-time prune + load stay within the cap.
        let stats = PoolStats::new_with_store(Some(db_path.clone()));
        assert!(stats.worker_best_shares.len() <= MAX_WORKER_BEST_SHARES);

        std::fs::remove_file(db_path).ok();
    }

    #[test]
    fn worker_best_share_is_persisted_across_instances() {
        let db_path = make_temp_db();

        {
            let stats = PoolStats::new_with_store(Some(db_path.clone()));
            stats.mark_worker_online("w1", 1_000);
            stats.worker_share_accepted("w1", 1000);
            stats.worker_share_accepted("w1", 4000);

            let ss = stats.snapshot();
            let w1 = ss.worker_states.iter().find(|w| w.worker == "w1").unwrap();
            assert_eq!(w1.best_share_difficulty, 4000);
        }

        let stats = PoolStats::new_with_store(Some(db_path.clone()));
        let ss = stats.snapshot();
        let w1 = ss.worker_states.iter().find(|w| w.worker == "w1").unwrap();
        assert_eq!(w1.best_share_difficulty, 4000);

        std::fs::remove_file(db_path).ok();
    }

    const TH: f64 = 1e12;

    /// Backdate a worker's last hashrate recompute so decay tests don't sleep.
    fn backdate_hashrate_update(stats: &PoolStats, worker: &str, secs_ago: u64) {
        stats
            .worker_hashrate_updated_ts
            .insert(worker.to_string(), PoolStats::now_secs() - secs_ago);
    }

    #[test]
    fn offline_worker_hashrate_decays_out_of_each_window() {
        let stats = PoolStats::new_with_store(None);
        stats.mark_worker_online("axe", 1024);
        stats.update_worker_hashrate("axe", TH, TH, TH, TH);
        stats.mark_worker_offline("axe");

        // 700s offline: past the 60s and 10m windows, partway into 3h and 24h.
        backdate_hashrate_update(&stats, "axe", 700);

        let ss = stats.snapshot();
        assert_eq!(ss.total_hashrate_60s, 0.0);
        assert_eq!(ss.total_hashrate_10m, 0.0);
        // Tolerances cover the clock ticking between backdating and snapshot.
        let tol_3h = 3.0 * TH / HASHRATE_WINDOW_3H as f64;
        let tol_24h = 3.0 * TH / HASHRATE_WINDOW_24H as f64;
        assert!((ss.total_hashrate_3h - TH * (1.0 - 700.0 / 10_800.0)).abs() < tol_3h);
        assert!((ss.total_hashrate_24h - TH * (1.0 - 700.0 / 86_400.0)).abs() < tol_24h);

        // Per-worker rows decay the same way, in both dashboard shapes.
        let row = &ss.worker_hashrates[0];
        assert_eq!(row.hashrate_60s_hps, 0.0);
        assert_eq!(row.hashrate_10m_hps, 0.0);
        let state = ss.worker_states.iter().find(|w| w.worker == "axe").unwrap();
        assert_eq!(state.hashrate_10m_hps, 0.0);
        assert!(state.hashrate_3h_hps > 0.0);
    }

    #[test]
    fn offline_worker_hashrate_zeroes_after_the_longest_window() {
        let stats = PoolStats::new_with_store(None);
        stats.mark_worker_online("axe", 1024);
        stats.update_worker_hashrate("axe", TH, TH, TH, TH);
        stats.mark_worker_offline("axe");

        backdate_hashrate_update(&stats, "axe", HASHRATE_WINDOW_24H);

        let ss = stats.snapshot();
        assert_eq!(ss.total_hashrate_60s, 0.0);
        assert_eq!(ss.total_hashrate_10m, 0.0);
        assert_eq!(ss.total_hashrate_3h, 0.0);
        assert_eq!(ss.total_hashrate_24h, 0.0);
    }

    #[test]
    fn online_worker_hashrate_is_not_decayed() {
        let stats = PoolStats::new_with_store(None);
        stats.mark_worker_online("axe", 1024);
        stats.update_worker_hashrate("axe", TH, TH, TH, TH);

        // Even with a stale recompute timestamp, online workers report the
        // stored values; their session refreshes them on every message.
        backdate_hashrate_update(&stats, "axe", 700);

        let ss = stats.snapshot();
        assert_eq!(ss.total_hashrate_60s, TH);
        assert_eq!(ss.total_hashrate_10m, TH);
        assert_eq!(ss.total_hashrate_3h, TH);
        assert_eq!(ss.total_hashrate_24h, TH);
    }

    #[test]
    fn offline_worker_hashrates_10m_decays_and_skips_online_workers() {
        let stats = PoolStats::new_with_store(None);
        stats.mark_worker_online("gone", 1024);
        stats.update_worker_hashrate("gone", TH, TH, TH, TH);
        stats.mark_worker_offline("gone");
        stats.mark_worker_online("live", 1024);
        stats.update_worker_hashrate("live", TH, TH, TH, TH);

        // 300s offline: halfway through the 10m window.
        backdate_hashrate_update(&stats, "gone", 300);

        let rows = stats.offline_worker_hashrates_10m();
        assert_eq!(rows.len(), 1);
        let (worker, hps) = &rows[0];
        assert_eq!(worker, "gone");
        let tol = 3.0 * TH / HASHRATE_WINDOW_10M as f64;
        assert!((hps - 0.5 * TH).abs() < tol);

        // Past the window the reported value bottoms out at zero.
        backdate_hashrate_update(&stats, "gone", HASHRATE_WINDOW_10M + 60);
        assert_eq!(stats.offline_worker_hashrates_10m()[0].1, 0.0);
    }

    #[test]
    fn reconnecting_worker_hashrate_resumes_from_fresh_estimates() {
        let stats = PoolStats::new_with_store(None);
        stats.mark_worker_online("axe", 1024);
        stats.update_worker_hashrate("axe", TH, TH, TH, TH);
        stats.mark_worker_offline("axe");
        backdate_hashrate_update(&stats, "axe", HASHRATE_WINDOW_24H);
        assert_eq!(stats.snapshot().total_hashrate_10m, 0.0);

        stats.mark_worker_online("axe", 1024);
        stats.update_worker_hashrate("axe", 2.0 * TH, 2.0 * TH, 2.0 * TH, 2.0 * TH);

        let ss = stats.snapshot();
        assert_eq!(ss.total_hashrate_10m, 2.0 * TH);
        assert_eq!(ss.total_hashrate_24h, 2.0 * TH);
    }

    #[test]
    fn offline_worker_does_not_inflate_best_hashrate_watermark() {
        let stats = PoolStats::new_with_store(None);
        stats.mark_worker_online("a", 1024);
        stats.update_worker_hashrate("a", TH, TH, TH, TH);
        stats.mark_worker_offline("a");
        backdate_hashrate_update(&stats, "a", HASHRATE_WINDOW_24H);

        // A second worker updating must not see worker "a"'s frozen 1 TH/s in
        // the pool total that feeds the best-hashrate watermark.
        stats.mark_worker_online("b", 1024);
        stats.update_worker_hashrate("b", TH, TH, TH, TH);

        assert_eq!(stats.snapshot().session_best_hashrate_hps, TH);
    }
}
