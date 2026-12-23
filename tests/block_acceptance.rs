//! End-to-end block-acceptance test — the one test that exercises the path no
//! unit test can reach: assembling a real block and having a real `bitcoind`
//! accept it onto the chain.
//!
//! It spins up `bitcoind -regtest`, launches the actual pool binary against it,
//! connects over the live Stratum V1 socket as a miner would, grinds a nonce
//! that meets the job's own network target (on regtest about one hash in two,
//! and the pool accepts any network-target hash as a block regardless of the
//! share target), submits it, and asserts the node accepted it: the chain
//! advances and the new block's coinbase pays the pool's configured address.
//! Because it mines block **1** of a fresh chain it also covers the BIP34
//! small-height coinbase encoding.
//!
//! This guards the bugs that are otherwise invisible until a real block-find:
//! prev-hash byte order, BIP34 height, merkle root, witness commitment, coinbase
//! structure, and the submit path itself.
//!
//! A second test does the same over Stratum V2: a Noise initiator that pins
//! the authority key the pool generated, an extended channel, a header built
//! from `NewExtendedMiningJob` + `SetNewPrevHash`, and `SubmitSharesExtended`.
//! It is the only check of the SV2 job and submit path against a real node,
//! and of the Noise transport against a client that is not the pool's own
//! code under test.
//!
//! Ignored by default (needs `bitcoind` + `bitcoin-cli`). Run it explicitly:
//!
//! ```text
//! cargo test --release --test block_acceptance -- --ignored --nocapture
//! ```
//!
//! Binaries are found via `$BITCOIND` / `$BITCOIN_CLI`, else `bitcoind` /
//! `bitcoin-cli` on `PATH`.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// ─────────────────────────────────────────────────────────────────────────────
// External binaries
// ─────────────────────────────────────────────────────────────────────────────

fn bitcoind_bin() -> String {
    std::env::var("BITCOIND").unwrap_or_else(|_| "bitcoind".into())
}
fn bitcoin_cli_bin() -> String {
    std::env::var("BITCOIN_CLI").unwrap_or_else(|_| "bitcoin-cli".into())
}
/// Whether the node binaries can run, probed once per test process.
///
/// Once, because the tests run in parallel and Knots writes `settings.json`
/// into its default datadir even for `-version`: two probes at the same time
/// race on renaming that file and the loser exits 1, which made one of the
/// two tests skip itself while the other ran. And when `$BITCOIND` is set,
/// as it is in CI, a failed probe panics rather than skipping, so a broken
/// install cannot turn the job green by skipping everything.
fn have_binaries() -> bool {
    let ok = node_version().is_some();
    if !ok && std::env::var_os("BITCOIND").is_some() {
        panic!(
            "$BITCOIND is set but `{} -version` or `{} -version` failed",
            bitcoind_bin(),
            bitcoin_cli_bin()
        );
    }
    ok
}

/// `bitcoind -version` output, or `None` if either binary fails to run.
/// Probed once per test process, for the reason given on `have_binaries`.
fn node_version() -> Option<&'static str> {
    static PROBED: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    PROBED
        .get_or_init(|| {
            let probe = |b: &str| {
                Command::new(b)
                    .arg("-version")
                    .stderr(Stdio::null())
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
                    .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            };
            let version = probe(&bitcoind_bin())?;
            probe(&bitcoin_cli_bin())?;
            Some(version)
        })
        .as_deref()
}

// ─────────────────────────────────────────────────────────────────────────────
// Regtest node, controlled via bitcoin-cli
// ─────────────────────────────────────────────────────────────────────────────

struct Regtest {
    datadir: PathBuf,
    rpc_port: u16,
    child: Child,
}
impl Regtest {
    fn start_with(datadir: &Path, rpc_port: u16, p2p_port: u16, extra: &[String]) -> Self {
        std::fs::create_dir_all(datadir).unwrap();
        let child = Command::new(bitcoind_bin())
            // No inbound P2P: the node also binds an onion port at P2P port
            // + 1, which can land on a port another free_port() call handed
            // out, and the node then fails to start (review guide, rule 15).
            .arg("-listen=0")
            .args(extra)
            .arg("-regtest")
            .arg(format!("-datadir={}", datadir.display()))
            .arg(format!("-rpcport={rpc_port}"))
            .arg(format!("-port={p2p_port}"))
            .arg("-rpcbind=127.0.0.1")
            .arg("-rpcallowip=127.0.0.1")
            .arg("-fallbackfee=0.0001")
            .arg("-server=1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn bitcoind");
        let rt = Regtest {
            datadir: datadir.to_path_buf(),
            rpc_port,
            child,
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if rt.cli(&["getblockchaininfo"]).is_ok() {
                return rt;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        panic!("bitcoind RPC did not become ready");
    }
    fn cli(&self, args: &[&str]) -> Result<String, String> {
        let out = Command::new(bitcoin_cli_bin())
            .arg("-regtest")
            .arg(format!("-datadir={}", self.datadir.display()))
            .arg(format!("-rpcport={}", self.rpc_port))
            .args(args)
            .output()
            .map_err(|e| e.to_string())?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    }
    fn cookie_path(&self) -> PathBuf {
        self.datadir.join("regtest").join(".cookie")
    }
}
impl Drop for Regtest {
    fn drop(&mut self) {
        let _ = self.cli(&["stop"]);
        std::thread::sleep(Duration::from_millis(500));
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Pool process under test
// ─────────────────────────────────────────────────────────────────────────────

struct Pool {
    child: Child,
}
impl Pool {
    fn start(cfg_path: &Path, stratum_port: u16) -> Self {
        // Keep the pool's output beside its config, so a boot failure in CI
        // says why instead of only "port never opened".
        let log_path = cfg_path.with_extension("log");
        let log = std::fs::File::create(&log_path).expect("create pool log");
        let mut pool = Pool {
            child: Command::new(env!("CARGO_BIN_EXE_solo-pool-rs"))
                .arg(cfg_path)
                .stdout(log.try_clone().expect("clone pool log"))
                .stderr(log)
                .spawn()
                .expect("spawn pool"),
        };
        if !wait_for_port(stratum_port, Duration::from_secs(20)) {
            // A signal death (SIGSEGV, SIGILL) prints nothing, so say whether
            // the process is still running or how it ended.
            let status = match pool.child.try_wait() {
                Ok(Some(s)) => format!("exited: {s}"),
                Ok(None) => "still running".to_string(),
                Err(e) => format!("unknown: {e}"),
            };
            panic!(
                "pool stratum port never opened ({status}); pool output:\n{}",
                std::fs::read_to_string(&log_path).unwrap_or_default()
            );
        }
        pool
    }

    /// Send SIGTERM (what `systemctl stop` sends) and wait for the process to
    /// exit on its own. Returns the exit status, or None if it did not exit
    /// within `timeout`.
    #[cfg(unix)]
    fn stop_gracefully(&mut self, timeout: Duration) -> Option<std::process::ExitStatus> {
        let _ = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status();
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.child.try_wait() {
                return Some(status);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    }
}
impl Drop for Pool {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Wait up to `timeout` for a `.hex` file to appear in `dir`.
fn wait_for_hex_file(dir: &Path, timeout: Duration) -> Option<PathBuf> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(entries) = std::fs::read_dir(dir) {
            if let Some(p) = entries
                .filter_map(|e| e.ok().map(|e| e.path()))
                .find(|p| p.extension().is_some_and(|x| x == "hex"))
            {
                return Some(p);
            }
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// A free port no other test in this process was given. The probe socket is
/// closed again before the port is used, so the kernel can hand the same port
/// to a test running in parallel. Two pools on one port is the bad case: the
/// second exits, and its test mines against the other test's pool until that
/// one is stopped.
fn free_port() -> u16 {
    static HANDED_OUT: Mutex<BTreeSet<u16>> = Mutex::new(BTreeSet::new());
    loop {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        if HANDED_OUT.lock().unwrap().insert(port) {
            return port;
        }
    }
}

fn wait_for_port(port: u16, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

// ─────────────────────────────────────────────────────────────────────────────
// SHA-256 (hardware SHA-NI via sha2::compress256, with midstate) for the grind
// ─────────────────────────────────────────────────────────────────────────────

use sha2::compress256;
use sha2::digest::generic_array::{typenum::U64, GenericArray};
use sha2::{Digest, Sha256};

const H0: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

/// One 64-byte SHA-256 block compression. `sha2` dispatches to hardware SHA
/// extensions at runtime, so this is ~10–40× the scalar path.
#[inline(always)]
fn compress(state: &mut [u32; 8], block: &[u8; 64]) {
    let ga = GenericArray::<u8, U64>::clone_from_slice(block);
    compress256(state, &[ga]);
}

/// Full SHA-256d of an arbitrary message (cold paths: coinbase, merkle).
fn sha256d(msg: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    out.copy_from_slice(&Sha256::digest(Sha256::digest(msg)));
    out
}

/// SHA-256d of an 80-byte block header given its 76-byte prefix and nonce, via
/// the midstate trick. Shared by the grind's inner loop logic and a correctness
/// test that pins it against the library's full hash.
fn header_hash(prefix: &[u8; 76], nonce: u32) -> [u8; 32] {
    let mut mid = H0;
    let mut blk1 = [0u8; 64];
    blk1.copy_from_slice(&prefix[..64]);
    compress(&mut mid, &blk1);

    let mut blk2 = [0u8; 64];
    blk2[..12].copy_from_slice(&prefix[64..76]);
    blk2[12..16].copy_from_slice(&nonce.to_le_bytes());
    blk2[16] = 0x80;
    blk2[62] = 0x02; // 640-bit length
    blk2[63] = 0x80;
    let mut st = mid;
    compress(&mut st, &blk2);

    let mut blk2b = [0u8; 64];
    for i in 0..8 {
        blk2b[i * 4..i * 4 + 4].copy_from_slice(&st[i].to_be_bytes());
    }
    blk2b[32] = 0x80;
    blk2b[62] = 0x01; // 256-bit length
    let mut st2 = H0;
    compress(&mut st2, &blk2b);

    let mut d = [0u8; 32];
    for i in 0..8 {
        d[i * 4..i * 4 + 4].copy_from_slice(&st2[i].to_be_bytes());
    }
    d
}

/// Expand a compact `nbits` into a 32-byte big-endian target, as the node
/// does (`CBigNum::SetCompact` semantics).
fn compact_to_target_be(nbits: u32) -> [u8; 32] {
    let exponent = (nbits >> 24) as usize;
    let mantissa = nbits & 0x007f_ffff;
    let mut t = [0u8; 32];
    if exponent <= 3 {
        let v = mantissa >> (8 * (3 - exponent));
        t[29..32].copy_from_slice(&v.to_be_bytes()[1..4]);
    } else {
        let m = mantissa.to_be_bytes();
        // The three mantissa bytes sit `exponent` bytes up from the low end.
        let hi = 32 - exponent;
        t[hi..hi + 3].copy_from_slice(&m[1..4]);
    }
    t
}

/// Exactly mirror the pool's `meets_target`: reverse the 32-byte hash and
/// require it `<= target` as a big-endian number. Using the same predicate
/// guarantees the miner never submits a share the pool would reject.
fn meets_target(d: &[u8; 32], target: &[u8; 32]) -> bool {
    for i in 0..32 {
        let hb = d[31 - i];
        if hb < target[i] {
            return true;
        }
        if hb > target[i] {
            return false;
        }
    }
    true
}

// ─────────────────────────────────────────────────────────────────────────────
// Stratum miner
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Clone)]
struct Notify {
    job_id: String,
    prev_internal: [u8; 32],
    coinb1: Vec<u8>,
    coinb2: Vec<u8>,
    merkle_branch: Vec<[u8; 32]>,
    version: u32,
    nbits: u32,
    ntime: u32,
}

fn parse_notify(v: &serde_json::Value) -> Notify {
    let p = v.get("params").unwrap().as_array().unwrap();
    let mut prev_internal = [0u8; 32];
    prev_internal.copy_from_slice(&hex::decode(p[1].as_str().unwrap()).unwrap());
    // Stratum prev-hash → header internal bytes: swap each 4-byte word.
    for chunk in prev_internal.chunks_mut(4) {
        chunk.reverse();
    }
    let merkle_branch = p[4]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| {
            let mut a = [0u8; 32];
            a.copy_from_slice(&hex::decode(b.as_str().unwrap()).unwrap());
            a
        })
        .collect();
    Notify {
        job_id: p[0].as_str().unwrap().to_string(),
        prev_internal,
        coinb1: hex::decode(p[2].as_str().unwrap()).unwrap(),
        coinb2: hex::decode(p[3].as_str().unwrap()).unwrap(),
        merkle_branch,
        version: u32::from_str_radix(p[5].as_str().unwrap(), 16).unwrap(),
        nbits: u32::from_str_radix(p[6].as_str().unwrap(), 16).unwrap(),
        ntime: u32::from_str_radix(p[7].as_str().unwrap(), 16).unwrap(),
    }
}

/// Block until a JSON line satisfying `pred` arrives; return it.
fn read_until(
    reader: &mut impl BufRead,
    pred: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        assert!(Instant::now() < deadline, "timed out reading from pool");
        let mut line = String::new();
        let n = reader.read_line(&mut line).expect("read line");
        assert!(n > 0, "pool closed connection");
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) {
            if pred(&v) {
                return v;
            }
        }
    }
}

/// Non-blocking drain of any buffered `mining.notify` lines, returning the most
/// recent job (or `current` if none arrived). Keeps the mined job fresh so a
/// slow grind doesn't submit against a job that rotated out of pool history.
fn refresh_job(reader: &mut BufReader<TcpStream>, current: Notify) -> Notify {
    // Set the timeout on the very fd the BufReader reads from.
    reader
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(150)))
        .unwrap();
    let mut latest = current;
    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                    if v.get("method").and_then(|m| m.as_str()) == Some("mining.notify") {
                        latest = parse_notify(&v);
                    }
                }
            }
            Err(_) => break, // WouldBlock / timeout
        }
    }
    reader.get_ref().set_read_timeout(None).unwrap();
    latest
}

/// Build the 76-byte header prefix (everything but the nonce) for a given
/// extranonce2, using the standard Stratum conventions a real ASIC uses.
fn header_prefix(job: &Notify, extranonce1: &[u8], extranonce2: &[u8]) -> [u8; 76] {
    let mut coinbase = job.coinb1.clone();
    coinbase.extend_from_slice(extranonce1);
    coinbase.extend_from_slice(extranonce2);
    coinbase.extend_from_slice(&job.coinb2);
    let mut root = sha256d(&coinbase);
    for branch in &job.merkle_branch {
        let mut buf = [0u8; 64];
        buf[..32].copy_from_slice(&root);
        buf[32..].copy_from_slice(branch);
        root = sha256d(&buf);
    }
    let mut hdr = [0u8; 76];
    hdr[0..4].copy_from_slice(&job.version.to_le_bytes());
    hdr[4..36].copy_from_slice(&job.prev_internal);
    hdr[36..68].copy_from_slice(&root);
    hdr[68..72].copy_from_slice(&job.ntime.to_le_bytes());
    hdr[72..76].copy_from_slice(&job.nbits.to_le_bytes());
    hdr
}

/// Cap on a single nonce sweep. The pool re-broadcasts a job every 30 s
/// (ntime refresh) and keeps 8 jobs of history, so a job id is forgotten
/// about 4 minutes after broadcast; a share ground for longer than that is
/// rejected with "Job not found" no matter how valid it is. On regtest the
/// grind finishes in a handful of hashes, so this is a safety net for a
/// network with a real target; it stays comfortably inside the window.
const GRIND_CHUNK: Duration = Duration::from_secs(120);

/// Multi-threaded grind for a nonce whose sha256d(header) meets `target`.
/// Returns the nonce, or None if the deadline passes or the whole 2^32 space
/// holds no solution.
fn grind_to_target(prefix: &[u8; 76], target: &[u8; 32], deadline: Instant) -> Option<u32> {
    // The hash's four most significant bytes are the last SHA-256 state word,
    // byte-reversed. Comparing that word first skips the full 32-byte compare
    // for every hash that cannot possibly qualify.
    let top_word = u32::from_be_bytes([target[0], target[1], target[2], target[3]]);
    let nthreads = std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(4);
    let found = Arc::new(AtomicI64::new(-1));
    let stop = Arc::new(AtomicBool::new(false));

    // Midstate over header block 1 (constant across nonces), shared by threads.
    let mut midstate = H0;
    let mut blk1 = [0u8; 64];
    blk1.copy_from_slice(&prefix[..64]);
    compress(&mut midstate, &blk1);
    let tail12: [u8; 12] = prefix[64..76].try_into().unwrap();

    std::thread::scope(|s| {
        for tid in 0..nthreads {
            let found = found.clone();
            let stop = stop.clone();
            s.spawn(move || {
                let mut blk2 = [0u8; 64];
                blk2[..12].copy_from_slice(&tail12);
                blk2[16] = 0x80;
                blk2[62] = 0x02; // 640-bit length
                blk2[63] = 0x80;
                let mut blk2b = [0u8; 64];
                blk2b[32] = 0x80;
                blk2b[62] = 0x01; // 256-bit length
                let mut n = tid;
                let mut counter = 0u32;
                loop {
                    // Check the stop flag and deadline occasionally, not
                    // every iteration.
                    counter = counter.wrapping_add(1);
                    if counter.is_multiple_of(8192)
                        && (stop.load(Ordering::Relaxed) || Instant::now() >= deadline)
                    {
                        return;
                    }
                    blk2[12..16].copy_from_slice(&n.to_le_bytes());
                    let mut st = midstate;
                    compress(&mut st, &blk2);
                    for i in 0..8 {
                        blk2b[i * 4..i * 4 + 4].copy_from_slice(&st[i].to_be_bytes());
                    }
                    let mut st2 = H0;
                    compress(&mut st2, &blk2b);
                    if st2[7].swap_bytes() <= top_word {
                        let mut d = [0u8; 32];
                        for i in 0..8 {
                            d[i * 4..i * 4 + 4].copy_from_slice(&st2[i].to_be_bytes());
                        }
                        if meets_target(&d, target) {
                            found.store(n as i64, Ordering::SeqCst);
                            stop.store(true, Ordering::SeqCst);
                            return;
                        }
                    }
                    match n.checked_add(nthreads) {
                        Some(next) => n = next,
                        None => return,
                    }
                }
            });
        }
    });
    let f = found.load(Ordering::SeqCst);
    (f >= 0).then_some(f as u32)
}

/// The chunk deadline must abort a sweep promptly, or a slow runner is back
/// to grinding past the pool's job retention window. An already-expired
/// deadline gives the grinder no time at all: it must come back empty within
/// the per-thread check interval, not after sweeping 2^32 nonces.
#[test]
fn grind_respects_deadline() {
    let prefix = [0u8; 76];
    let t0 = Instant::now();
    // Diff-1 target: no chance of a lucky hit before the first deadline check.
    let result = grind_to_target(&prefix, &compact_to_target_be(0x1d00_ffff), Instant::now());
    assert!(result.is_none(), "expired deadline still returned a nonce");
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "grind ran {:?} past an expired deadline",
        t0.elapsed()
    );
}

// ─────────────────────────────────────────────────────────────────────────────
// The test
// ─────────────────────────────────────────────────────────────────────────────

/// A fresh regtest chain with a wallet, and a pool config pointing at it.
/// `name` keeps the temp directories of tests running in parallel apart;
/// `extra_config` is appended to the pool config.
struct Harness {
    tmp: PathBuf,
    node: Regtest,
    payout: String,
    stratum_port: u16,
    cfg_path: PathBuf,
}

fn harness(name: &str, extra_config: &str) -> Harness {
    harness_with(name, extra_config, &[])
}

fn harness_with(name: &str, extra_config: &str, node_args: &[String]) -> Harness {
    let tmp = std::env::temp_dir().join(format!("solo-pool-e2e-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let node = Regtest::start_with(&tmp.join("node"), free_port(), free_port(), node_args);
    let rpc_port = node.rpc_port;

    node.cli(&["createwallet", "e2e"]).expect("createwallet");
    let payout = node.cli(&["getnewaddress"]).expect("getnewaddress");
    assert_eq!(node.cli(&["getblockcount"]).unwrap(), "0", "fresh chain");

    let stratum_port = free_port();
    let dash_port = free_port();
    let cookie = node.cookie_path();
    let cdl = Instant::now() + Duration::from_secs(10);
    while !cookie.exists() && Instant::now() < cdl {
        std::thread::sleep(Duration::from_millis(100));
    }
    let cfg_path = tmp.join("pool.toml");
    std::fs::write(
        &cfg_path,
        format!(
            r#"
[pool]
listen_addr = "127.0.0.1:{stratum_port}"
coinbase_address = "{payout}"
coinbase_tag = "/solo-pool-rs-e2e/"
initial_difficulty = 1
extranonce1_size = 4
extranonce2_size = 4
max_connections = 16
idle_timeout_secs = 1800
found_block_dir = "{found}"

[bitcoin_rpc]
url = "http://127.0.0.1:{rpc_port}"
cookie_path = "{cookie}"
timeout_secs = 10

[zmq]
hashblock_endpoint = "tcp://127.0.0.1:1"
poll_fallback = true
poll_interval_ms = 500

[vardiff]
target_share_time_secs = 15
retarget_interval_secs = 60
min_difficulty = 1
max_difficulty = 65536
max_retarget_factor = 4.0

[security]
max_connections_per_ip = 64
max_shares_per_sec = 500
ban_duration_secs = 0
max_invalid_shares = 50
max_message_bytes = 8192

[metrics]
prometheus_addr = "127.0.0.1:{dash_port}"
stats_db_path = ""

[logging]
level = "info"
json = false
{extra_config}
"#,
            found = tmp.join("found-blocks").display(),
            cookie = cookie.display(),
        ),
    )
    .unwrap();

    Harness {
        tmp,
        node,
        payout,
        stratum_port,
        cfg_path,
    }
}

/// The node must have block 1 on its chain, paying `payout`, with the BIP34
/// small-height encoding (a scriptSig starting with OP_1).
fn assert_block_one_pays(node: &Regtest, payout: &str) {
    let mut height = String::new();
    let hdl = Instant::now() + Duration::from_secs(5);
    while Instant::now() < hdl {
        height = node.cli(&["getblockcount"]).unwrap();
        if height == "1" {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(height, "1", "node did not accept the block onto the chain");

    let hash = node.cli(&["getblockhash", "1"]).unwrap();
    let block: serde_json::Value =
        serde_json::from_str(&node.cli(&["getblock", &hash, "2"]).unwrap()).unwrap();
    let coinbase = &block["tx"][0];
    let paid = coinbase["vout"][0]["scriptPubKey"]["address"]
        .as_str()
        .unwrap();
    assert_eq!(paid, payout, "coinbase did not pay the configured address");

    let script_sig = coinbase["vin"][0]["coinbase"].as_str().unwrap();
    assert!(
        script_sig.starts_with("51"),
        "block-1 coinbase scriptSig should start with OP_1 (0x51): {script_sig}"
    );
}

#[test]
#[ignore = "needs bitcoind/bitcoin-cli; run with: cargo test --release --test block_acceptance -- --ignored --nocapture"]
fn pool_block_is_accepted_by_node() {
    if !have_binaries() {
        eprintln!("SKIP: bitcoind/bitcoin-cli not found (set $BITCOIND / $BITCOIN_CLI)");
        return;
    }

    let Harness {
        tmp,
        node,
        payout,
        stratum_port,
        cfg_path,
    } = harness("sv1", "");
    let mut pool = Pool::start(&cfg_path, stratum_port);

    // ── Connect as an SV1 miner ───────────────────────────────────────────────
    let stream = TcpStream::connect(("127.0.0.1", stratum_port)).unwrap();
    stream.set_nodelay(true).unwrap();
    let mut writer = stream.try_clone().unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let send = |w: &mut TcpStream, s: &str| {
        w.write_all(s.as_bytes()).unwrap();
        w.write_all(b"\n").unwrap();
    };

    send(
        &mut writer,
        r#"{"id":1,"method":"mining.subscribe","params":["e2e/1.0"]}"#,
    );
    let sub = read_until(&mut reader, |v| {
        v.get("id").and_then(|i| i.as_u64()) == Some(1)
    });
    let subres = sub.get("result").unwrap().as_array().unwrap();
    let extranonce1 = hex::decode(subres[1].as_str().unwrap()).unwrap();
    let en2_size = subres[2].as_u64().unwrap() as usize;

    send(
        &mut writer,
        r#"{"id":2,"method":"mining.authorize","params":["e2e.worker","x"]}"#,
    );
    read_until(&mut reader, |v| {
        v.get("id").and_then(|i| i.as_u64()) == Some(2)
    });
    let first = read_until(&mut reader, |v| {
        v.get("method").and_then(|m| m.as_str()) == Some("mining.notify")
    });
    let mut job = parse_notify(&first);

    // ── Grind + submit, refreshing the job per sweep, until accepted ──────────
    let t0 = Instant::now();
    let mut en2: u32 = 0;
    let mut accepted = false;
    while t0.elapsed() < Duration::from_secs(900) {
        job = refresh_job(&mut reader, job);
        en2 += 1;
        let e2_bytes = en2.to_be_bytes()[4 - en2_size..].to_vec();
        // Mine with ntime one second below the template's curtime. That is
        // consensus-valid (block 1's mintime is the genesis time + 1) and is
        // what a miner whose clock lags the pool's produces; the pool used to
        // reject it as out of range before hashing, losing the block. The
        // node's acceptance below proves the relaxed floor is still sound.
        let mut ground = job.clone();
        ground.ntime = job.ntime - 1;
        let prefix = header_prefix(&ground, &extranonce1, &e2_bytes);
        // Grind to the job's own network target. The pool checks the network
        // target before the share target, so on regtest (nbits 0x207fffff,
        // about one hash in two) this is a block even though it is far below
        // the pool's diff-1 share floor. Grinding a diff-1 share here used to
        // cost 2^32 hashes and timed out on slow CI runners.
        let target = compact_to_target_be(job.nbits);
        let Some(nonce) = grind_to_target(&prefix, &target, Instant::now() + GRIND_CHUNK) else {
            continue; // sweep exhausted or chunk deadline hit; re-sync and roll
        };
        eprintln!(
            "found network-target nonce {nonce} in {:.1}s (job {}, nbits {:08x}, en2 #{en2})",
            t0.elapsed().as_secs_f64(),
            job.job_id,
            job.nbits
        );
        send(
            &mut writer,
            &format!(
                r#"{{"id":100,"method":"mining.submit","params":["e2e.worker","{}","{}","{:08x}","{:08x}"]}}"#,
                job.job_id,
                hex::encode(&e2_bytes),
                ground.ntime,
                nonce,
            ),
        );
        let resp = read_until(&mut reader, |v| {
            v.get("id").and_then(|i| i.as_u64()) == Some(100)
        });
        if resp.get("result").and_then(|r| r.as_bool()) == Some(true) {
            accepted = true;
            break;
        }
        eprintln!("submit not accepted ({resp}); re-syncing and retrying");
    }
    assert!(
        accepted,
        "pool never accepted a submitted block within 15 min"
    );

    // ── Verify on-chain ───────────────────────────────────────────────────────
    assert_block_one_pays(&node, &payout);

    // ── Archive lifecycle: confirmed block filed under submitted/ ─────────────
    let found_dir = tmp.join("found-blocks");
    let submitted = wait_for_hex_file(&found_dir.join("submitted"), Duration::from_secs(10))
        .expect("confirmed block's archive file was not moved to submitted/");
    assert!(
        wait_for_hex_file(&found_dir, Duration::from_secs(1)).is_none(),
        "a confirmed block must not remain at the archive top level"
    );

    eprintln!("✅ block 1 accepted by node; coinbase pays {payout}");

    // ── Graceful shutdown + boot-time replay ─────────────────────────────────
    // Re-seed the archive as if the pool had died before confirming the
    // block, stop the pool the way systemd does, and start it again: the
    // replay must resubmit (the node answers "duplicate", which is success)
    // and file the block under submitted/ once more.
    #[cfg(unix)]
    {
        let reseeded = found_dir.join(submitted.file_name().unwrap());
        std::fs::copy(&submitted, &reseeded).unwrap();
        std::fs::remove_file(&submitted).unwrap();

        let status = pool
            .stop_gracefully(Duration::from_secs(10))
            .expect("pool did not exit within 10 s of SIGTERM");
        assert!(
            status.success(),
            "pool exited abnormally on SIGTERM: {status}"
        );
        eprintln!("✅ pool exited cleanly on SIGTERM");

        let pool = Pool::start(&cfg_path, stratum_port);
        let replayed = wait_for_hex_file(&found_dir.join("submitted"), Duration::from_secs(20))
            .expect("replayed block was not filed under submitted/ after restart");
        assert_eq!(replayed.file_name(), reseeded.file_name());
        assert!(
            !reseeded.exists(),
            "replayed block must leave the top level"
        );
        assert!(
            pool_log(&cfg_path).contains("is on the node's best chain"),
            "the replayed block was not counted"
        );
        eprintln!("✅ archived block replayed on restart and confirmed by node");
        drop(pool);
    }

    drop(pool);
    drop(node);
    let _ = std::fs::remove_dir_all(&tmp);
}

// ─────────────────────────────────────────────────────────────────────────────
// Template policy, enforce mode
// ─────────────────────────────────────────────────────────────────────────────

/// The pool's fee delta (`mining::enforce::POOL_FEE_DELTA`).
const POOL_FEE_DELTA: i64 = -1_000_000_003;

/// Knots policy relaxed so the test's declined transactions reach its
/// mempool, the way a Core node takes them.
fn knots_permissive_args() -> Vec<String> {
    vec!["-datacarriersize=1000".into(), "-rejectparasites=0".into()]
}

/// Uses the cached probe: a second `-version` run in parallel with others
/// races on Knots' `settings.json` and can read as "not Knots".
fn node_is_knots() -> bool {
    node_version().is_some_and(|v| v.contains("Knots"))
}

fn cli_json(node: &Regtest, args: &[&str]) -> serde_json::Value {
    let out = node
        .cli(args)
        .unwrap_or_else(|e| panic!("bitcoin-cli {args:?}: {e}"));
    serde_json::from_str(&out).unwrap_or(serde_json::Value::String(out))
}

/// Fund `raw_hex` from confirmed coins only (so no test transaction spends
/// another's change by accident), sign and send it. Returns `(txid, change
/// vout)`.
fn fund_sign_send(node: &Regtest, raw_hex: &str) -> (String, Option<u32>) {
    let funded = cli_json(
        node,
        &["fundrawtransaction", raw_hex, r#"{"minconf":1}"#, "false"],
    );
    let change = funded["changepos"]
        .as_i64()
        .filter(|p| *p >= 0)
        .map(|p| p as u32);
    let signed = cli_json(
        node,
        &[
            "signrawtransactionwithwallet",
            funded["hex"].as_str().unwrap(),
        ],
    );
    assert_eq!(signed["complete"], true, "signing failed: {signed}");
    let txid = node
        .cli(&["sendrawtransaction", signed["hex"].as_str().unwrap()])
        .expect("sendrawtransaction");
    (txid, change)
}

/// A transaction paying `outputs` (createrawtransaction syntax), with
/// `locktime`.
fn send_outputs(node: &Regtest, outputs: &str, locktime: u32) -> (String, Option<u32>) {
    let raw = node
        .cli(&["createrawtransaction", "[]", outputs, &locktime.to_string()])
        .expect("createrawtransaction");
    fund_sign_send(node, &raw)
}

/// A transaction with one zero-value output carrying `script` (hex), which
/// createrawtransaction cannot express: built by hand, version 2, no inputs.
fn send_script_output(node: &Regtest, script_hex: &str) -> String {
    let script = hex::decode(script_hex).unwrap();
    let mut raw = vec![2, 0, 0, 0, 0x00, 0x01];
    raw.extend_from_slice(&0u64.to_le_bytes());
    raw.push(script.len() as u8);
    raw.extend_from_slice(&script);
    raw.extend_from_slice(&[0, 0, 0, 0]);
    fund_sign_send(node, &hex::encode(raw)).0
}

/// The txids the node's own `getblocktemplate` would mine now.
fn template_txids(node: &Regtest) -> Vec<String> {
    let t = cli_json(node, &["getblocktemplate", r#"{"rules":["segwit"]}"#]);
    t["transactions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["txid"].as_str().unwrap().to_string())
        .collect()
}

/// Txids carrying the pool's delta (any non-zero multiple of it).
fn pool_deltas(node: &Regtest) -> Vec<String> {
    let p = cli_json(node, &["getprioritisedtransactions"]);
    p.as_object()
        .unwrap()
        .iter()
        .filter(|(_, e)| {
            let d = e["fee_delta"].as_i64().unwrap_or(0);
            d != 0 && d % POOL_FEE_DELTA == 0
        })
        .map(|(t, _)| t.clone())
        .collect()
}

fn wait_for(timeout: Duration, mut f: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    f()
}

/// A minimal SV1 miner for the enforce test.
struct Sv1Miner {
    writer: TcpStream,
    reader: BufReader<TcpStream>,
    extranonce1: Vec<u8>,
    en2_size: usize,
    en2: u32,
}

impl Sv1Miner {
    fn connect(port: u16) -> Self {
        let stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.set_nodelay(true).unwrap();
        let mut m = Sv1Miner {
            writer: stream.try_clone().unwrap(),
            reader: BufReader::new(stream),
            extranonce1: vec![],
            en2_size: 4,
            en2: 0,
        };
        m.send(r#"{"id":1,"method":"mining.subscribe","params":["e2e/1.0"]}"#);
        let sub = read_until(&mut m.reader, |v| v["id"].as_u64() == Some(1));
        let res = sub["result"].as_array().unwrap();
        m.extranonce1 = hex::decode(res[1].as_str().unwrap()).unwrap();
        m.en2_size = res[2].as_u64().unwrap() as usize;
        m.send(r#"{"id":2,"method":"mining.authorize","params":["e2e.enforce","x"]}"#);
        read_until(&mut m.reader, |v| v["id"].as_u64() == Some(2));
        m
    }

    fn send(&mut self, s: &str) {
        self.writer.write_all(s.as_bytes()).unwrap();
        self.writer.write_all(b"\n").unwrap();
    }

    /// The next `mining.notify` satisfying `pred` (given the job and its
    /// clean flag).
    fn next_job(&mut self, pred: impl Fn(&Notify, bool) -> bool) -> Notify {
        loop {
            let v = read_until(&mut self.reader, |v| v["method"] == "mining.notify");
            let job = parse_notify(&v);
            let clean = v["params"][8].as_bool().unwrap_or(false);
            if pred(&job, clean) {
                return job;
            }
        }
    }

    /// Grind `job` to its network target and submit; true if accepted.
    fn mine(&mut self, job: &Notify) -> bool {
        for _ in 0..8 {
            self.en2 += 1;
            let e2 = self.en2.to_be_bytes()[4 - self.en2_size..].to_vec();
            let prefix = header_prefix(job, &self.extranonce1, &e2);
            let target = compact_to_target_be(job.nbits);
            let Some(nonce) = grind_to_target(&prefix, &target, Instant::now() + GRIND_CHUNK)
            else {
                continue;
            };
            self.send(&format!(
                r#"{{"id":100,"method":"mining.submit","params":["e2e.enforce","{}","{}","{:08x}","{:08x}"]}}"#,
                job.job_id,
                hex::encode(&e2),
                job.ntime,
                nonce
            ));
            let resp = read_until(&mut self.reader, |v| v["id"].as_u64() == Some(100));
            return resp["result"].as_bool() == Some(true);
        }
        false
    }
}

/// Longer than the pool's refetch after a dirty template (6.5 s), so a job
/// read after this wait comes from a template fetched after the deltas.
const REFETCH_WAIT: Duration = Duration::from_secs(7);

/// Rewrite the `[zmq]` and `[template_policy]` sections. `rules`: extra
/// `[template_policy]` lines, one per line.
fn set_policy_config(
    cfg_path: &Path,
    mode: &str,
    zmq_block: u16,
    zmq_rawtx: Option<u16>,
    rules: &str,
) {
    let cfg = std::fs::read_to_string(cfg_path).unwrap();
    let start = cfg.find("[zmq]").unwrap();
    let end = start + cfg[start..].find("\n\n").unwrap();
    let rawtx = zmq_rawtx
        .map(|p| format!("rawtx_endpoint = \"tcp://127.0.0.1:{p}\"\n"))
        .unwrap_or_default();
    let zmq = format!(
        "[zmq]\nhashblock_endpoint = \"tcp://127.0.0.1:{zmq_block}\"\n{rawtx}\
         poll_fallback = true\npoll_interval_ms = 500"
    );
    let mut cfg = format!("{}{}{}", &cfg[..start], zmq, &cfg[end..]);
    if let Some(i) = cfg.find("[template_policy]") {
        cfg.truncate(i);
    }
    cfg.push_str(&format!(
        "[template_policy]\nmode = \"{mode}\"\nreject_tokens = true\n{rules}"
    ));
    std::fs::write(cfg_path, cfg).unwrap();
}

fn pool_log(cfg_path: &Path) -> String {
    std::fs::read_to_string(cfg_path.with_extension("log")).unwrap_or_default()
}

#[test]
#[ignore = "needs bitcoind/bitcoin-cli; run with: cargo test --release --test block_acceptance -- --ignored --nocapture"]
fn enforce_mode_keeps_declined_transactions_out_of_mined_blocks() {
    if !have_binaries() {
        eprintln!("SKIP: bitcoind/bitcoin-cli not found (set $BITCOIND / $BITCOIN_CLI)");
        return;
    }
    let knots = node_is_knots();
    let zmq_rawtx = free_port();
    let zmq_block = free_port();
    let mut node_args = vec![
        format!("-zmqpubrawtx=tcp://127.0.0.1:{zmq_rawtx}"),
        format!("-zmqpubhashblock=tcp://127.0.0.1:{zmq_block}"),
    ];
    if knots {
        // Let the test transactions into a Knots mempool, and turn off the
        // coin-age priority area, as the enforce documentation asks. With it
        // on, Knots lets one deprioritised transaction through per template
        // whatever the deltas say; the next test covers that case.
        node_args.extend(knots_permissive_args());
        node_args.push("-blockprioritysize=0".into());
    }
    let Harness {
        tmp,
        node,
        stratum_port,
        cfg_path,
        ..
    } = harness_with("enforce", "", &node_args);
    set_policy_config(&cfg_path, "enforce", zmq_block, Some(zmq_rawtx), "");

    let addr = node.cli(&["getnewaddress"]).unwrap();
    node.cli(&["generatetoaddress", "120", &addr]).unwrap();

    // ── Mempool before the pool starts: the sweep must find these ────────────
    let data200 = "ab".repeat(200);
    let (big, big_change) = send_outputs(&node, &format!(r#"[{{"data":"{data200}"}}]"#), 0);
    // OP_RETURN OP_13 <4 bytes>: a Runes runestone.
    let runes = send_script_output(&node, "6a5d04deadbeef");
    let (cat21, _) = send_outputs(&node, &format!(r#"[{{"{addr}":0.001}}]"#), 21);
    let child = {
        let change = big_change.expect("the OP_RETURN transaction has change");
        let tx = cli_json(&node, &["getrawtransaction", &big, "true"]);
        let value = tx["vout"][change as usize]["value"].as_f64().unwrap();
        let raw = node
            .cli(&[
                "createrawtransaction",
                &format!(r#"[{{"txid":"{big}","vout":{change}}}]"#),
                &format!(r#"[{{"{addr}":{:.8}}}]"#, value - 0.001),
            ])
            .unwrap();
        let signed = cli_json(&node, &["signrawtransactionwithwallet", &raw]);
        node.cli(&["sendrawtransaction", signed["hex"].as_str().unwrap()])
            .unwrap()
    };
    let ordinary: Vec<String> = (0..5)
        .map(|_| send_outputs(&node, &format!(r#"[{{"{addr}":0.01}}]"#), 0).0)
        .collect();
    let declined = [big.clone(), runes.clone(), cat21.clone(), child.clone()];

    let before = template_txids(&node);
    for t in declined.iter().chain(&ordinary) {
        assert!(
            before.contains(t),
            "node template lacks {t} before the pool starts"
        );
    }

    // ── Enforce mode on ───────────────────────────────────────────────────────
    let mut pool = Pool::start(&cfg_path, stratum_port);
    let roots = [&big, &runes, &cat21];
    assert!(
        wait_for(Duration::from_secs(30), || {
            let d = pool_deltas(&node);
            roots.iter().all(|t| d.contains(t))
        }),
        "the pool did not deprioritise the declined transactions; log:\n{}",
        pool_log(&cfg_path)
    );
    let deltas = pool_deltas(&node);
    assert!(!deltas.contains(&child), "a descendant needs no delta");
    for t in &ordinary {
        assert!(
            !deltas.contains(t),
            "ordinary transaction {t} was deprioritised"
        );
    }
    // GBT may serve its cached template for 5 s after the deltas land.
    let names = ["big OP_RETURN", "runes", "cat21", "child"];
    let mut after = vec![];
    let clean = wait_for(Duration::from_secs(12), || {
        after = template_txids(&node);
        declined.iter().all(|t| !after.contains(t))
    });
    if !clean {
        let held: Vec<_> = declined
            .iter()
            .zip(names)
            .filter(|(t, _)| after.contains(t))
            .map(|(t, n)| format!("{n} {t}"))
            .collect();
        panic!(
            "node template still holds {held:?}; deltas {:?}",
            cli_json(&node, &["getprioritisedtransactions"])
        );
    }
    for t in &ordinary {
        assert!(
            after.contains(t),
            "node template lost ordinary transaction {t}"
        );
    }
    eprintln!(
        "✅ sweep: declined transactions deprioritised, node template clean (knots: {knots})"
    );

    // ── rawtx: a declined transaction arriving after start ───────────────────
    let data300 = "cd".repeat(300);
    let (late, _) = send_outputs(&node, &format!(r#"[{{"data":"{data300}"}}]"#), 0);
    assert!(
        wait_for(Duration::from_secs(10), || pool_deltas(&node)
            .contains(&late)),
        "rawtx: the late transaction was not deprioritised"
    );
    eprintln!("✅ rawtx: a new declined transaction was deprioritised");

    // ── A block mined through the pool ────────────────────────────────────────
    let height = node.cli(&["getblockcount"]).unwrap();
    let mut miner = Sv1Miner::connect(stratum_port);
    // At boot the first template may still have held the declined
    // transactions (mined as it was, since there was no job yet): take the
    // freshest job, built after the deltas.
    let job = miner.next_job(|j, _| !j.merkle_branch.is_empty());
    std::thread::sleep(REFETCH_WAIT);
    let job = refresh_job(&mut miner.reader, job);
    assert!(
        !job.merkle_branch.is_empty(),
        "the freshest job has no transactions"
    );
    assert!(miner.mine(&job), "pool did not accept the block");
    assert!(
        wait_for(Duration::from_secs(10), || node
            .cli(&["getblockcount"])
            .unwrap()
            != height),
        "node did not accept the pool's block"
    );
    let hash = node.cli(&["getbestblockhash"]).unwrap();
    let block = cli_json(&node, &["getblock", &hash, "1"]);
    let mined: Vec<String> = block["tx"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t.as_str().unwrap().to_string())
        .collect();
    for t in declined.iter().chain(std::iter::once(&late)) {
        assert!(!mined.contains(t), "the pool's block holds declined {t}");
    }
    for t in &ordinary {
        assert!(mined.contains(t), "the pool's block lacks ordinary {t}");
    }
    eprintln!("✅ the pool's block: {} txs, none declined", mined.len());
    drop(miner);

    // ── A new tip whose template is dirty: mined as it is ────────────────────
    // Without rawtx a declined transaction is first seen in a template. Send
    // one and at once move the tip with an empty block from the node, so the
    // new tip's template holds it before any sweep can deprioritise it. The
    // pool must not leave miners without work or strip the payments: it
    // mines the template as it is, declined transaction included.
    pool.stop_gracefully(Duration::from_secs(10));
    set_policy_config(&cfg_path, "enforce", zmq_block, None, "");
    let mut pool = Pool::start(&cfg_path, stratum_port);
    assert!(
        wait_for(Duration::from_secs(30), || pool_log(&cfg_path)
            .contains("Template policy (enforce): active")),
        "enforce mode did not become active"
    );
    let mut miner = Sv1Miner::connect(stratum_port);
    let dirty_logged = || {
        pool_log(&cfg_path)
            .matches("new tip's template still holds declined transactions")
            .count()
    };
    let mut leaked = None;
    for attempt in 1..=3 {
        let logged_before = dirty_logged();
        let data = format!("{attempt:02x}").repeat(250);
        let (dirty, _) = send_outputs(&node, &format!(r#"[{{"data":"{data}"}}]"#), 0);
        let payment = send_outputs(&node, &format!(r#"[{{"{addr}":0.01}}]"#), 0).0;
        node.cli(&["generateblock", &addr, "[]"]).unwrap();
        let new_tip = node.cli(&["getbestblockhash"]).unwrap();
        let mut new_internal = hex::decode(&new_tip).unwrap();
        new_internal.reverse();
        let job = miner.next_job(|j, clean| clean && j.prev_internal[..] == new_internal[..]);
        if dirty_logged() == logged_before {
            eprintln!("attempt {attempt}: the new tip's template was already clean; retrying");
            continue;
        }
        assert!(
            !job.merkle_branch.is_empty(),
            "the dirty new tip's job has no transactions"
        );
        let height = node.cli(&["getblockcount"]).unwrap();
        assert!(miner.mine(&job), "pool did not accept the block");
        assert!(
            wait_for(Duration::from_secs(10), || node
                .cli(&["getblockcount"])
                .unwrap()
                != height),
            "node did not accept the block mined from a dirty template"
        );
        let hash = node.cli(&["getbestblockhash"]).unwrap();
        let block = cli_json(&node, &["getblock", &hash, "1"]);
        let mined: Vec<&str> = block["tx"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t.as_str().unwrap())
            .collect();
        assert!(
            mined.contains(&payment.as_str()),
            "the payment is missing: {block}"
        );
        leaked = Some(mined.contains(&dirty.as_str()));
        break;
    }
    let Some(leaked) = leaked else {
        panic!(
            "never saw a dirty template at a new tip; log:\n{}",
            pool_log(&cfg_path)
        );
    };
    eprintln!(
        "✅ dirty new tip: mined as it is with its payments, block accepted \
         (declined transaction included: {leaked})"
    );
    drop(miner);

    // ── Rules loosened: deltas on transactions they now accept are released ──
    // The 300-byte OP_RETURN from the rawtx step still sits in the mempool
    // with its delta; the Runes transaction too. With a 1,000-byte cap the
    // first passes and must lose its delta at start; Runes stays declined.
    assert!(
        pool_deltas(&node).contains(&late),
        "late lost its delta early"
    );
    pool.stop_gracefully(Duration::from_secs(10));
    set_policy_config(
        &cfg_path,
        "enforce",
        zmq_block,
        None,
        "datacarrier_size = 1000\n",
    );
    let mut pool = Pool::start(&cfg_path, stratum_port);
    assert!(
        wait_for(Duration::from_secs(30), || !pool_deltas(&node)
            .contains(&late)),
        "the delta on a transaction the loosened rules accept was kept; log:\n{}",
        pool_log(&cfg_path)
    );
    assert!(
        pool_deltas(&node).contains(&runes),
        "the Runes transaction lost its delta"
    );
    eprintln!("✅ rules loosened: deltas on now-accepted transactions released");

    // ── Policy off: the deltas are cancelled at start ─────────────────────────
    pool.stop_gracefully(Duration::from_secs(10));
    set_policy_config(&cfg_path, "off", zmq_block, None, "");
    let pool = Pool::start(&cfg_path, stratum_port);
    assert!(
        wait_for(Duration::from_secs(20), || pool_deltas(&node).is_empty()),
        "deltas left on the node after turning enforce off: {:?}",
        pool_deltas(&node)
    );
    eprintln!("✅ policy off: every pool delta cancelled");

    drop(pool);
    drop(node);
    let _ = std::fs::remove_dir_all(&tmp);
}

/// A node that ignores the deltas: Knots with its coin-age priority area on
/// (the default, `blockprioritysize` 100,000). That area adds a transaction
/// before checking its priority, so the highest-priority deprioritised
/// transaction reaches every template whatever the deltas say. The pool must
/// notice, stop enforcing rather than mine coinbase-only for good, and
/// cancel its deltas.
#[test]
#[ignore = "needs bitcoind/bitcoin-cli; run with: cargo test --release --test block_acceptance -- --ignored --nocapture"]
fn enforce_mode_stops_on_a_node_that_ignores_the_deltas() {
    if !have_binaries() {
        eprintln!("SKIP: bitcoind/bitcoin-cli not found (set $BITCOIND / $BITCOIN_CLI)");
        return;
    }
    if !node_is_knots() {
        // Core and Roots without a priority area honour the deltas; there is
        // no stock Core node that ignores them to test against.
        eprintln!("not applicable: this node has no coin-age priority area");
        return;
    }
    let zmq_rawtx = free_port();
    let zmq_block = free_port();
    let mut node_args = vec![
        format!("-zmqpubrawtx=tcp://127.0.0.1:{zmq_rawtx}"),
        format!("-zmqpubhashblock=tcp://127.0.0.1:{zmq_block}"),
    ];
    node_args.extend(knots_permissive_args());
    let Harness {
        tmp,
        node,
        stratum_port,
        cfg_path,
        ..
    } = harness_with("enforce-ignored", "", &node_args);
    set_policy_config(&cfg_path, "enforce", zmq_block, Some(zmq_rawtx), "");

    let addr = node.cli(&["getnewaddress"]).unwrap();
    node.cli(&["generatetoaddress", "120", &addr]).unwrap();
    for i in 0..3u8 {
        let data = format!("{i:02x}").repeat(150);
        send_outputs(&node, &format!(r#"[{{"data":"{data}"}}]"#), 0);
    }
    for _ in 0..3 {
        send_outputs(&node, &format!(r#"[{{"{addr}":0.01}}]"#), 0);
    }

    let pool = Pool::start(&cfg_path, stratum_port);
    assert!(
        wait_for(Duration::from_secs(90), || pool_log(&cfg_path)
            .contains("stopping enforce mode")),
        "the pool did not stop enforcing on a node that ignores the deltas; log:\n{}",
        pool_log(&cfg_path)
    );
    assert!(
        pool_log(&cfg_path).contains("blockprioritysize=0"),
        "the stop message must say how to fix the node"
    );
    assert!(
        wait_for(Duration::from_secs(20), || pool_deltas(&node).is_empty()),
        "deltas left on the node after enforce mode stopped: {:?}",
        pool_deltas(&node)
    );
    eprintln!("✅ ignored deltas detected; enforce mode stopped and its deltas cancelled");

    drop(pool);
    drop(node);
    let _ = std::fs::remove_dir_all(&tmp);
}

// ─────────────────────────────────────────────────────────────────────────────
// Stratum V2 miner over Noise
// ─────────────────────────────────────────────────────────────────────────────

use binary_sv2::{B032Owned, Str0255Owned, U256Owned};
use codec_sv2::{
    Decrypted, Handshake, NoiseDecoder, NoiseEncoder, TransportDecryptState, TransportEncryptState,
};
use common_messages_sv2::{Protocol, SetupConnectionOwned};
use framing_sv2::framing::SerializedFrame;
use key_utils::{Secp256k1PublicKey, Secp256k1SecretKey};
use mining_sv2::{
    NewExtendedMiningJob, OpenExtendedMiningChannelOwned, OpenExtendedMiningChannelSuccess,
    SetNewPrevHash, SubmitSharesExtendedOwned,
};
use noise_sv2::{Initiator, INITIATOR_EXPECTED_HANDSHAKE_MESSAGE_SIZE};
use std::collections::HashMap;
use std::io::Read;

/// A blocking SV2 client: Noise initiator that pins the pool's authority key,
/// as a NerdQAxe++ configured with the key does.
struct Sv2Client {
    stream: TcpStream,
    encoder: NoiseEncoder,
    encrypt: TransportEncryptState,
    decoder: NoiseDecoder,
    decrypt: Option<TransportDecryptState>,
}

impl Sv2Client {
    fn connect(port: u16, authority_pubkey: [u8; 32]) -> Self {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream.set_nodelay(true).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let initiator = Initiator::from_raw_k(authority_pubkey).expect("initiator");
        let (first, sent) = Handshake::initiator(initiator).step_0().expect("step_0");
        stream.write_all(first.payload()).unwrap();
        let mut reply = [0u8; INITIATOR_EXPECTED_HANDSHAKE_MESSAGE_SIZE];
        stream.read_exact(&mut reply).expect("handshake reply");
        let (encrypt, decrypt) = sent
            .step_2(reply)
            .expect("pool certificate must verify against the pinned authority key")
            .split();
        Sv2Client {
            stream,
            encoder: NoiseEncoder::new(),
            encrypt,
            decoder: NoiseDecoder::new(),
            decrypt: Some(decrypt),
        }
    }

    fn send(&mut self, msg_type: u8, channel_msg: bool, payload: &[u8]) {
        let ext: u16 = if channel_msg { 0x8000 } else { 0 };
        let mut frame = Vec::with_capacity(6 + payload.len());
        frame.extend_from_slice(&ext.to_le_bytes());
        frame.push(msg_type);
        frame.extend_from_slice(&(payload.len() as u32).to_le_bytes()[..3]);
        frame.extend_from_slice(payload);
        let frame = SerializedFrame::from_bytes(frame).expect("frame");
        let bytes = self
            .encoder
            .encode_transport(frame, &mut self.encrypt)
            .expect("encrypt");
        self.stream.write_all(bytes.as_ref()).unwrap();
    }

    fn recv(&mut self) -> (u8, Vec<u8>) {
        loop {
            let state = self.decrypt.take().expect("transport state");
            match self.decoder.next_transport_frame(state) {
                Ok(Decrypted::Frame(mut f, state)) => {
                    self.decrypt = Some(state);
                    return (f.header().msg_type(), f.payload().to_vec());
                }
                Ok(Decrypted::Incomplete(state)) => {
                    self.decrypt = Some(state);
                    let n = self.decoder.read_len();
                    self.stream
                        .read_exact(self.decoder.read_buf())
                        .expect("read from pool");
                    self.decoder
                        .advance(n)
                        .expect("advance within the read window");
                }
                Err(e) => panic!("noise decode: {e:?}"),
            }
        }
    }
}

struct Sv2Job {
    version: u32,
    merkle_path: Vec<[u8; 32]>,
    coinbase_prefix: Vec<u8>,
    coinbase_suffix: Vec<u8>,
}

struct Sv2PrevHash {
    prev: [u8; 32],
    min_ntime: u32,
    nbits: u32,
}

/// What the miner has been told so far. SV2 splits the SV1 notify in two: a
/// job announced without `min_ntime` is a future job, activated by the
/// `SetNewPrevHash` naming it; one with `min_ntime` is active at once on the
/// current prev-hash.
#[derive(Default)]
struct Sv2Work {
    jobs: HashMap<u32, Sv2Job>,
    prev_hash: Option<Sv2PrevHash>,
    active: Option<u32>,
}

impl Sv2Work {
    /// Apply a job or prev-hash message; ignore anything else.
    fn apply(&mut self, msg_type: u8, payload: &mut [u8]) {
        match msg_type {
            0x1f => {
                let j: NewExtendedMiningJob = binary_sv2::from_bytes(payload).unwrap();
                let future = j.ntime_start.clone().into_inner().is_none();
                let job_id = j.job_id;
                let merkle_path = j
                    .merkle_path
                    .into_inner()
                    .iter()
                    .map(|h| h.as_ref().try_into().unwrap())
                    .collect();
                self.jobs.insert(
                    job_id,
                    Sv2Job {
                        version: j.version,
                        merkle_path,
                        coinbase_prefix: j.coinbase_tx_prefix.as_ref().to_vec(),
                        coinbase_suffix: j.coinbase_tx_suffix.as_ref().to_vec(),
                    },
                );
                if !future {
                    self.active = Some(job_id);
                }
            }
            0x20 => {
                let p: SetNewPrevHash = binary_sv2::from_bytes(payload).unwrap();
                self.prev_hash = Some(Sv2PrevHash {
                    prev: p.prev_hash.as_ref().try_into().unwrap(),
                    min_ntime: p.ntime_start,
                    nbits: p.nbits,
                });
                self.active = Some(p.job_id);
            }
            _ => {}
        }
    }

    fn ready(&self) -> Option<(u32, &Sv2Job, &Sv2PrevHash)> {
        let id = self.active?;
        Some((id, self.jobs.get(&id)?, self.prev_hash.as_ref()?))
    }
}

/// The 76-byte header prefix for an SV2 extended job: the coinbase is the
/// job's prefix, the pool's extranonce prefix, the miner's extranonce and the
/// job's suffix, and the prev-hash is already in header byte order.
fn sv2_header_prefix(
    job: &Sv2Job,
    prev: &Sv2PrevHash,
    extranonce_prefix: &[u8],
    extranonce: &[u8],
) -> [u8; 76] {
    let mut coinbase = job.coinbase_prefix.clone();
    coinbase.extend_from_slice(extranonce_prefix);
    coinbase.extend_from_slice(extranonce);
    coinbase.extend_from_slice(&job.coinbase_suffix);
    let mut root = sha256d(&coinbase);
    for branch in &job.merkle_path {
        let mut buf = [0u8; 64];
        buf[..32].copy_from_slice(&root);
        buf[32..].copy_from_slice(branch);
        root = sha256d(&buf);
    }
    let mut hdr = [0u8; 76];
    hdr[0..4].copy_from_slice(&job.version.to_le_bytes());
    hdr[4..36].copy_from_slice(&prev.prev);
    hdr[36..68].copy_from_slice(&root);
    hdr[68..72].copy_from_slice(&prev.min_ntime.to_le_bytes());
    hdr[72..76].copy_from_slice(&prev.nbits.to_le_bytes());
    hdr
}

/// The SV1 test's counterpart over Stratum V2 with Noise: pin the authority
/// key the pool generated, open an extended channel, build the header from
/// `NewExtendedMiningJob` + `SetNewPrevHash`, and submit a network-target
/// share with `SubmitSharesExtended`. The node must accept block 1. This is
/// the only test that drives the SV2 job and submit path against a real
/// node, so it guards the SV2 byte orders (prev-hash, targets, extranonce
/// split) that the SV1 test never touches.
#[test]
#[ignore = "needs bitcoind/bitcoin-cli; run with: cargo test --release --test block_acceptance -- --ignored --nocapture"]
fn pool_block_over_sv2_noise_is_accepted_by_node() {
    if !have_binaries() {
        eprintln!("SKIP: bitcoind/bitcoin-cli not found (set $BITCOIND / $BITCOIN_CLI)");
        return;
    }

    let key_path =
        std::env::temp_dir().join(format!("solo-pool-e2e-sv2-{}.key", std::process::id()));
    let _ = std::fs::remove_file(&key_path);
    let Harness {
        tmp,
        node,
        payout,
        stratum_port,
        cfg_path,
    } = harness(
        "sv2",
        &format!(
            r#"
[sv2]
enabled = true
persist_authority_key = true
authority_key_file = "{}"
cert_validity_secs = 3600
"#,
            key_path.display()
        ),
    );
    let pool = Pool::start(&cfg_path, stratum_port);

    // Pin the key the pool generated on first boot, as a configured miner does.
    let secret: Secp256k1SecretKey = std::fs::read_to_string(&key_path)
        .expect("pool writes its authority key on boot")
        .trim()
        .parse()
        .expect("authority key file");
    let pubkey = Secp256k1PublicKey::from(secret).into_bytes();
    let mut client = Sv2Client::connect(stratum_port, pubkey);

    // ── SetupConnection → OpenExtendedMiningChannel ──────────────────────────
    let setup = SetupConnectionOwned {
        protocol: Protocol::MiningProtocol,
        min_version: 2,
        max_version: 2,
        flags: 0,
        endpoint_host: Str0255Owned::try_from("127.0.0.1").unwrap(),
        endpoint_port: stratum_port,
        vendor: Str0255Owned::try_from("e2e").unwrap(),
        hardware_version: Str0255Owned::try_from("").unwrap(),
        firmware: Str0255Owned::try_from("").unwrap(),
        device_id: Str0255Owned::try_from("").unwrap(),
    };
    client.send(0x00, false, &binary_sv2::to_bytes(setup).unwrap());
    let (msg_type, _) = client.recv();
    assert_eq!(msg_type, 0x01, "expected SetupConnection.Success");

    let open = OpenExtendedMiningChannelOwned {
        request_id: 1,
        user_identity: Str0255Owned::try_from("e2e.sv2").unwrap(),
        nominal_hash_rate: 1.0e12,
        max_target: U256Owned::from([0xffu8; 32]),
        min_extranonce_size: 4,
    };
    client.send(0x13, false, &binary_sv2::to_bytes(open).unwrap());

    let mut work = Sv2Work::default();
    let (channel_id, extranonce_prefix, extranonce_size) = loop {
        let (msg_type, mut payload) = client.recv();
        if msg_type == 0x14 {
            let s: OpenExtendedMiningChannelSuccess = binary_sv2::from_bytes(&mut payload).unwrap();
            break (
                s.channel_id,
                s.extranonce_prefix.as_ref().to_vec(),
                s.extranonce_size as usize,
            );
        }
        assert_ne!(msg_type, 0x12, "pool refused the channel");
        work.apply(msg_type, &mut payload);
    };
    assert_eq!(extranonce_size, 4, "pool must grant the requested size");

    // ── Grind + submit until the pool accepts ────────────────────────────────
    let t0 = Instant::now();
    let mut extranonce_counter: u32 = 0;
    let mut sequence: u32 = 0;
    let mut accepted = false;
    while t0.elapsed() < Duration::from_secs(900) {
        let Some((job_id, job, prev)) = work.ready() else {
            let (msg_type, mut payload) = client.recv();
            work.apply(msg_type, &mut payload);
            continue;
        };
        extranonce_counter += 1;
        let extranonce = extranonce_counter.to_be_bytes().to_vec();
        let prefix = sv2_header_prefix(job, prev, &extranonce_prefix, &extranonce);
        let target = compact_to_target_be(prev.nbits);
        let Some(nonce) = grind_to_target(&prefix, &target, Instant::now() + GRIND_CHUNK) else {
            continue;
        };
        eprintln!(
            "SV2: found network-target nonce {nonce} in {:.1}s (job {job_id}, nbits {:08x})",
            t0.elapsed().as_secs_f64(),
            prev.nbits
        );
        sequence += 1;
        let submit = SubmitSharesExtendedOwned {
            channel_id,
            sequence_number: sequence,
            job_id,
            nonce,
            ntime: prev.min_ntime,
            version: job.version,
            extranonce: B032Owned::try_from(extranonce).unwrap(),
        };
        client.send(0x1b, true, &binary_sv2::to_bytes(submit).unwrap());

        // Jobs and targets may arrive before the verdict; keep them.
        loop {
            let (msg_type, mut payload) = client.recv();
            match msg_type {
                0x1c => {
                    accepted = true;
                    break;
                }
                0x1d => {
                    eprintln!("SV2 submit rejected; retrying on the latest job");
                    break;
                }
                _ => work.apply(msg_type, &mut payload),
            }
        }
        if accepted {
            break;
        }
    }
    assert!(accepted, "pool never accepted an SV2 block within 15 min");

    assert_block_one_pays(&node, &payout);
    eprintln!("✅ SV2 block 1 accepted by node; coinbase pays {payout}");

    drop(client);
    drop(pool);
    drop(node);
    let _ = std::fs::remove_dir_all(&tmp);
    let _ = std::fs::remove_file(&key_path);
}

// ─────────────────────────────────────────────────────────────────────────────
// Fast correctness checks (no bitcoind) — these run in normal `cargo test` and
// guard the miner's midstate hashing so the heavy grind can be trusted.
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn header_hash_matches_full_sha256d() {
    let mut hdr = [0u8; 80];
    for (i, b) in hdr.iter_mut().enumerate() {
        *b = (i as u8).wrapping_mul(31).wrapping_add(7);
    }
    let nonce = u32::from_le_bytes([hdr[76], hdr[77], hdr[78], hdr[79]]);
    let mut prefix = [0u8; 76];
    prefix.copy_from_slice(&hdr[..76]);
    // The midstate path must equal a plain double-SHA-256 of the 80-byte header.
    assert_eq!(header_hash(&prefix, nonce), sha256d(&hdr));
}

#[test]
fn compact_targets_expand_like_the_node() {
    // Mainnet genesis nbits: 0x00000000ffff0000…
    let diff1 = compact_to_target_be(0x1d00_ffff);
    assert_eq!(&diff1[..8], &[0, 0, 0, 0, 0xff, 0xff, 0, 0]);
    assert!(diff1[8..].iter().all(|&b| b == 0));
    // Regtest powLimit: 0x7fffff0000…
    let regtest = compact_to_target_be(0x207f_ffff);
    assert_eq!(&regtest[..4], &[0x7f, 0xff, 0xff, 0]);
    assert!(regtest[4..].iter().all(|&b| b == 0));
    // Small exponent path.
    assert_eq!(
        compact_to_target_be(0x0301_2345)[29..32],
        [0x01, 0x23, 0x45]
    );
}

#[test]
fn meets_target_extremes() {
    let diff1 = compact_to_target_be(0x1d00_ffff);
    assert!(
        meets_target(&[0x00; 32], &diff1),
        "zero hash is below any target"
    );
    assert!(
        !meets_target(&[0xff; 32], &diff1),
        "max hash exceeds diff-1"
    );
    // Equality is a hit (target is inclusive), one above is not.
    let mut at = [0u8; 32];
    for i in 0..32 {
        at[31 - i] = diff1[i];
    }
    assert!(meets_target(&at, &diff1));
    at[0] += 1;
    assert!(!meets_target(&at, &diff1));
    // Regtest: a hash whose top byte is 0x80 fails, 0x7f passes.
    let regtest = compact_to_target_be(0x207f_ffff);
    let mut h = [0u8; 32];
    h[31] = 0x80;
    assert!(!meets_target(&h, &regtest));
    h[31] = 0x7f;
    assert!(meets_target(&h, &regtest));
}
