//! solo-pool-rs: solo BTC mining pool (Stratum V1 + V2, auto-detected on one port)
//!
//! Usage: `solo-pool-rs [--config] [path]`, default `config.toml`; also
//! `--version` and `--help`.
//!
//! Startup sequence:
//!   1. Load config.toml
//!   2. Initialise tracing (structured or plain)
//!   3. Start Prometheus metrics endpoint
//!   4. Connect to the Bitcoin node's RPC (cookie, else user/password)
//!   5. Start the ZMQ block-notification listener and the RPC tip poll beside it
//!   6. Bootstrap the template engine and build first job
//!   7. Start the TCP accept loop
use anyhow::{Context, Result};
use solo_pool_rs::{
    bitcoin::{rpc::RpcClient, zmq},
    config, metrics,
    mining::{engine::TemplateEngine, policy::TemplateObserver},
    network, protocol,
    security::BanList,
    settings,
    stats::PoolStats,
};
use std::sync::Arc;
use tracing::info;

const USAGE: &str = "\
Solo Bitcoin mining pool: Stratum V1 and V2 on one port.

Usage: solo-pool-rs [--config] [PATH]

  PATH             config file (default: config.toml in the working directory)
  -V, --version    print the version and exit
  -h, --help       print this help and exit

Any scalar config value can be set with SOLO_POOL_<SECTION>__<KEY>; see
config.toml.example.
";

#[derive(Debug, PartialEq)]
enum Cli {
    Run(String),
    Version,
    Help,
}

fn parse_args(mut args: impl Iterator<Item = String>) -> Cli {
    match args.next().as_deref() {
        Some("-V" | "--version") => Cli::Version,
        Some("-h" | "--help") => Cli::Help,
        Some("--config") => Cli::Run(args.next().unwrap_or_else(|| "config.toml".to_string())),
        Some(path) => Cli::Run(path.to_string()),
        None => Cli::Run("config.toml".to_string()),
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    // ── Config ────────────────────────────────────────────────────────────────
    let cfg_path = match parse_args(std::env::args().skip(1)) {
        Cli::Run(path) => path,
        Cli::Version => {
            println!("solo-pool-rs {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Cli::Help => {
            print!("{USAGE}");
            return Ok(());
        }
    };

    let config = Arc::new(
        config::load(&cfg_path).with_context(|| format!("Loading config from '{cfg_path}'"))?,
    );

    // ── Logging ───────────────────────────────────────────────────────────────
    init_tracing(&config.logging);
    for name in &config.env_overrides {
        info!("Config override from environment: {name}");
    }
    if let Some(msg) = config::credential_exposure_warning(&cfg_path, &config) {
        tracing::warn!("{msg}");
    }

    info!(
        version = env!("CARGO_PKG_VERSION"),
        listen  = %config.pool.listen_addr,
        address = %config.pool.coinbase_address,
        "solo-pool-rs starting"
    );

    // ── Metrics ───────────────────────────────────────────────────────────────
    let prometheus_handle = metrics::init(&config.metrics.prometheus_addr);

    // ── Pool stats (HTTP dashboard snapshot + in-memory state)
    // Supports optional SQLite persistence for all-time best values.
    let stats = PoolStats::new_with_store(config.metrics.stats_db_path.clone());

    // ── Bitcoin RPC ───────────────────────────────────────────────────────────
    let rpc =
        Arc::new(RpcClient::new(&config.bitcoin_rpc).context("Connecting to Bitcoin Knots RPC")?);

    // ── Runtime settings (payout address; network detected from the node) ────
    // The node's chain is the source of truth: the payout address must
    // validate against it before any job is built. A previous dashboard save
    // (persisted in the stats DB) overrides the config address.
    let node_chain = rpc
        .chain()
        .context("Querying node chain (getblockchaininfo)")?;
    info!(chain = %node_chain, "Connected node chain detected");
    let runtime_settings = settings::RuntimeSettings::new(&config.pool, &node_chain)?;
    match stats.load_setting("coinbase_address") {
        Ok(address) => runtime_settings.apply_persisted(address),
        Err(e) => runtime_settings.saved_address_unreadable(e),
    }
    if let Some(reason) = runtime_settings.paused_reason() {
        tracing::warn!("{reason}");
    }

    // ── Hashrate history recorder (every 10 minutes) ─────────────────────────
    // Sleep first: a sample taken at boot is a zero (no miner has reconnected
    // yet), and the chart drew it as a ramp down to nothing across every
    // restart. Downtime is shown as a gap instead (see chart_json), which the
    // shutdown hook's final sample and the first post-boot sample delimit.
    {
        let stats = stats.clone();
        tokio::spawn(async move {
            let interval = tokio::time::Duration::from_secs(10 * 60);
            loop {
                tokio::time::sleep(interval).await;
                stats.record_hashrate_snapshot();
            }
        });
    }

    // ── Share log flush (every 10 seconds) ───────────────────────────────────
    // Accepted shares queue in memory and land in SQLite here, off the share
    // path, so a worker's 3h/24h windows can be rebuilt after a restart. The
    // write is synchronous rusqlite, so it runs on the blocking pool.
    {
        let stats = stats.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(10));
            loop {
                interval.tick().await;
                let stats = stats.clone();
                if let Err(e) = tokio::task::spawn_blocking(move || stats.flush_share_log()).await {
                    tracing::warn!("Share log flush task failed: {e}");
                }
            }
        });
    }

    // ── Prometheus refresh (every 30 seconds) ────────────────────────────────
    // The per-worker hashrate gauge is pushed from the session loop, so it
    // only moves while a miner is delivering traffic. Re-push decayed values
    // for offline workers so scrapes match the dashboard instead of holding
    // the last live value until the exporter's idle timeout. The same tick
    // sets the worker liveness gauges and the stats-store gauge, and touches
    // the pool-wide series so the idle timeout only ever expires worker
    // series. Pushing stops once the pruner evicts a worker from stats, after
    // which the idle timeout expires its series.
    if prometheus_handle.is_some() {
        let stats = stats.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(tokio::time::Duration::from_secs(30));
            loop {
                interval.tick().await;
                for (worker, hps) in stats.offline_worker_hashrates_10m() {
                    metrics::update_hashrate(hps, &worker);
                }
                for (worker, online, last_share_ts) in stats.worker_liveness() {
                    metrics::worker_liveness(&worker, online, last_share_ts);
                }
                if stats.store_configured() {
                    metrics::stats_store_ok(stats.store_error().is_none());
                }
                metrics::keep_pool_series_alive();
            }
        });
    }

    // ── Network hash rate poll ───────────────────────────────────────────────
    {
        let stats = stats.clone();
        let rpc = rpc.clone();
        tokio::spawn(async move {
            let interval = tokio::time::Duration::from_secs(30);
            loop {
                // bitcoincore-rpc is synchronous. Left unwrapped, a hung node
                // parks a runtime worker for the full transport timeout every
                // 30s — precisely when miners are also struggling.
                let poll = {
                    let rpc = rpc.clone();
                    tokio::task::spawn_blocking(move || {
                        (
                            rpc.network_hashrate(None, None),
                            rpc.estimate_difficulty_change_pct(),
                        )
                    })
                    .await
                };
                match poll {
                    Ok((hashrate, difficulty)) => {
                        match hashrate {
                            Ok(network_hps) => stats.set_network_hashrate(network_hps),
                            Err(e) => tracing::warn!("Failed to poll network hash rate: {e}"),
                        }
                        match difficulty {
                            Ok(pct) => stats.set_est_difficulty_change_pct(pct),
                            Err(e) => tracing::warn!("Failed to estimate difficulty change: {e}"),
                        }
                    }
                    Err(e) => tracing::warn!("Network stats poll task failed: {e}"),
                }
                tokio::time::sleep(interval).await;
            }
        });
    }

    // ── ZMQ / poll ────────────────────────────────────────────────────────────
    let new_block_rx = zmq::start(&config.zmq, rpc.clone()).await;

    // ── Template engine ───────────────────────────────────────────────────────
    // Template policy (experimental). Validated at config load, so the mode
    // cannot fail to parse here.
    let policy_mode = config.template_policy.mode()?;
    let policy_observer = match policy_mode {
        config::PolicyMode::Off => None,
        config::PolicyMode::Observe => {
            let rules = config.template_policy.rules();
            tracing::warn!(
                ?rules,
                "[template_policy] mode = \"observe\" is EXPERIMENTAL: its config keys, \
                 metrics and /stats fields may change in a minor release. Templates are \
                 checked against the rules and the results recorded; the jobs miners \
                 receive are unchanged"
            );
            Some(Arc::new(TemplateObserver::new(rules, "observe")))
        }
        config::PolicyMode::Enforce => {
            let rules = config.template_policy.rules();
            tracing::warn!(
                ?rules,
                "[template_policy] mode = \"enforce\" is EXPERIMENTAL: its config keys, \
                 metrics and /stats fields may change in a minor release. Declined \
                 transactions get a fee delta on the node so its templates leave them \
                 out. A template that still holds one is held for at most 30 s at \
                 the same tip, and mined as it is at a new tip"
            );
            Some(Arc::new(TemplateObserver::new(rules, "enforce")))
        }
    };
    let enforcer = if policy_mode == config::PolicyMode::Enforce {
        // Its own RPC client: policy calls never queue behind the engine's
        // getblocktemplate or a submitblock.
        let policy_rpc = Arc::new(
            solo_pool_rs::bitcoin::rpc::RpcClient::new(&config.bitcoin_rpc)
                .context("Creating the template policy's RPC client")?,
        );
        let rawtx = config.zmq.rawtx_endpoint.clone().filter(|e| !e.is_empty());
        if rawtx.is_none() {
            tracing::warn!(
                "[template_policy] enforce mode without [zmq] rawtx_endpoint: new \
                 transactions are seen only by the 30 s mempool sweep and the templates \
                 themselves, so more templates are held back. Set it to the node's \
                 -zmqpubrawtx endpoint."
            );
        }
        let enforcer = Arc::new(solo_pool_rs::mining::enforce::Enforcer::new(
            config.template_policy.rules(),
            policy_rpc,
            stats.clone(),
            rawtx.is_some(),
        ));
        enforcer.clone().spawn(rawtx.map(zmq::start_rawtx));
        Some(enforcer)
    } else {
        // Cancel any deltas an earlier enforce run left on the node.
        if let Ok(cleanup_rpc) = solo_pool_rs::bitcoin::rpc::RpcClient::new(&config.bitcoin_rpc) {
            tokio::spawn(solo_pool_rs::mining::enforce::clear_leftover_deltas(
                Arc::new(cleanup_rpc),
                stats.clone(),
            ));
        }
        None
    };
    let engine = TemplateEngine::new(
        rpc.clone(),
        config.pool.clone(),
        runtime_settings.clone(),
        stats.clone(),
        policy_observer,
        enforcer,
    );

    // Spawn the template refresh loop
    {
        let engine = engine.clone();
        tokio::spawn(engine.run(new_block_rx));
    }

    // Replay any found block whose submission was never confirmed (crash or
    // restart mid-retry). Off the boot path so a slow node cannot delay
    // accepting miners; "duplicate" from the node counts as success.
    {
        let engine = engine.clone();
        tokio::spawn(async move { engine.replay_archived_blocks().await });
    }

    // ── SV2 Noise authority (before the dashboard, which shows the pubkey) ────
    let sv2_authority_pubkey = if config.sv2.enabled {
        let pubkey = protocol::sv2::init_noise_authority(&config.sv2)
            .context("Initialising SV2 Noise authority key")?;
        if config.sv2.persist_authority_key {
            info!("SV2 authority public key: {pubkey} (pin this on the miner to verify pool identity)");
        } else {
            info!("SV2 authority public key: {pubkey} (ephemeral: persist_authority_key = false, changes every restart)");
        }
        Some(pubkey)
    } else {
        None
    };

    // ── Dashboard (after the engine exists: the Settings page triggers a
    //    clean-job refresh through it) ──────────────────────────────────────────
    network::dashboard::start(
        &config.metrics.prometheus_addr,
        stats.clone(),
        prometheus_handle,
        runtime_settings,
        engine.clone(),
        config.metrics.allow_runtime_settings,
        &config.pool.listen_addr,
        config.sv2.enabled,
        sv2_authority_pubkey,
        &config.metrics.allowed_hosts,
    )
    .await;

    // ── Security ──────────────────────────────────────────────────────────────
    let ban_list = BanList::new(config.security.ban_duration_secs);

    // ── TCP server ────────────────────────────────────────────────────────────
    network::server::run(
        config,
        engine.clone(),
        ban_list,
        stats.clone(),
        shutdown_signal(),
    )
    .await?;

    // ── Graceful shutdown ─────────────────────────────────────────────────────
    // The listener has closed. Persist what would otherwise be lost to the
    // ten-minute snapshot cadence, then give any inline block submission a
    // few seconds to reach the node. A block still unconfirmed after that is
    // in the archive and replays on the next boot.
    info!("Shutting down: writing final hashrate snapshot and share log");
    stats.record_hashrate_snapshot();
    stats.flush_share_log();
    if !engine
        .wait_for_inflight_submits(std::time::Duration::from_secs(5))
        .await
    {
        tracing::warn!(
            "Shutdown proceeding with a block submission still in flight; \
             it is archived and will be replayed at next start"
        );
    }
    // A block credited while waiting may have failed to reach the database.
    stats.rewrite_lost_records();
    info!("Shutdown complete");
    Ok(())
}

/// Resolves on SIGTERM (what `systemctl stop` and Docker send) or Ctrl-C.
async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(e) = tokio::signal::ctrl_c().await {
            tracing::warn!("Ctrl-C handler failed: {e}");
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(e) => {
                tracing::warn!("SIGTERM handler failed: {e}");
                std::future::pending::<()>().await;
            }
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => info!("Received Ctrl-C"),
        _ = terminate => info!("Received SIGTERM"),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tracing initialisation
// ─────────────────────────────────────────────────────────────────────────────

fn init_tracing(cfg: &config::LoggingConfig) {
    use tracing_subscriber::{fmt, EnvFilter};

    let filter = EnvFilter::try_new(&cfg.level).unwrap_or_else(|_| EnvFilter::new("info"));

    if let Some(log_dir) = cfg.log_dir() {
        use std::path::PathBuf;
        use tracing_appender::rolling::{RollingFileAppender, Rotation};

        // Expand ~ if present
        let log_dir_path = if let Some(stripped) = log_dir.strip_prefix("~/") {
            if let Some(home) = std::env::var_os("HOME") {
                PathBuf::from(home).join(stripped)
            } else {
                PathBuf::from(log_dir)
            }
        } else {
            PathBuf::from(log_dir)
        };

        // Create directory if it doesn't exist
        if let Err(e) = std::fs::create_dir_all(&log_dir_path) {
            eprintln!(
                "Failed to create log directory {}: {}",
                log_dir_path.display(),
                e
            );
            std::process::exit(1);
        }

        // Daily files, oldest deleted past `log_max_files`, so a file-logging
        // install has bounded disk use without an external logrotate.
        let file_appender = match RollingFileAppender::builder()
            .rotation(Rotation::DAILY)
            .filename_prefix("solo-pool-rs.log")
            .max_log_files(cfg.log_max_files)
            .build(&log_dir_path)
        {
            Ok(appender) => appender,
            Err(e) => {
                eprintln!(
                    "Failed to open log file in {}: {}",
                    log_dir_path.display(),
                    e
                );
                std::process::exit(1);
            }
        };

        if cfg.json {
            fmt()
                .json()
                .with_env_filter(filter)
                .with_current_span(true)
                .with_writer(file_appender)
                .with_ansi(false)
                .init();
        } else {
            fmt()
                .with_env_filter(filter)
                .with_target(true)
                .with_writer(file_appender)
                .with_ansi(false)
                .init();
        }
    } else if cfg.json {
        fmt()
            .json()
            .with_env_filter(filter)
            .with_current_span(true)
            .with_ansi(false)
            .init();
    } else {
        fmt()
            .with_env_filter(filter)
            .with_target(true)
            .with_ansi(false)
            .init();
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_args, Cli};

    fn parse(args: &[&str]) -> Cli {
        parse_args(args.iter().map(|a| a.to_string()))
    }

    #[test]
    fn arguments_select_the_config_or_an_info_flag() {
        assert_eq!(parse(&[]), Cli::Run("config.toml".into()));
        assert_eq!(parse(&["pool.toml"]), Cli::Run("pool.toml".into()));
        assert_eq!(
            parse(&["--config", "pool.toml"]),
            Cli::Run("pool.toml".into())
        );
        assert_eq!(parse(&["--version"]), Cli::Version);
        assert_eq!(parse(&["-V"]), Cli::Version);
        assert_eq!(parse(&["--help"]), Cli::Help);
        assert_eq!(parse(&["-h"]), Cli::Help);
    }
}
