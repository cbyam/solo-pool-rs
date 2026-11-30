/// bitcoin/template.rs
///
/// Converts a raw GBT result into a Stratum job, including:
///  - Coinbase transaction construction (BIP34 height, extranonce, tag, reward output)
///  - SegWit witness commitment output
///  - Merkle branch computation for mining.notify
///  - prev_hash byte-reversal (Core → Stratum format)
///  - Job ID management
use super::rpc::GbtResult;
use crate::error::PoolError;
use bitcoin::{
    blockdata::transaction::{OutPoint, Transaction, TxIn, TxOut},
    consensus::encode::serialize,
    Amount, ScriptBuf, Sequence, Witness,
};
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

// ─────────────────────────────────────────────────────────────────────────────
// Job ID counter
// ─────────────────────────────────────────────────────────────────────────────

/// Per-job sequence number — the low 32 bits of every job id.
static JOB_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Per-process epoch occupying the high 32 bits of every job id.
///
/// The sequence counter restarts at 1 on each process start, so without this a
/// redeploy re-mints the same ids the previous process used. In-flight shares
/// from before the restart would then resolve against a *different* job that
/// happens to share the id and get booked as `stale`. Seeding the high bits from
/// the wall clock makes post-restart ids disjoint from the previous process's,
/// so such stragglers honestly surface as `job_not_found` instead.
fn job_epoch() -> u64 {
    static EPOCH: OnceLock<u64> = OnceLock::new();
    *EPOCH.get_or_init(|| {
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        // Low 32 bits of the unix-millis clock, parked in the high half of the id.
        // Distinct per millisecond — two restarts can't collide in practice.
        (millis & 0xFFFF_FFFF) << 32
    })
}

pub fn next_job_id() -> String {
    let seq = JOB_COUNTER.fetch_add(1, Ordering::Relaxed) & 0xFFFF_FFFF;
    format!("{:016x}", job_epoch() | seq)
}

// ─────────────────────────────────────────────────────────────────────────────
// StratumJob — everything a miner session needs
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct StratumJob {
    /// Unique job identifier (hex string, sent in mining.notify)
    pub job_id: String,

    /// Previous block hash in Stratum byte order (8 groups of 4 bytes, each reversed)
    pub prev_hash: String,

    /// Serialized coinbase part 1: everything before the extranonce placeholder
    pub coinbase1: Vec<u8>,

    /// Serialized coinbase part 2: everything after the extranonce placeholder
    pub coinbase2: Vec<u8>,

    /// Merkle branch hashes (hex) for mining.notify
    pub merkle_branch: Vec<String>,

    /// Merkle branch hashes as raw bytes for fast merkle root computation
    pub merkle_branch_raw: Vec<[u8; 32]>,

    /// Block version (may include version-rolling mask bits)
    pub version: u32,

    /// Compact target from GBT (nbits)
    pub bits: String,

    /// Template time advertised to miners in mining.notify
    pub cur_time: u32,

    /// Earliest ntime consensus accepts for this template (GBT `mintime`,
    /// median-time-past + 1). The share-validation floor.
    pub min_time: u32,

    /// Block height (for BIP34 and logging)
    pub height: u64,

    /// Network target as 32 bytes (derived from bits)
    pub network_target: [u8; 32],

    /// Full serialized coinbase (for block assembly after share submit)
    /// extranonce1 + extranonce2 slots are zero until filled by `assemble_coinbase`
    pub coinbase_template: Vec<u8>,

    /// Byte offsets of the extranonce field inside `coinbase_template`
    pub extranonce_offset: usize,
    pub extranonce1_len: usize,
    pub extranonce2_len: usize,

    /// All transaction data (for block assembly)
    pub transactions: Vec<Vec<u8>>,

    /// Total block reward in satoshis (subsidy + fees), from GBT coinbasevalue
    pub coinbase_value: u64,
}

impl StratumJob {
    /// Assemble the full coinbase by splicing the pool prefix + miner extranonce
    /// into the reserved region.
    ///
    /// The two parts are placed back-to-back and must exactly fill the reserved
    /// extranonce region (`extranonce1_len + extranonce2_len`). The split between
    /// them is chosen per session, not fixed: SV1 uses `extranonce1_len` /
    /// `extranonce2_len`, while an SV2 extended channel may use a different
    /// prefix length (`total - granted`) as long as the two still sum to the
    /// reserved width. A mismatched total leaves the region zeroed so the share
    /// simply fails validation instead of panicking.
    pub fn assemble_coinbase(&self, extranonce1: &[u8], extranonce2: &[u8]) -> Vec<u8> {
        let mut cb = self.coinbase_template.clone();
        let off = self.extranonce_offset;
        let total = self.extranonce1_len + self.extranonce2_len;
        let (p, m) = (extranonce1.len(), extranonce2.len());
        if p + m != total {
            return cb;
        }
        cb[off..off + p].copy_from_slice(extranonce1);
        cb[off + p..off + p + m].copy_from_slice(extranonce2);
        cb
    }

    /// Compute the merkle root given a fully assembled coinbase.
    pub fn merkle_root(&self, coinbase: &[u8]) -> [u8; 32] {
        let cb_hash = double_sha256(coinbase);
        let mut hash = cb_hash;
        for branch in &self.merkle_branch_raw {
            let mut combined = [0u8; 64];
            combined[..32].copy_from_slice(&hash);
            combined[32..].copy_from_slice(branch);
            hash = double_sha256(&combined);
        }
        hash
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Job builder
// ─────────────────────────────────────────────────────────────────────────────

/// Build a `StratumJob` from a GBT result.
///
/// `coinbase_address`   — P2WPKH/P2PKH address receiving the block reward
/// `coinbase_tag`       — arbitrary UTF-8 tag embedded in the coinbase scriptSig
/// `extranonce1_len`    — bytes reserved for pool-assigned extranonce1
/// `extranonce2_len`    — bytes reserved for miner-chosen extranonce2
pub fn build_job(
    gbt: &GbtResult,
    coinbase_address: &str,
    coinbase_tag: &str,
    extranonce1_len: usize,
    extranonce2_len: usize,
) -> Result<StratumJob, PoolError> {
    let job_id = next_job_id();

    // ── 1. Build coinbase transaction ─────────────────────────────────────────
    let (coinbase_bytes, extranonce_offset) = build_coinbase(
        gbt.height,
        gbt.coinbase_value,
        coinbase_address,
        coinbase_tag,
        extranonce1_len,
        extranonce2_len,
        gbt.default_witness_commitment.as_deref(),
    )?;

    // ── 2. Split coinbase around extranonce placeholder ───────────────────────
    let coinbase1 = coinbase_bytes[..extranonce_offset].to_vec();
    let en_total = extranonce1_len + extranonce2_len;
    let coinbase2 = coinbase_bytes[extranonce_offset + en_total..].to_vec();

    // ── 3. Merkle branch (from tx hashes, excluding coinbase) ─────────────────
    // A txid that is not exactly 32 bytes is a fatal template error, not something
    // to paper over: `unwrap_or_default` + a truncating copy would either panic
    // (killing the engine task for the process lifetime) or silently build a
    // wrong merkle branch. Returning `Err` lets `refresh` log and retry.
    let tx_txids: Vec<[u8; 32]> = gbt
        .transactions
        .iter()
        .map(|tx| {
            let mut b = hex::decode(&tx.txid)
                .ok()
                .filter(|b| b.len() == 32)
                .ok_or_else(|| {
                    PoolError::Other(anyhow::anyhow!(
                        "getblocktemplate returned a malformed txid: {}",
                        tx.txid
                    ))
                })?;
            b.reverse(); // txid in internal byte order
            let mut arr = [0u8; 32];
            arr.copy_from_slice(&b);
            Ok(arr)
        })
        .collect::<Result<Vec<_>, PoolError>>()?;

    let merkle_branch_raw = compute_merkle_branch_raw(&tx_txids);
    let merkle_branch = merkle_branch_raw.iter().map(hex::encode).collect();

    // ── 4. Stratum-format prev_hash (byte-swap each 4-byte word) ─────────────
    let prev_hash_stratum = stratum_prev_hash(&gbt.prev_hash)?;

    // ── 5. Network target from bits ───────────────────────────────────────────
    let network_target = bits_to_target(&gbt.bits)?;

    Ok(StratumJob {
        job_id,
        prev_hash: prev_hash_stratum,
        coinbase1,
        coinbase2,
        merkle_branch,
        merkle_branch_raw,
        version: gbt.version,
        bits: gbt.bits.clone(),
        cur_time: gbt.cur_time,
        min_time: gbt.min_time,
        height: gbt.height,
        network_target,
        coinbase_template: coinbase_bytes,
        extranonce_offset,
        extranonce1_len,
        extranonce2_len,
        transactions: gbt.transactions.iter().map(|t| t.data.clone()).collect(),
        coinbase_value: gbt.coinbase_value,
    })
}

/// The template with every transaction taken out: the block reward only.
///
/// The template policy in enforce mode mines this at a new tip whose template
/// still holds a declined transaction, so miners leave the old tip at once
/// instead of waiting for a clean template (see `mining::enforce`).
///
/// - The coinbase value drops by the fees of the removed transactions, with a
///   checked subtraction: claiming one sat too much gets the block rejected
///   with `bad-cb-amount`. What is left is the subsidy, taken from the node
///   rather than recomputed, so no network's halving schedule is involved.
/// - The witness commitment goes. It commits to the removed transactions, and
///   a block carrying a commitment that does not match is invalid, while a
///   block with no witness data needs none.
pub fn coinbase_only(gbt: &GbtResult) -> Result<GbtResult, PoolError> {
    let fees = gbt
        .transactions
        .iter()
        .try_fold(0u64, |sum, t| sum.checked_add(t.fee))
        .ok_or_else(|| PoolError::Other(anyhow::anyhow!("template fees overflow")))?;
    let coinbase_value = gbt.coinbase_value.checked_sub(fees).ok_or_else(|| {
        PoolError::Other(anyhow::anyhow!(
            "template fees ({fees} sats) exceed its coinbase value ({} sats)",
            gbt.coinbase_value
        ))
    })?;
    let mut out = gbt.clone();
    out.transactions.clear();
    out.coinbase_value = coinbase_value;
    out.default_witness_commitment = None;
    Ok(out)
}

// ─────────────────────────────────────────────────────────────────────────────
// Coinbase construction
// ─────────────────────────────────────────────────────────────────────────────

/// Returns `(serialized_coinbase, extranonce_offset)`.
///
/// Coinbase scriptSig layout:
///   [BIP34 height push] [tag bytes] [extranonce1 placeholder] [extranonce2 placeholder]
///
/// The extranonce placeholder region is zeroed; callers fill it at submit time.
fn build_coinbase(
    height: u64,
    reward: u64,
    address: &str,
    tag: &str,
    extranonce1_len: usize,
    extranonce2_len: usize,
    witness_commitment: Option<&str>,
) -> Result<(Vec<u8>, usize), PoolError> {
    // ── scriptSig ─────────────────────────────────────────────────────────────
    let height_script = encode_bip34_height(height);
    let tag_bytes = tag.as_bytes();

    // We need to know the offset before building the script, so we compute
    // where the extranonce will land inside the serialized transaction.
    //
    // CoinbaseTx layout (simplified):
    //   4  version
    //   1  marker (segwit) or ...
    //   varint  vin count = 1
    //   36 outpoint (32 hash + 4 index)
    //   varint  scriptSig len
    //   N  scriptSig content   ← extranonce is inside here
    //   4  sequence
    //   ...outputs...
    //
    // We build a "dummy" scriptSig, serialize the tx, then locate the
    // extranonce bytes by searching for a known sentinel.

    const SENTINEL: [u8; 4] = [0xDE, 0xAD, 0xBE, 0xEF];
    let en_total = extranonce1_len + extranonce2_len;

    let mut script_sig_content = Vec::new();
    script_sig_content.extend_from_slice(&height_script);
    script_sig_content.extend_from_slice(tag_bytes);
    // Extranonce placeholder — sentinel + zeros
    script_sig_content.extend_from_slice(&SENTINEL);
    script_sig_content.resize(script_sig_content.len() + en_total.saturating_sub(4), 0x00);

    let script_sig = ScriptBuf::from_bytes(script_sig_content);

    // ── Inputs ────────────────────────────────────────────────────────────────
    let coinbase_input = TxIn {
        previous_output: OutPoint::null(), // all-zeros (coinbase)
        script_sig,
        sequence: Sequence::MAX,
        witness: Witness::default(),
    };

    // ── Outputs ───────────────────────────────────────────────────────────────
    let reward_script = address_to_script(address)?;
    let reward_output = TxOut {
        value: Amount::from_sat(reward),
        script_pubkey: reward_script,
    };

    let mut outputs = vec![reward_output];

    // SegWit witness commitment (OP_RETURN)
    if let Some(wc_hex) = witness_commitment {
        // GBT's default_witness_commitment is already the full scriptPubKey
        // (OP_RETURN OP_36 0xaa21a9ed <32-byte-hash>), so use it as-is.
        let wc_script_bytes = hex::decode(wc_hex)
            .map_err(|e| PoolError::Other(anyhow::anyhow!("witness commitment hex: {e}")))?;
        outputs.push(TxOut {
            value: Amount::ZERO,
            script_pubkey: ScriptBuf::from_bytes(wc_script_bytes),
        });
    }

    // ── Assemble transaction (non-segwit serialisation for coinbase) ──────────
    let tx = Transaction {
        version: bitcoin::transaction::Version(1),
        lock_time: bitcoin::locktime::absolute::LockTime::ZERO,
        input: vec![coinbase_input],
        output: outputs,
    };

    let serialized = serialize(&tx);

    // ── Locate extranonce offset inside the serialized bytes ──────────────────
    let offset = find_bytes(&serialized, &SENTINEL).ok_or_else(|| {
        PoolError::Other(anyhow::anyhow!("Extranonce sentinel not found in coinbase"))
    })?;

    // Replace sentinel with zeros
    let mut final_bytes = serialized;
    for i in offset..offset + en_total.min(final_bytes.len() - offset) {
        final_bytes[i] = 0x00;
    }

    Ok((final_bytes, offset))
}

/// Encode the block height for the BIP34 coinbase scriptSig, matching Bitcoin
/// Core's `CScript() << nHeight` exactly — consensus rejects (`bad-cb-height`)
/// anything else.
///
/// Core's `push_int64` has three cases, and consensus validation does a strict
/// prefix match against them:
/// - height 0 → `OP_0` (single byte 0x00)
/// - height 1..=16 → `OP_1..OP_16` (single byte 0x51..0x60)
/// - height >= 17 → minimal `CScriptNum` data push (a `len` byte then the
///   little-endian bytes, with a 0x00 sign byte appended when the top bit is set)
///
/// Post-BIP34 mainnet heights are all far above 16, so only the data-push case
/// ever runs there — which is why an earlier version that *always* used the
/// data-push form worked on mainnet but produced `bad-cb-height` when mining the
/// first 16 blocks of a fresh regtest / signet chain.
fn encode_bip34_height(height: u64) -> Vec<u8> {
    if height == 0 {
        return vec![0x00]; // OP_0
    }
    if height <= 16 {
        return vec![0x50 + height as u8]; // OP_1 (0x51) ..= OP_16 (0x60)
    }
    let mut n = height;
    let mut bytes = Vec::new();
    while n > 0 {
        bytes.push((n & 0xff) as u8);
        n >>= 8;
    }
    // If high bit set, add 0x00 to avoid sign-bit interpretation
    if bytes.last().is_some_and(|&b| b & 0x80 != 0) {
        bytes.push(0x00);
    }
    let mut result = vec![bytes.len() as u8];
    result.extend_from_slice(&bytes);
    result
}

/// Convert a Bitcoin address string to its scriptPubKey bytes.
fn address_to_script(address: &str) -> Result<ScriptBuf, PoolError> {
    use std::str::FromStr;
    let addr = bitcoin::Address::from_str(address)
        .map_err(|e| PoolError::Other(anyhow::anyhow!("Invalid coinbase address: {e}")))?;
    // require_network can be skipped for solo pool (trusts config)
    Ok(addr.assume_checked().script_pubkey())
}

// ─────────────────────────────────────────────────────────────────────────────
// Merkle branch
// ─────────────────────────────────────────────────────────────────────────────

/// Compute the Stratum merkle branch for the coinbase transaction.
///
/// `txids` must contain every non-coinbase txid in internal byte order.
/// The returned hashes are the coinbase path siblings, from leaf upward.
pub fn compute_merkle_branch_raw(txids: &[[u8; 32]]) -> Vec<[u8; 32]> {
    if txids.is_empty() {
        return vec![];
    }

    let mut branch = Vec::new();
    let mut path_index = 0usize; // coinbase is always leaf 0
    let mut level: Vec<Option<[u8; 32]>> = Vec::with_capacity(txids.len() + 1);
    level.push(None); // placeholder for the unknown coinbase hash
    level.extend(txids.iter().copied().map(Some));

    while level.len() > 1 {
        if !level.len().is_multiple_of(2) {
            let last = *level.last().expect("non-empty merkle level");
            level.push(last);
        }

        let sibling_index = if path_index.is_multiple_of(2) {
            path_index + 1
        } else {
            path_index - 1
        };

        if let Some(sibling) = level[sibling_index] {
            branch.push(sibling);
        }

        let mut next_level = Vec::with_capacity(level.len() / 2);
        for pair in level.chunks(2) {
            match (pair[0], pair[1]) {
                (Some(left), Some(right)) => {
                    let mut buf = [0u8; 64];
                    buf[..32].copy_from_slice(&left);
                    buf[32..].copy_from_slice(&right);
                    next_level.push(Some(double_sha256(&buf)));
                }
                _ => next_level.push(None),
            }
        }

        level = next_level;
        path_index /= 2;
    }

    branch
}

#[allow(dead_code)]
pub fn compute_merkle_branch(txids: &[[u8; 32]]) -> Vec<String> {
    compute_merkle_branch_raw(txids)
        .iter()
        .map(hex::encode)
        .collect()
}

// ─────────────────────────────────────────────────────────────────────────────
// Utilities
// ─────────────────────────────────────────────────────────────────────────────

/// Double SHA-256
pub fn double_sha256(data: &[u8]) -> [u8; 32] {
    let first = Sha256::digest(data);
    let second = Sha256::digest(first);
    second.into()
}

/// Convert compact `bits` (hex string) to a 32-byte big-endian target.
pub fn bits_to_target(bits_hex: &str) -> Result<[u8; 32], PoolError> {
    let bits = u32::from_str_radix(bits_hex, 16)
        .map_err(|_| PoolError::Other(anyhow::anyhow!("Invalid bits: {bits_hex}")))?;
    compact_to_target(bits)
}

/// Convert compact `bits` (hex string) to a network difficulty value.
pub fn bits_to_difficulty(bits_hex: &str) -> Result<f64, PoolError> {
    let bits = u32::from_str_radix(bits_hex, 16)
        .map_err(|_| PoolError::Other(anyhow::anyhow!("Invalid bits: {bits_hex}")))?;
    let exponent = ((bits >> 24) & 0xff) as i32;
    let mantissa = (bits & 0x007f_ffff) as u64;
    if mantissa == 0 {
        return Err(PoolError::Other(anyhow::anyhow!(
            "Invalid bits mantissa = 0"
        )));
    }

    // difficulty = diff1_target / current_target
    // diff1_target = 0x00ffff * 2^208
    // current_target  = mantissa * 2^(8*(exponent-3))
    // => difficulty = (0x00ffff / mantissa) * 2^(232 - 8*exponent)
    let diff1_const = 0x00ffffu64 as f64;
    let exponent_factor = 232.0 - (8.0 * exponent as f64);
    let diff = diff1_const / mantissa as f64 * 2f64.powf(exponent_factor);
    Ok(diff)
}

/// Convert a network difficulty to a 32-byte share target using exact integer division.
///
/// difficulty_1_target = 0x00000000FFFF0000000000000000000000000000000000000000000000000000
pub fn difficulty_to_target(difficulty: u64) -> [u8; 32] {
    const DIFF1_TARGET: [u8; 32] = [
        0x00, 0x00, 0x00, 0x00, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x00,
    ];

    if difficulty <= 1 {
        return DIFF1_TARGET;
    }

    div_be_u256_by_u64(&DIFF1_TARGET, difficulty)
}

/// Compute the difficulty of a share from its hash (little-endian SHA256d output).
///
/// difficulty = DIFF1_TARGET / hash, where DIFF1_TARGET is Bitcoin's difficulty-1 target:
/// `0x00000000FFFF0000000000000000000000000000000000000000000000000000`
pub fn hash_to_difficulty(hash_le: &[u8; 32]) -> u64 {
    // Convert LE hash to big-endian for magnitude comparison.
    let mut hash_be = *hash_le;
    hash_be.reverse();

    // Find the first non-zero byte (position of the most significant byte).
    let nz = hash_be.iter().position(|&b| b != 0).unwrap_or(31);

    // Extract up to 8 significant bytes of the hash, left-aligned into a u64.
    let take = 8usize.min(32 - nz);
    let mut hash_sig: u64 = 0;
    for j in 0..take {
        hash_sig = (hash_sig << 8) | (hash_be[nz + j] as u64);
    }
    hash_sig <<= (8 - take) * 8; // left-align to fill the full 8-byte slot

    if hash_sig == 0 {
        return u64::MAX;
    }

    // DIFF1_TARGET (BE): [00 00 00 00 FF FF 00 00 ... 00]
    //   first non-zero byte at index 4; 8 bytes from there = 0xFFFF000000000000
    const DIFF1_NZ: i32 = 4;
    const DIFF1_SIG: u64 = 0xFFFF_0000_0000_0000;

    let ratio = DIFF1_SIG / hash_sig;
    let exp = (nz as i32 - DIFF1_NZ) * 8; // positive → hash has more leading zeros

    if exp >= 64 {
        u64::MAX
    } else if exp >= 0 {
        let exp = exp as u32;
        if ratio > u64::MAX >> exp {
            u64::MAX
        } else {
            ratio << exp
        }
    } else if -exp >= 64 {
        0
    } else {
        ratio >> (-exp) as u32
    }
}

fn compact_to_target(bits: u32) -> Result<[u8; 32], PoolError> {
    let exponent = ((bits >> 24) & 0xff) as usize;
    let mantissa = bits & 0x007f_ffff;

    if mantissa == 0 {
        return Ok([0u8; 32]);
    }

    let mut target = [0u8; 32];
    if exponent <= 3 {
        let value = mantissa >> (8 * (3 - exponent));
        let bytes = value.to_be_bytes();
        target[28..32].copy_from_slice(&bytes);
        return Ok(target);
    }

    let shift = exponent - 3;
    if shift > 29 {
        return Err(PoolError::Other(anyhow::anyhow!(
            "bits overflow target width: {bits:08x}"
        )));
    }

    let mantissa_bytes = [
        ((mantissa >> 16) & 0xff) as u8,
        ((mantissa >> 8) & 0xff) as u8,
        (mantissa & 0xff) as u8,
    ];
    let offset = 32 - 3 - shift;
    target[offset..offset + 3].copy_from_slice(&mantissa_bytes);
    Ok(target)
}

fn div_be_u256_by_u64(value: &[u8; 32], divisor: u64) -> [u8; 32] {
    let mut out = [0u8; 32];
    let mut rem: u128 = 0;

    for (i, byte) in value.iter().enumerate() {
        let accum = (rem << 8) | (*byte as u128);
        out[i] = (accum / divisor as u128) as u8;
        rem = accum % divisor as u128;
    }

    out
}

/// Convert `getblocktemplate`'s `previousblockhash` into Stratum
/// `mining.notify` prev-hash format.
///
/// Core returns the hash in **display** (big-endian) order — the same string
/// `getblockhash` prints. A block header's `hashPrevBlock` field, by contrast,
/// holds the hash in **internal** byte order (the full byte-reverse of the
/// display string). The canonical Stratum prev-hash is that internal hash with
/// each 4-byte word byte-swapped; the miner (and our [`build_header`]) recover
/// the internal bytes by swapping each word back.
///
/// So the conversion is two steps: full 32-byte reverse (display → internal),
/// then a per-word swap. Doing only the per-word swap — as an earlier version
/// did — cancels against `build_header`'s swap and leaves the header carrying
/// the *display*-order hash, which no node recognizes (`prev-blk-not-found`),
/// silently invalidating every block this pool finds. Share validation never
/// caught it because it reconstructs the same header and only checks PoW.
pub fn stratum_prev_hash(core_hex: &str) -> Result<String, PoolError> {
    let mut bytes = hex::decode(core_hex)
        .map_err(|_| PoolError::Other(anyhow::anyhow!("Invalid prev_hash hex")))?;
    if bytes.len() != 32 {
        return Err(PoolError::Other(anyhow::anyhow!(
            "prev_hash must be 32 bytes"
        )));
    }
    bytes.reverse(); // display (big-endian) → internal byte order
    for chunk in bytes.chunks_mut(4) {
        chunk.reverse(); // internal → Stratum per-word swap
    }
    Ok(hex::encode(bytes))
}

/// Locate the first occurrence of `needle` in `haystack`.
fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::consensus::deserialize;

    /// BIP173 test-vector P2WPKH address; only needs to parse into a script.
    const ADDR: &str = "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4";

    fn gbt_with_txids(txids: &[&str]) -> crate::bitcoin::rpc::GbtResult {
        crate::bitcoin::rpc::GbtResult {
            version: 0x2000_0000,
            // Mainnet block 1's prev hash (the genesis hash), in RPC byte order.
            prev_hash: "000000000019d6689c085ae165831e934ff763ae46a2a6c172b3f1b60a8ce26f"
                .to_string(),
            bits: "1d00ffff".to_string(),
            cur_time: 1_700_000_000,
            min_time: 1_699_999_000,
            height: 900_000,
            coinbase_value: 312_500_000,
            transactions: txids
                .iter()
                .map(|t| crate::bitcoin::rpc::GbtTransaction {
                    data: vec![],
                    txid: (*t).to_string(),
                    hash: (*t).to_string(),
                    fee: 0,
                    weight: 0,
                })
                .collect(),
            longpoll_id: None,
            default_witness_commitment: None,
            rules: vec![],
        }
    }

    #[test]
    fn coinbase_only_keeps_the_subsidy_and_drops_fees_and_commitment() {
        let a = "11".repeat(32);
        let b = "22".repeat(32);
        let mut gbt = gbt_with_txids(&[&a, &b]);
        gbt.transactions[0].fee = 1_000;
        gbt.transactions[1].fee = 2_345;
        gbt.coinbase_value = 312_500_000 + 3_345;
        gbt.default_witness_commitment = Some(format!("6a24aa21a9ed{}", "33".repeat(32)));

        let bare = coinbase_only(&gbt).unwrap();
        assert!(bare.transactions.is_empty());
        assert_eq!(bare.coinbase_value, 312_500_000, "subsidy only");
        assert_eq!(bare.default_witness_commitment, None);
        assert_eq!(bare.prev_hash, gbt.prev_hash);
        assert_eq!(bare.height, gbt.height);
        assert_eq!(bare.bits, gbt.bits);

        // The job pays the subsidy, has no commitment output and an empty
        // merkle branch.
        let job = build_job(&bare, ADDR, "tag", 4, 4).unwrap();
        assert_eq!(job.coinbase_value, 312_500_000);
        assert!(job.transactions.is_empty());
        assert!(job.merkle_branch.is_empty());
        let cb: Transaction = deserialize(&job.coinbase_template).unwrap();
        assert_eq!(cb.output.len(), 1, "reward output only");
        assert_eq!(cb.output[0].value.to_sat(), 312_500_000);
    }

    #[test]
    fn coinbase_only_refuses_fees_above_the_coinbase_value() {
        let a = "11".repeat(32);
        let mut gbt = gbt_with_txids(&[&a]);
        gbt.coinbase_value = 100;
        gbt.transactions[0].fee = 101;
        assert!(coinbase_only(&gbt).is_err());
    }

    #[test]
    fn wrong_length_extranonce2_yields_one_predictable_coinbase() {
        // Why the session layer must reject a wrong-length extranonce2 before it
        // gets here: on a width mismatch this returns the template with the
        // extranonce region still zeroed, so every wrong-length value maps to the
        // SAME coinbase — and therefore the same merkle root and header hash.
        // Since the dedup key includes the raw extranonce2 bytes, one valid share
        // could otherwise be replayed indefinitely under different lengths.
        let job = build_job(&gbt_with_txids(&[]), ADDR, "tag", 4, 4).unwrap();
        let en1 = [0xAAu8; 4];

        let correct = job.assemble_coinbase(&en1, &[1, 2, 3, 4]);
        let too_short = job.assemble_coinbase(&en1, &[1, 2, 3]);
        let too_long = job.assemble_coinbase(&en1, &[1, 2, 3, 4, 5]);
        let different_short = job.assemble_coinbase(&en1, &[9, 9, 9]);

        assert_ne!(
            correct, too_short,
            "a correctly sized extranonce2 must actually be spliced in"
        );
        assert_eq!(
            too_short, too_long,
            "mismatched widths collapse to the same coinbase"
        );
        assert_eq!(
            too_short, different_short,
            "the value is ignored entirely, so it is fully predictable"
        );
    }

    #[test]
    fn malformed_gbt_txid_errors_instead_of_panicking() {
        // A txid that does not decode to exactly 32 bytes used to hit
        // `copy_from_slice` with mismatched lengths, panicking inside the
        // template engine's task and stopping all future job builds for the
        // process lifetime. It must surface as a recoverable error instead.
        let good = "a".repeat(64);
        assert!(build_job(&gbt_with_txids(&[&good]), ADDR, "tag", 4, 4).is_ok());

        for bad in ["", "abcd", "zz".repeat(32).as_str(), &"a".repeat(66)] {
            let err = build_job(&gbt_with_txids(&[bad]), ADDR, "tag", 4, 4);
            assert!(
                err.is_err(),
                "malformed txid {bad:?} should be rejected, not accepted"
            );
        }
    }

    #[test]
    fn test_bip34_height_encoding() {
        // Must match Bitcoin Core's `CScript() << nHeight` exactly, or the
        // block is rejected with bad-cb-height.
        // 0 → OP_0
        assert_eq!(encode_bip34_height(0), vec![0x00]);
        // 1..=16 → OP_1..OP_16 (0x51..0x60), single byte
        assert_eq!(encode_bip34_height(1), vec![0x51]);
        assert_eq!(encode_bip34_height(16), vec![0x60]);
        // 17 is the first data-push height: push 1 byte 0x11
        assert_eq!(encode_bip34_height(17), vec![0x01, 0x11]);
        // 127 fits in one byte without sign extension
        assert_eq!(encode_bip34_height(127), vec![0x01, 0x7f]);
        // 128 needs a 0x00 sign byte so the top bit isn't read as negative
        assert_eq!(encode_bip34_height(128), vec![0x02, 0x80, 0x00]);
        // A realistic post-BIP34 mainnet height: 0x0DBBA0 = 900_000
        assert_eq!(encode_bip34_height(900_000), vec![0x03, 0xa0, 0xbb, 0x0d]);
    }

    #[test]
    fn test_bits_to_target_mainnet_genesis() {
        // Genesis bits: 0x1d00ffff
        let target = bits_to_target("1d00ffff").unwrap();
        assert_eq!(&target[..6], &[0, 0, 0, 0, 0xff, 0xff]);
    }

    #[test]
    fn test_difficulty_to_target_diff1() {
        let t = difficulty_to_target(1);
        assert!(t[4] > 0, "diff-1 target should be non-zero around byte 4");
    }

    #[test]
    fn test_stratum_prev_hash_yields_correct_header_internal_bytes() {
        // Ground truth: the regtest genesis. `getblockhash 0` prints the
        // DISPLAY hash; a block header's hashPrevBlock must hold the INTERNAL
        // bytes = the full byte-reverse of the display string.
        let display = "0f9188f13cb7b2c71f2a335e3a4fc328bf5beb436012afca590b1a11466e2206";
        let mut internal = hex::decode(display).unwrap();
        internal.reverse();

        // stratum_prev_hash() is what we put on the wire in mining.notify.
        let stratum = hex::decode(stratum_prev_hash(display).unwrap()).unwrap();

        // build_header() recovers the header field by swapping each 4-byte word.
        // Replicate that exact step here; the result MUST equal the internal
        // bytes, or the node rejects the block with prev-blk-not-found.
        let mut recovered = stratum.clone();
        for chunk in recovered.chunks_mut(4) {
            chunk.reverse();
        }
        assert_eq!(
            recovered, internal,
            "header hashPrevBlock must equal the genesis internal byte order"
        );
        // And the wire value must NOT be the naive per-word swap of display
        // (the old bug), which would round-trip back to display order.
        let mut naive = hex::decode(display).unwrap();
        for chunk in naive.chunks_mut(4) {
            chunk.reverse();
        }
        assert_ne!(
            stratum, naive,
            "regression: prev-hash reverted to the buggy transform"
        );
    }

    #[test]
    fn test_empty_merkle_branch() {
        let branch = compute_merkle_branch(&[]);
        assert!(branch.is_empty());
    }

    #[test]
    fn test_merkle_branch_for_three_transactions() {
        let tx1 = [0x11u8; 32];
        let tx2 = [0x22u8; 32];
        let branch = compute_merkle_branch(&[tx1, tx2]);
        assert_eq!(branch.len(), 2);
        assert_eq!(branch[0], hex::encode(tx1));

        let mut buf = [0u8; 64];
        buf[..32].copy_from_slice(&tx2);
        buf[32..].copy_from_slice(&tx2);
        assert_eq!(branch[1], hex::encode(double_sha256(&buf)));
    }
}
