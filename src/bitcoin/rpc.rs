/// bitcoin/rpc.rs
///
/// Thin wrapper around `bitcoincore-rpc` providing:
///  - Cookie-file authentication (Bitcoin Knots compatible)
///  - Transparent recovery from cookie rotation (bitcoind restart)
///  - `getblocktemplate`
///  - `submitblock`
///  - Best-block-hash polling (ZMQ fallback)
use crate::{config::RpcConfig, error::PoolError};
use anyhow::{anyhow, Result};
use bitcoincore_rpc::{Client, RpcApi};
use serde_json::{json, Value};
use std::sync::RwLock;
use tracing::{info, warn};

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct GbtResult {
    pub version: u32,
    pub prev_hash: String,
    pub bits: String,
    pub cur_time: u32,
    /// Earliest block time the node will accept (median-time-past + 1).
    pub min_time: u32,
    pub height: u64,
    pub coinbase_value: u64,
    pub transactions: Vec<GbtTransaction>,
    pub longpoll_id: Option<String>,
    pub default_witness_commitment: Option<String>,
    pub rules: Vec<String>,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct GbtTransaction {
    pub data: Vec<u8>,
    pub txid: String,
    pub hash: String,
    pub fee: u64,
    pub weight: u64,
}

struct Inner {
    client: Client,
    /// Cookie contents (user, password) we built `client` with, if cookie auth is in use.
    /// `None` means we're using explicit creds from config and rotation recovery is a no-op.
    cookie: Option<(String, String)>,
}

pub struct RpcClient {
    cfg: RpcConfig,
    state: RwLock<Inner>,
}

/// The URL with any `user:password@` userinfo replaced, for log lines and
/// error messages. Credentials belong in the cookie file or the `user` and
/// `password` keys, but an operator who puts them in the URL should not find
/// them in the journal or a pasted error.
pub(crate) fn redact_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let (authority, path) = rest.split_at(authority_end);
    match authority.rfind('@') {
        Some(at) => format!("{scheme}://***@{}{path}", &authority[at + 1..]),
        None => url.to_string(),
    }
}

/// Build a client that honours the configured timeout.
///
/// `Client::new` builds the transport with its own default (15s) and gives no
/// way to override it, so `timeout_secs` was parsed and then silently ignored:
/// an operator tightening it to bound submit failover got no such thing.
///
/// The timeout covers every call, including the inline `submitblock` attempts
/// on the block-found path. That is safe: a submission that times out after the
/// node already accepted it is retried, and the node answers `duplicate`, which
/// `submit_block` already maps to success.
fn build_client(url: &str, auth: bitcoincore_rpc::Auth, timeout_secs: u64) -> Result<Client> {
    let (user, pass) = auth.get_user_pass()?;
    let transport = bitcoincore_rpc::jsonrpc::simple_http::SimpleHttpTransport::builder()
        .url(url)
        .map_err(|e| anyhow::anyhow!("Parsing Bitcoin RPC url '{}': {e}", redact_url(url)))?
        .timeout(std::time::Duration::from_secs(timeout_secs))
        .auth(user.unwrap_or_default(), pass)
        .build();
    Ok(Client::from_jsonrpc(
        bitcoincore_rpc::jsonrpc::Client::with_transport(transport),
    ))
}

/// Floor for the RPC timeout, in seconds.
///
/// The timeout bounds every call including the inline `submitblock` attempts,
/// and full-block validation on a busy node takes on the order of seconds, so a
/// very low value risks aborting submissions that were about to succeed.
const MIN_TIMEOUT_SECS: u64 = 5;

/// Raise a too-low configured timeout to the floor, warning if it was raised.
///
/// Deliberately not a boot failure. `timeout_secs` was parsed and ignored until
/// it started being applied, so any deployment running a low value had a
/// working pool; refusing to start would break it on upgrade over a setting
/// that had never done anything.
fn effective_timeout_secs(configured: u64) -> u64 {
    if configured < MIN_TIMEOUT_SECS {
        warn!(
            "[bitcoin_rpc] timeout_secs = {configured} is below the {MIN_TIMEOUT_SECS}s floor; \
             using {MIN_TIMEOUT_SECS}s. It bounds every RPC including submitblock, and block \
             validation can take seconds."
        );
        MIN_TIMEOUT_SECS
    } else {
        configured
    }
}

/// How far the best chain must be past a block's height before a block that is
/// not on it counts as lost.
const LOST_AT_DEPTH: u64 = 6;

/// See `RpcClient::block_fate`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockFate {
    OnBestChain,
    /// Not on the best chain, but it may still get there: the node has not
    /// connected the blocks before it, or another block at the same height is
    /// only slightly ahead.
    Undecided,
    /// The best chain has left it behind.
    Lost,
}

impl RpcClient {
    pub fn new(cfg: &RpcConfig) -> Result<Self> {
        // Normalise once so the cookie-rotation rebuild reuses the same value
        // without re-warning on every rotation.
        let mut cfg = cfg.clone();
        cfg.timeout_secs = effective_timeout_secs(cfg.timeout_secs);

        let cookie = cfg.read_cookie().ok();
        let auth = cfg.rpc_auth()?;
        let client = build_client(&cfg.url, auth, cfg.timeout_secs)?;
        info!(
            "Bitcoin RPC connected to {} (timeout {}s)",
            redact_url(&cfg.url),
            cfg.timeout_secs
        );
        Ok(Self {
            cfg,
            state: RwLock::new(Inner { client, cookie }),
        })
    }

    /// Run `f` against the current client. If it fails and the cookie file on
    /// disk has changed since we built the client, rebuild and retry once —
    /// this recovers from a bitcoind restart without operator intervention.
    fn call_with_refresh<F, T>(&self, f: F) -> Result<T, PoolError>
    where
        F: Fn(&Client) -> Result<T, PoolError>,
    {
        let first_err = {
            let guard = self.state.read().expect("rpc state lock poisoned");
            match f(&guard.client) {
                Ok(v) => return Ok(v),
                Err(e) => e,
            }
        };

        // Only rebuild on cookie rotation — unreadable cookie or unchanged cookie
        // means this failure isn't something we can fix by reconnecting.
        let fresh_cookie = match self.cfg.read_cookie() {
            Ok(c) => c,
            Err(_) => return Err(first_err),
        };

        {
            let guard = self.state.read().expect("rpc state lock poisoned");
            if guard.cookie.as_ref() == Some(&fresh_cookie) {
                return Err(first_err);
            }
        }

        warn!("Bitcoin RPC cookie changed on disk; rebuilding client and retrying");
        let new_client = build_client(
            &self.cfg.url,
            bitcoincore_rpc::Auth::UserPass(fresh_cookie.0.clone(), fresh_cookie.1.clone()),
            self.cfg.timeout_secs,
        )
        .map_err(|e| PoolError::Other(anyhow::anyhow!(e)))?;

        {
            let mut guard = self.state.write().expect("rpc state lock poisoned");
            guard.client = new_client;
            guard.cookie = Some(fresh_cookie);
        }

        let guard = self.state.read().expect("rpc state lock poisoned");
        f(&guard.client)
    }

    /// The chain the connected node is on, per `getblockchaininfo`:
    /// "main" | "test" | "signet" | "regtest". Queried once at boot — it is
    /// the source of truth for payout-address network validation.
    pub fn chain(&self) -> Result<String, PoolError> {
        let info: Value =
            self.call_with_refresh(|c| c.call("getblockchaininfo", &[]).map_err(PoolError::Rpc))?;
        info.get("chain")
            .and_then(|v| v.as_str())
            .map(str::to_owned)
            .ok_or_else(|| {
                PoolError::Other(anyhow::anyhow!(
                    "getblockchaininfo response missing 'chain'"
                ))
            })
    }

    pub fn get_block_template(&self) -> Result<GbtResult, PoolError> {
        let result: Value = self.call_with_refresh(|c| {
            let request = json!({
                "rules": ["segwit"],
                "capabilities": ["coinbasetxn", "workid"]
            });
            c.call("getblocktemplate", &[request])
                .map_err(PoolError::Rpc)
        })?;

        let transactions = result
            .get("transactions")
            .and_then(Value::as_array)
            .map(|txs| txs.iter().map(parse_gbt_transaction).collect())
            .transpose()?
            .unwrap_or_default();

        Ok(GbtResult {
            version: value_as_u32(&result, "version")?,
            prev_hash: value_as_string(&result, "previousblockhash")?,
            bits: value_as_string(&result, "bits")?,
            cur_time: value_as_u32(&result, "curtime")?,
            // Every Core/Knots GBT carries mintime; fall back to curtime so an
            // unusual node only tightens the share window, never breaks it.
            min_time: value_as_u32(&result, "mintime")
                .unwrap_or_else(|_| value_as_u32(&result, "curtime").unwrap_or(0)),
            height: value_as_u64(&result, "height")?,
            coinbase_value: value_as_u64(&result, "coinbasevalue")?,
            transactions,
            longpoll_id: result
                .get("longpollid")
                .and_then(Value::as_str)
                .map(str::to_owned),
            default_witness_commitment: result
                .get("default_witness_commitment")
                .and_then(Value::as_str)
                .map(str::to_owned),
            rules: result
                .get("rules")
                .and_then(Value::as_array)
                .map(|rules| {
                    rules
                        .iter()
                        .filter_map(|r| r.as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default(),
        })
    }

    pub fn submit_block(&self, block_hex: &str) -> Result<(), PoolError> {
        let result: Value = self.call_with_refresh(|c| {
            c.call("submitblock", &[json!(block_hex)])
                .map_err(PoolError::Rpc)
        })?;

        if result.is_null() {
            info!("🎉 Block accepted by network!");
            return Ok(());
        }

        match result.as_str() {
            // The node already has this block — an earlier (possibly retried)
            // submission went through. Success, not an error.
            Some("duplicate") | Some("duplicate-inconclusive") => {
                info!("submitblock: node already has this block (duplicate)");
                Ok(())
            }
            // Valid block that did not become the chain tip (lost a same-height
            // race). It was accepted and stored — resubmitting cannot help.
            Some("inconclusive") => {
                warn!("submitblock: block valid but not on the best chain (inconclusive)");
                Ok(())
            }
            Some(reason) => {
                warn!("submitblock rejected: {reason}");
                Err(PoolError::SubmitBlockRejected(reason.to_owned()))
            }
            None => Err(PoolError::Other(anyhow!(
                "unexpected submitblock response: {result}"
            ))),
        }
    }

    /// What became of a block the node has, at `height`. `submit_block`
    /// answers `Ok` for a valid block that is not on the best chain as well,
    /// and the submit answer cannot tell the two apart once it says
    /// "duplicate".
    pub fn block_fate(&self, hash_hex: &str, height: u64) -> Result<BlockFate, PoolError> {
        let header: Value = self.call_with_refresh(|c| {
            c.call("getblockheader", &[json!(hash_hex)])
                .map_err(PoolError::Rpc)
        })?;
        // -1 for a block that is not on the best chain.
        let confirmations = header
            .get("confirmations")
            .and_then(Value::as_i64)
            .ok_or_else(|| PoolError::Other(anyhow!("getblockheader without confirmations")))?;
        if confirmations > 0 {
            return Ok(BlockFate::OnBestChain);
        }
        let tip = self.call_with_refresh(|c| c.get_block_count().map_err(PoolError::Rpc))?;
        Ok(if tip >= height + LOST_AT_DEPTH {
            BlockFate::Lost
        } else {
            BlockFate::Undecided
        })
    }

    pub fn best_block_hash(&self) -> Result<String, PoolError> {
        self.call_with_refresh(|c| {
            c.get_best_block_hash()
                .map(|h| h.to_string())
                .map_err(PoolError::Rpc)
        })
    }

    // ── Template policy, enforce mode ────────────────────────────────────────
    //
    // Called only from the policy task, on an `RpcClient` of its own, so none
    // of these wait in line with `getblocktemplate` or `submitblock` (see
    // "Latency" in docs/design/template-policy.md).

    /// `getnetworkinfo.subversion`, e.g. `/Satoshi:29.3.0/Knots:20260507/`.
    pub fn subversion(&self) -> Result<String, PoolError> {
        let info: Value =
            self.call_with_refresh(|c| c.call("getnetworkinfo", &[]).map_err(PoolError::Rpc))?;
        value_as_string(&info, "subversion")
    }

    /// Seconds the node has been running. A value lower than the last one
    /// read means the node restarted.
    pub fn uptime(&self) -> Result<u64, PoolError> {
        let v: Value = self.call_with_refresh(|c| c.call("uptime", &[]).map_err(PoolError::Rpc))?;
        v.as_u64()
            .ok_or_else(|| PoolError::Other(anyhow!("unexpected uptime response: {v}")))
    }

    /// Every txid in the node's mempool.
    pub fn raw_mempool(&self) -> Result<Vec<String>, PoolError> {
        let v: Value =
            self.call_with_refresh(|c| c.call("getrawmempool", &[]).map_err(PoolError::Rpc))?;
        v.as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|t| t.as_str().map(str::to_owned))
                    .collect()
            })
            .ok_or_else(|| PoolError::Other(anyhow!("unexpected getrawmempool response")))
    }

    /// The serialized transaction, for a transaction in the mempool. Works
    /// without `-txindex`: the node looks in its mempool first.
    pub fn raw_transaction(&self, txid: &str) -> Result<Vec<u8>, PoolError> {
        let v: Value = self.call_with_refresh(|c| {
            c.call("getrawtransaction", &[json!(txid), json!(false)])
                .map_err(PoolError::Rpc)
        })?;
        let hex_str = v
            .as_str()
            .ok_or_else(|| PoolError::Other(anyhow!("unexpected getrawtransaction response")))?;
        hex::decode(hex_str)
            .map_err(|e| PoolError::Other(anyhow!("getrawtransaction returned bad hex: {e}")))
    }

    /// The node's `getprioritisedtransactions`: every fee delta it holds,
    /// whoever set it.
    pub fn prioritised_transactions(&self) -> Result<Vec<PrioritisedEntry>, PoolError> {
        let v: Value = self.call_with_refresh(|c| {
            c.call("getprioritisedtransactions", &[])
                .map_err(PoolError::Rpc)
        })?;
        parse_prioritised(&v)
    }

    /// `prioritisetransaction <txid> <priority_delta> <fee_delta>`. Deltas add
    /// to what the node already holds for the txid. `priority_delta` must be
    /// 0 on Core and Roots, where the argument is a dummy.
    pub fn prioritise_transaction(
        &self,
        txid: &str,
        priority_delta: f64,
        fee_delta: i64,
    ) -> Result<(), PoolError> {
        let _: Value = self.call_with_refresh(|c| {
            c.call(
                "prioritisetransaction",
                &[json!(txid), json!(priority_delta), json!(fee_delta)],
            )
            .map_err(PoolError::Rpc)
        })?;
        Ok(())
    }

    pub fn network_hashrate(
        &self,
        blocks: Option<u64>,
        height: Option<u64>,
    ) -> Result<f64, PoolError> {
        self.call_with_refresh(|c| {
            c.get_network_hash_ps(blocks, height)
                .map_err(PoolError::Rpc)
        })
    }

    /// Estimate the difficulty change (percent, e.g. `+1.85`) at the next
    /// 2016-block retarget using accurate on-chain timestamps for the current
    /// epoch — not a hashrate proxy.
    ///
    /// The retarget keeps 2016 blocks at ~10 min each, so
    ///   new / old = target_timespan / projected_actual_timespan
    ///             = 600 × blocks_into_epoch / elapsed_seconds
    /// where `elapsed_seconds` is measured between the first block of the epoch
    /// and the chain tip. Clamped to the protocol's [-75%, +300%] limit.
    /// Returns `NaN` right after a retarget (no interval to measure yet).
    pub fn estimate_difficulty_change_pct(&self) -> Result<f64, PoolError> {
        self.call_with_refresh(|c| {
            let height = c.get_block_count().map_err(PoolError::Rpc)?;
            let into_epoch = height % 2016;
            if into_epoch == 0 {
                return Ok(f64::NAN);
            }
            let epoch_start = height - into_epoch;

            let tip_hash = c.get_block_hash(height).map_err(PoolError::Rpc)?;
            let start_hash = c.get_block_hash(epoch_start).map_err(PoolError::Rpc)?;
            let tip_time = c.get_block_header(&tip_hash).map_err(PoolError::Rpc)?.time as i64;
            let start_time = c
                .get_block_header(&start_hash)
                .map_err(PoolError::Rpc)?
                .time as i64;

            let elapsed = (tip_time - start_time) as f64;
            if elapsed <= 0.0 {
                return Ok(f64::NAN);
            }
            let expected = into_epoch as f64 * 600.0;
            Ok(((expected / elapsed - 1.0) * 100.0).clamp(-75.0, 300.0))
        })
    }
}

fn parse_gbt_transaction(tx: &Value) -> Result<GbtTransaction, PoolError> {
    let data_hex = tx
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| PoolError::Other(anyhow!("GBT transaction missing data field")))?;

    let data = hex::decode(data_hex)
        .map_err(|e| PoolError::Other(anyhow!("GBT transaction data hex decode: {e}")))?;

    Ok(GbtTransaction {
        data,
        txid: value_as_string(tx, "txid")?,
        hash: tx
            .get("hash")
            .and_then(Value::as_str)
            .or_else(|| tx.get("wtxid").and_then(Value::as_str))
            .unwrap_or_default()
            .to_owned(),
        fee: value_as_u64(tx, "fee")?,
        weight: value_as_u64(tx, "weight")?,
    })
}

fn value_as_string(v: &Value, key: &str) -> Result<String, PoolError> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| {
            PoolError::Other(anyhow!("missing or invalid getblocktemplate field: {key}"))
        })
}

fn value_as_u64(v: &Value, key: &str) -> Result<u64, PoolError> {
    v.get(key).and_then(Value::as_u64).ok_or_else(|| {
        PoolError::Other(anyhow!("missing or invalid getblocktemplate field: {key}"))
    })
}

fn value_as_u32(v: &Value, key: &str) -> Result<u32, PoolError> {
    let n = value_as_u64(v, key)?;
    u32::try_from(n).map_err(|_| {
        PoolError::Other(anyhow!(
            "getblocktemplate field out of range for u32: {key}"
        ))
    })
}

/// One entry of `getprioritisedtransactions`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrioritisedEntry {
    pub txid: String,
    /// Sum of every fee delta set for the txid, in sats.
    pub fee_delta: i64,
    /// False once the transaction left the mempool without being mined
    /// (expired, evicted, replaced): the node keeps the delta until a block
    /// confirms the transaction or a conflict.
    pub in_mempool: bool,
}

fn parse_prioritised(v: &Value) -> Result<Vec<PrioritisedEntry>, PoolError> {
    let obj = v.as_object().ok_or_else(|| {
        PoolError::Other(anyhow!("unexpected getprioritisedtransactions response"))
    })?;
    obj.iter()
        .map(|(txid, e)| {
            let fee_delta = e.get("fee_delta").and_then(Value::as_i64).ok_or_else(|| {
                PoolError::Other(anyhow!(
                    "getprioritisedtransactions: {txid} has no fee_delta"
                ))
            })?;
            Ok(PrioritisedEntry {
                txid: txid.clone(),
                fee_delta,
                in_mempool: e
                    .get("in_mempool")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{effective_timeout_secs, redact_url, MIN_TIMEOUT_SECS};

    #[test]
    fn prioritised_entries_parse_from_core_and_knots_shapes() {
        // Core lists modified_fee only for mempool entries; Knots adds
        // priority_delta. Neither matters here.
        let v = serde_json::json!({
            "aa": {"fee_delta": -1000000003, "in_mempool": true, "modified_fee": -999997753},
            "bb": {"fee_delta": 5000, "in_mempool": false, "priority_delta": -1e17},
        });
        let mut got = super::parse_prioritised(&v).unwrap();
        got.sort_by(|a, b| a.txid.cmp(&b.txid));
        assert_eq!(
            got,
            vec![
                super::PrioritisedEntry {
                    txid: "aa".into(),
                    fee_delta: -1_000_000_003,
                    in_mempool: true
                },
                super::PrioritisedEntry {
                    txid: "bb".into(),
                    fee_delta: 5000,
                    in_mempool: false
                },
            ]
        );
        assert!(super::parse_prioritised(&serde_json::json!([])).is_err());
        assert!(super::parse_prioritised(&serde_json::json!({"cc": {}})).is_err());
    }

    #[test]
    fn userinfo_is_redacted_from_urls() {
        assert_eq!(
            redact_url("http://alice:s3cret@127.0.0.1:8332/"),
            "http://***@127.0.0.1:8332/"
        );
        assert_eq!(
            redact_url("http://alice:p@ss@node.lan:8332/wallet/x"),
            "http://***@node.lan:8332/wallet/x"
        );
        // No userinfo: unchanged. Paths and queries never count as userinfo.
        assert_eq!(redact_url("http://127.0.0.1:8332"), "http://127.0.0.1:8332");
        assert_eq!(redact_url("http://h/a@b"), "http://h/a@b");
        assert_eq!(redact_url("not a url"), "not a url");
    }

    #[test]
    fn a_too_low_timeout_is_raised_to_the_floor_not_rejected() {
        // Values below the floor are clamped rather than fatal, so upgrading
        // cannot stop a pool that was running on an inert low value.
        assert_eq!(effective_timeout_secs(0), MIN_TIMEOUT_SECS);
        assert_eq!(effective_timeout_secs(2), MIN_TIMEOUT_SECS);
        // At or above the floor the operator's value is honoured exactly.
        assert_eq!(effective_timeout_secs(MIN_TIMEOUT_SECS), MIN_TIMEOUT_SECS);
        assert_eq!(effective_timeout_secs(10), 10);
        assert_eq!(effective_timeout_secs(600), 600);
    }
}
