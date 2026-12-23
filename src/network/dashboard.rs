/// network/dashboard.rs
///
/// Visual HTTP dashboard served on the configured prometheus_addr.
///
/// Routes:
///   GET /            → HTML dashboard (ECharts, auto-refreshes every 10 s)
///   GET /favicon.ico → embedded site icon
///   GET /stats       → JSON snapshot of PoolStats
///   GET /metrics  → Prometheus text (via PrometheusHandle::render)
use crate::{
    mining::engine::TemplateEngine,
    network::device::{DeviceClient, DeviceView, PoolEfficiency},
    settings::RuntimeSettings,
    stats::PoolStats,
};
use axum::{
    extract::{Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::get,
    Json, Router,
};
use charming::{
    component::{Axis, Grid},
    datatype::{CompositeValue, DataPoint},
    element::{
        smoothness::Smoothness, AreaStyle, AxisLabel, AxisType, BoundaryGap, Color, LineStyle,
        SplitLine, Tooltip, Trigger,
    },
    series::Line,
    Chart,
};
use metrics_exporter_prometheus::PrometheusHandle;
use serde::{Deserialize, Serialize};
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};
use tracing::{info, warn};

// ─────────────────────────────────────────────────────────────────────────────
// State
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Clone)]
pub struct DashState {
    pub stats: Arc<PoolStats>,
    pub prometheus: Option<PrometheusHandle>,
    pub settings: Arc<RuntimeSettings>,
    pub engine: Arc<TemplateEngine>,
    pub allow_settings: bool,
    /// Port miners connect to (Stratum). Shown on the Connect page; the host is
    /// derived client-side from the browser's own location.
    pub stratum_port: u16,
    pub sv2_enabled: bool,
    /// Base58check SV2 Noise authority public key (None when SV2 is disabled).
    /// Shown on the Connect page so miners can pin the pool identity.
    pub sv2_authority_pubkey: Option<String>,
    /// Operator-listed hostnames accepted by `check_mutation_origin` beyond
    /// the built-in local set. Lowercased, port stripped.
    pub allowed_hosts: Vec<String>,
    pub devices: Arc<DeviceClient>,
}

// ─────────────────────────────────────────────────────────────────────────────
// Startup
// ─────────────────────────────────────────────────────────────────────────────

// Startup wiring pulls together independently-constructed runtime pieces; a
// parameter bundle would just move the same fields around for no clarity gain.
#[allow(clippy::too_many_arguments)]
pub async fn start(
    addr: &str,
    stats: Arc<PoolStats>,
    prometheus: Option<PrometheusHandle>,
    settings: Arc<RuntimeSettings>,
    engine: Arc<TemplateEngine>,
    allow_settings: bool,
    stratum_listen_addr: &str,
    sv2_enabled: bool,
    sv2_authority_pubkey: Option<String>,
    allowed_hosts: &[String],
) {
    if addr.is_empty() {
        return;
    }

    let socket_addr: SocketAddr = match addr.parse() {
        Ok(a) => a,
        Err(e) => {
            warn!("Invalid dashboard addr '{addr}': {e}");
            return;
        }
    };

    // Just the port — the Connect page builds the URL from the browser's host.
    let stratum_port = stratum_listen_addr
        .rsplit(':')
        .next()
        .and_then(|p| p.parse::<u16>().ok())
        .unwrap_or(0);

    let state = DashState {
        stats,
        prometheus,
        settings,
        engine,
        allow_settings,
        stratum_port,
        sv2_enabled,
        sv2_authority_pubkey,
        allowed_hosts: allowed_hosts
            .iter()
            .filter_map(|h| authority_host(h))
            .collect(),
        devices: Arc::default(),
    };
    let app = Router::new()
        .route("/", get(dashboard_html))
        .route("/favicon.ico", get(favicon))
        .route("/logo-dark.svg", get(logo_dark))
        .route("/logo-light.svg", get(logo_light))
        .route("/stats", get(stats_json))
        .route("/history", get(history_json))
        .route("/chart", get(chart_json))
        .route("/api/settings", get(settings_get).post(settings_post))
        .route(
            "/api/reset-best-hashrate",
            axum::routing::post(reset_best_hashrate_post),
        )
        .route("/api/info", get(info_get))
        .route("/api/worker-device", get(worker_device_get))
        .route("/api/efficiency", get(efficiency_get))
        .route("/metrics", get(metrics_text))
        .with_state(state);

    match tokio::net::TcpListener::bind(socket_addr).await {
        Ok(listener) => {
            info!("Dashboard at http://{addr}/  metrics at http://{addr}/metrics");
            tokio::spawn(async move {
                axum::serve(listener, app).await.ok();
            });
        }
        Err(e) => warn!("Failed to bind dashboard on {addr}: {e}"),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Route handlers
// ─────────────────────────────────────────────────────────────────────────────

/// Content-Security-Policy for the dashboard page.
///
/// The page is the only thing on this origin that can call the mutating
/// routes from a browser, so what it may load is what an attacker would
/// need to control. Scripts come from this origin or jsDelivr (and the
/// ECharts tag also pins its hash with `integrity`); XHR goes to this origin
/// or CoinGecko for the market card; nothing may frame the page. Inline
/// script and style stay allowed because the page is one embedded file with
/// inline handlers and styles.
const DASHBOARD_CSP: &str = "default-src 'self'; \
    script-src 'self' 'unsafe-inline' https://cdn.jsdelivr.net; \
    style-src 'self' 'unsafe-inline'; \
    img-src 'self' data:; \
    connect-src 'self' https://api.coingecko.com; \
    font-src 'self'; \
    object-src 'none'; \
    base-uri 'self'; \
    form-action 'self'; \
    frame-ancestors 'none'";

async fn dashboard_html() -> impl IntoResponse {
    (
        [(header::CONTENT_SECURITY_POLICY, DASHBOARD_CSP)],
        Html(DASHBOARD_HTML),
    )
}

async fn favicon() -> impl IntoResponse {
    (
        [(axum::http::header::CONTENT_TYPE, "image/x-icon")],
        include_bytes!("favicon.ico").as_slice(),
    )
}

async fn logo_dark() -> impl IntoResponse {
    (
        [(axum::http::header::CONTENT_TYPE, "image/svg+xml")],
        LOGO_DARK_SVG,
    )
}

async fn logo_light() -> impl IntoResponse {
    (
        [(axum::http::header::CONTENT_TYPE, "image/svg+xml")],
        LOGO_LIGHT_SVG,
    )
}

// Brand mark: a Bitcoin "block" (isometric cube) crossed by a miner's pickaxe.
// Two theme-tuned variants — the orange block is shared, only the badge tile and
// the steel of the pickaxe change so the mark reads on each theme's rail.
//   carbon: dark tile, light-steel pick.  light: porcelain tile, slate pick.
const LOGO_DARK_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64" role="img" aria-label="solo-pool-rs">
<rect x="3" y="3" width="58" height="58" rx="13" fill="#1a1a1f" stroke="#232328" stroke-width="1.5"/>
<polygon points="32,29 48,37.5 32,46 16,37.5" fill="#f7931a"/>
<polygon points="16,37.5 32,46 32,58 16,49.5" fill="#b8650a"/>
<polygon points="32,46 48,37.5 48,49.5 32,58" fill="#d97b10"/>
<path d="M33 19 L31 42" fill="none" stroke="#9aa0ac" stroke-width="5.5" stroke-linecap="round"/>
<path d="M13 30 Q20 17 33 16 Q47 17 55 30 Q47 23 33 23 Q20 23 13 30 Z" fill="#cdd2db"/>
</svg>"##;

const LOGO_LIGHT_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64" role="img" aria-label="solo-pool-rs">
<rect x="3" y="3" width="58" height="58" rx="13" fill="#f4f4f5" stroke="#e4e4e7" stroke-width="1.5"/>
<polygon points="32,29 48,37.5 32,46 16,37.5" fill="#f7931a"/>
<polygon points="16,37.5 32,46 32,58 16,49.5" fill="#b8650a"/>
<polygon points="32,46 48,37.5 48,49.5 32,58" fill="#d97b10"/>
<path d="M33 19 L31 42" fill="none" stroke="#3f4651" stroke-width="5.5" stroke-linecap="round"/>
<path d="M13 30 Q20 17 33 16 Q47 17 55 30 Q47 23 33 23 Q20 23 13 30 Z" fill="#555b66"/>
</svg>"##;

async fn stats_json(State(state): State<DashState>) -> Json<crate::stats::StatsSnapshot> {
    let mut snap = state.stats.snapshot();
    // Template version comes from the engine, not PoolStats, so it is live
    // even with no miners connected.
    if let Some(job) = state.engine.current_job().await {
        snap.template_version = job.version;
    }
    let health = state.engine.template_health();
    snap.template_age_secs = health.age_secs;
    snap.template_error = health.error;
    snap.template_policy = state.engine.policy_snapshot();
    Json(snap)
}

/// Static-ish pool info for the Connect page: how to point a miner here, plus
/// build/network/payout context. The host is added client-side from the URL.
#[derive(Serialize)]
struct InfoView {
    version: &'static str,
    stratum_port: u16,
    sv2_enabled: bool,
    /// SV2 Noise authority public key (base58check) for identity pinning;
    /// null when SV2 is disabled.
    sv2_authority_pubkey: Option<String>,
    network: String,
    coinbase_address: String,
}

async fn info_get(State(state): State<DashState>) -> Json<InfoView> {
    Json(InfoView {
        version: env!("CARGO_PKG_VERSION"),
        stratum_port: state.stratum_port,
        sv2_enabled: state.sv2_enabled,
        sv2_authority_pubkey: state.sv2_authority_pubkey.clone(),
        network: state.settings.network().to_string(),
        coinbase_address: state.settings.coinbase_address(),
    })
}

#[derive(Deserialize)]
struct WorkerDeviceParams {
    worker: String,
}

#[derive(Serialize)]
struct WorkerDeviceView {
    /// One entry per address the worker is connected from; empty when it is
    /// offline.
    devices: Vec<DeviceView>,
}

/// What a worker's own device reports, asked for when its row is opened.
async fn worker_device_get(
    State(state): State<DashState>,
    Query(params): Query<WorkerDeviceParams>,
) -> Json<WorkerDeviceView> {
    let addresses = state.stats.worker_addresses(&params.worker);
    Json(WorkerDeviceView {
        devices: state.devices.query(addresses).await,
    })
}

/// Pool-wide power over hashrate, asked for by an open dashboard.
async fn efficiency_get(State(state): State<DashState>) -> Json<PoolEfficiency> {
    let addresses = state.stats.connected_addresses();
    Json(state.devices.efficiency(addresses).await)
}

async fn metrics_text(State(state): State<DashState>) -> Response {
    match &state.prometheus {
        Some(handle) => {
            let body = handle.render();
            (
                [(
                    axum::http::header::CONTENT_TYPE,
                    "text/plain; version=0.0.4",
                )],
                body,
            )
                .into_response()
        }
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            "Prometheus metrics not enabled",
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
struct HistoryParams {
    since: Option<u64>,
}

#[derive(Serialize)]
struct HistoryPoint {
    ts: u64,
    hps: f64,
}

async fn history_json(
    State(state): State<DashState>,
    Query(params): Query<HistoryParams>,
) -> Json<Vec<HistoryPoint>> {
    let since = params.since.unwrap_or(0);
    let points = state
        .stats
        .get_hashrate_history(since)
        .into_iter()
        .map(|(ts, hps)| HistoryPoint { ts, hps })
        .collect();
    Json(points)
}

// ── Runtime settings (payout address / network) ──────────────────────────────

#[derive(Serialize)]
struct SettingsView {
    coinbase_address: String,
    /// Node-derived network ("mainnet" | "testnet" | "signet" | "regtest").
    network: String,
    /// Whether the address validates against the node's network. Mining is
    /// paused while false.
    address_valid: bool,
    /// Whether a stats DB backs the settings (changes survive restarts).
    persisted: bool,
    /// Whether changes are allowed ([metrics] allow_runtime_settings).
    editable: bool,
    /// Why an address saved from the dashboard could not be read at boot. The
    /// pool then pays the config.toml address; null once that is settled.
    saved_address_error: Option<String>,
}

async fn settings_get(State(state): State<DashState>) -> Json<SettingsView> {
    Json(SettingsView {
        coinbase_address: state.settings.coinbase_address(),
        network: state.settings.network().to_string(),
        address_valid: state.settings.address_valid(),
        persisted: state.stats.has_store(),
        editable: state.allow_settings,
        saved_address_error: state.settings.saved_address_error(),
    })
}

#[derive(Deserialize)]
struct SettingsUpdate {
    coinbase_address: String,
}

// ── Request-origin guard for mutating routes ─────────────────────────────────
//
// The dashboard is deliberately unauthenticated on the LAN, so the only thing
// standing between a browser and `POST /api/settings` is the browser's own
// same-origin policy. DNS rebinding gets around that: a page the operator opens
// at attacker.example points that name at the pool's LAN address after the page
// has loaded, and from then on the page's own fetches land here carrying
// `Host: attacker.example`. Refusing any Host that a public resolver could have
// produced closes that hole. Names that cannot come out of public DNS (IP
// literals, `localhost`, single labels, the reserved local suffixes) are
// accepted as-is; anything else must be listed in `[metrics] allowed_hosts`.
//
// The Origin check handles the other browser-side vector. A form POST from a
// foreign page carries `Origin: http://attacker.example` with the pool's real
// Host, so requiring the two authorities to agree refuses it while leaving
// curl and the dashboard's own fetches (same origin, or no Origin at all)
// untouched.

/// Domain suffixes that public DNS does not resolve, so a Host ending in one
/// cannot have been rebound from outside the LAN. `.localhost`, `.local`,
/// `.home.arpa` and `.internal` are formally reserved (RFC 6761, RFC 6762,
/// RFC 8375, ICANN 2024). `.lan`, `.home`, `.intranet` and `.private` are not
/// reserved, only undelegated in the public root (RFC 6762 appendix G lists
/// them as common private-use names); accepting them is a judgement call for
/// this threat model.
const LOCAL_SUFFIXES: &[&str] = &[
    ".localhost",
    ".local",
    ".lan",
    ".home",
    ".home.arpa",
    ".internal",
    ".intranet",
    ".private",
];

/// Hostname part of an HTTP authority (`host[:port]`), lowercased, with any
/// IPv6 brackets and trailing dot removed. `None` for an empty host.
fn authority_host(authority: &str) -> Option<String> {
    let authority = authority.trim();
    let host = if let Some(rest) = authority.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        // A bare IPv6 literal has several colons; only a single one is a port.
        match authority.rsplit_once(':') {
            Some((h, port)) if !h.contains(':') && port.chars().all(|c| c.is_ascii_digit()) => h,
            _ => authority,
        }
    };
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

/// Whether a hostname can only have come from the local network rather than a
/// public resolver.
fn is_local_host(host: &str) -> bool {
    host.parse::<IpAddr>().is_ok()
        || host == "localhost"
        || !host.contains('.')
        || LOCAL_SUFFIXES.iter().any(|suf| host.ends_with(suf))
}

/// Refuse a mutating request whose `Host` could be a rebound public name or
/// whose `Origin` names a different site. `Err` carries the message returned
/// to the client.
fn check_mutation_origin(headers: &HeaderMap, allowed_hosts: &[String]) -> Result<(), String> {
    let host_hdr = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .ok_or_else(|| "missing Host header".to_string())?;
    let host = authority_host(host_hdr).ok_or_else(|| "empty Host header".to_string())?;

    if !is_local_host(&host) && !allowed_hosts.contains(&host) {
        return Err(format!(
            "Host '{host}' is not a local name; to change settings from this address \
             add it to [metrics] allowed_hosts"
        ));
    }

    if let Some(origin) = headers.get(header::ORIGIN) {
        let origin = origin
            .to_str()
            .map_err(|_| "unreadable Origin header".to_string())?;
        let origin_authority = origin
            .split_once("://")
            .map(|(_, rest)| rest.split('/').next().unwrap_or(""))
            .unwrap_or("");
        if origin == "null" || !origin_authority.eq_ignore_ascii_case(host_hdr.trim()) {
            return Err(format!(
                "cross-origin request refused (Origin '{origin}' does not match Host '{}')",
                host_hdr.trim()
            ));
        }
    }
    Ok(())
}

fn forbidden(error: String) -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(serde_json::json!({ "error": error })),
    )
        .into_response()
}

/// Clear the all-time best-hashrate watermark.
///
/// Gated behind `allow_runtime_settings` like every other mutating route. Exists
/// because the watermark is a monotonic maximum: a value recorded from a faulty
/// estimate can never be reached again by an honest measurement, so without an
/// explicit reset the dashboard would show an unreachable all-time figure for
/// the life of the database.
async fn reset_best_hashrate_post(State(state): State<DashState>, headers: HeaderMap) -> Response {
    if !state.allow_settings {
        return forbidden(
            "runtime settings are disabled ([metrics] allow_runtime_settings = false)".into(),
        );
    }
    if let Err(e) = check_mutation_origin(&headers, &state.allowed_hosts) {
        warn!(error = %e, "Refused POST /api/reset-best-hashrate");
        return forbidden(e);
    }

    state.stats.reset_best_hashrate();
    Json(serde_json::json!({ "ok": true, "best_hashrate_hps": 0.0 })).into_response()
}

async fn settings_post(
    State(state): State<DashState>,
    headers: HeaderMap,
    Json(req): Json<SettingsUpdate>,
) -> Response {
    if !state.allow_settings {
        return forbidden(
            "runtime settings are disabled ([metrics] allow_runtime_settings = false)".into(),
        );
    }
    if let Err(e) = check_mutation_origin(&headers, &state.allowed_hosts) {
        warn!(error = %e, "Refused POST /api/settings");
        return forbidden(e);
    }

    let address = req.coinbase_address.trim();
    if let Err(e) = state.settings.update(address) {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({ "error": e })),
        )
            .into_response();
    }

    let persisted = state.stats.save_setting("coinbase_address", address);

    info!(
        address = %address,
        network = %state.settings.network(),
        persisted,
        "Payout address changed via dashboard — broadcasting clean job"
    );

    // New clean job so connected miners switch to the new payout immediately.
    state.engine.force_refresh().await;

    Json(serde_json::json!({ "ok": true, "persisted": persisted })).into_response()
}

#[derive(Deserialize)]
struct ChartParams {
    window: Option<String>,
}

/// Two hashrate samples further apart than this had no pool running between
/// them (the recorder writes every ten minutes). The chart breaks the line
/// there instead of drawing a slope that never happened. Generous enough
/// that one late tick under load does not read as an outage.
const CHART_GAP_SECS: u64 = 25 * 60;

/// Insert a null sample midway across every gap wider than `max_gap_secs`.
/// ECharts leaves `connectNulls` off by default, so the line and its area
/// fill break at the null: a restart or a machine that was off shows as
/// missing data, distinct from a recorded zero (pool up, no miners).
fn with_gaps(history: Vec<(u64, f64)>, max_gap_secs: u64) -> Vec<(u64, Option<f64>)> {
    let mut out = Vec::with_capacity(history.len());
    for (ts, hps) in history {
        if let Some(&(prev_ts, _)) = out.last() {
            let prev_ts: u64 = prev_ts;
            if ts.saturating_sub(prev_ts) > max_gap_secs {
                out.push((prev_ts + (ts - prev_ts) / 2, None));
            }
        }
        out.push((ts, Some(hps)));
    }
    out
}

// Chart colors here are placeholders: the dashboard JS re-skins every color
// (line, area, axes, grid, tooltip) from the active theme's CSS variables in
// loadChart(), so the light/dark toggle restyles the chart without a server
// round-trip carrying theme state.
async fn chart_json(
    State(state): State<DashState>,
    Query(params): Query<ChartParams>,
) -> impl IntoResponse {
    let window = params.window.as_deref().unwrap_or("36h");
    let window_secs: u64 = match window {
        "36h" => 36 * 3600,
        "1w" => 7 * 24 * 3600,
        "1m" => 30 * 24 * 3600,
        "6m" => 6 * 30 * 24 * 3600,
        _ => 0,
    };

    let since = if window_secs > 0 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs().saturating_sub(window_secs))
            .unwrap_or(0)
    } else {
        0
    };

    let mut history = state.stats.get_hashrate_history(since);

    // Append current live value as the trailing edge of the chart.
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let live_10m: f64 = state.stats.snapshot().total_hashrate_10m;
    history.push((now_ms, live_10m));

    let data: Vec<DataPoint> = with_gaps(history, CHART_GAP_SECS)
        .into_iter()
        .map(|(ts, hps)| {
            DataPoint::from(CompositeValue::from(vec![
                CompositeValue::from(ts as i64 * 1000),
                CompositeValue::from(hps),
            ]))
        })
        .collect();

    let chart = Chart::new()
        .background_color(Color::Value("transparent".to_string()))
        .tooltip(Tooltip::new().trigger(Trigger::Axis))
        .grid(
            Grid::new()
                .left(CompositeValue::from("60px"))
                .right(CompositeValue::from("20px"))
                .top(CompositeValue::from("10px"))
                .bottom(CompositeValue::from("30px"))
                .contain_label(true),
        )
        .x_axis(
            Axis::new()
                .type_(AxisType::Time)
                .boundary_gap(BoundaryGap::CategoryAxis(false))
                .split_line(SplitLine::new().line_style(LineStyle::new()))
                .axis_label(AxisLabel::new().font_size(10.0)),
        )
        .y_axis(
            Axis::new()
                .type_(AxisType::Value)
                .min(CompositeValue::from(0))
                .split_line(SplitLine::new().line_style(LineStyle::new()))
                .axis_label(AxisLabel::new().font_size(10.0)),
        )
        .series(
            Line::new()
                .data(data)
                .show_symbol(false)
                .smooth(Smoothness::from(0.35f64))
                .line_style(LineStyle::new().width(1.5))
                .area_style(AreaStyle::new()),
        );

    let body = serde_json::to_string(&chart).unwrap_or_else(|_| "{}".to_string());
    (
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        body,
    )
}

// ─────────────────────────────────────────────────────────────────────────────
// Dashboard HTML
// ─────────────────────────────────────────────────────────────────────────────

// Console layout: fixed left rail (nav + status) with the content in sections.
// Two themes via CSS custom properties on <html data-theme="...">:
//   carbon (default dark) — near-black neutrals, single amber accent
//   light                 — porcelain/Swiss, single cobalt accent
// The choice persists in localStorage and seeds from prefers-color-scheme.
//
// The build version is baked into the rail footer at compile time from
// CARGO_PKG_VERSION (sourced from Cargo.toml), so it can never drift from the
// crate version. `concat!` keeps the whole page a single `&'static str`.
const DASHBOARD_HTML: &str = concat!(
    r##"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="UTF-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0">
<link rel="icon" href="/favicon.ico" type="image/x-icon">
<title>solo-pool-rs</title>
<script src="https://cdn.jsdelivr.net/npm/echarts@5.5.1/dist/echarts.min.js" integrity="sha384-Mx5lkUEQPM1pOJCwFtUICyX45KNojXbkWdYhkKUKsbv391mavbfoAmONbzkgYPzR" crossorigin="anonymous"></script>
<style>
:root {
  --bg: #0a0a0b;
  --surface: #131316;
  --surface2: #1a1a1f;
  --border: #232328;
  --text: #ededef;
  --muted: #8b8b93;
  --accent: #f7931a;
  --ok: #3ecf8e;
  --warn: #e3b341;
  --bad: #f0564a;
  --grid: rgba(255,255,255,0.06);
  --track: rgba(255,255,255,0.08);
}
:root[data-theme="light"] {
  --bg: #fafafa;
  --surface: #ffffff;
  --surface2: #f4f4f5;
  --border: #e4e4e7;
  --text: #111113;
  --muted: #71717a;
  --accent: #2456e6;
  --ok: #16a34a;
  --warn: #ca8a04;
  --bad: #dc2626;
  --grid: rgba(0,0,0,0.07);
  --track: rgba(0,0,0,0.08);
}
* { box-sizing: border-box; margin: 0; padding: 0; }
html { scroll-behavior: smooth; }
body {
  background: var(--bg); color: var(--text); min-height: 100vh;
  font-family: 'Inter', ui-sans-serif, system-ui, -apple-system, 'Segoe UI', sans-serif;
  font-size: 15px;
}
.shell { display: flex; flex-direction: column; min-height: 100vh; }
html { scroll-padding-top: 4rem; }

/* ── Top bar: menu button, brand, and the warning pills, which stay in view
   whether the rail is open, collapsed, or a closed phone drawer. ── */
.topbar {
  position: sticky; top: 0; z-index: 20; height: 3.25rem;
  display: flex; align-items: center; gap: 0.75rem; padding: 0 1rem;
  background: var(--surface); border-bottom: 1px solid var(--border);
}
.brand { display: flex; align-items: center; gap: 0.5rem; min-width: 0; }
.brand img.mark { height: 1.9rem; width: auto; border-radius: 5px; display: block; }
.brand .name { font-weight: 700; font-size: 0.92rem; letter-spacing: -0.02em; white-space: nowrap; }
.topbar-alerts {
  margin-left: auto; display: flex; flex-wrap: wrap; justify-content: flex-end;
  gap: 0.4rem; min-width: 0;
}
/* Icons: one inline sprite, drawn for this page (no icon font or CDN, which
   the CSP would block anyway). Stroke-only, so they take the text colour. */
.sprite { position: absolute; width: 0; height: 0; overflow: hidden; }
.ico {
  width: 1.15rem; height: 1.15rem; flex: none; fill: none; stroke: currentColor;
  stroke-width: 1.8; stroke-linecap: round; stroke-linejoin: round;
}
#nav-burger, #rail-toggle {
  flex: none; cursor: pointer; color: var(--muted);
  background: none; border: 1px solid var(--border); border-radius: 5px;
  width: 2.2rem; height: 2.2rem; display: grid; place-items: center;
}
#nav-burger:hover, #rail-toggle:hover { color: var(--text); border-color: var(--muted); }
#nav-burger:focus-visible, #rail-toggle:focus-visible { outline: 2px solid var(--accent); outline-offset: 2px; }
/* The top-bar button only opens the phone drawer; on a desktop the rail
   carries its own collapse button above the menu. */
#nav-burger { display: none; }
#rail-toggle { margin-left: 0.25rem; margin-bottom: -0.6rem; }

.frame { display: flex; flex: 1; min-height: 0; }

/* ── Left rail ── */
.rail {
  width: 208px; flex: none; position: sticky; top: 3.25rem; height: calc(100vh - 3.25rem);
  display: flex; flex-direction: column; gap: 1.4rem;
  padding: 1.2rem 0.85rem; background: var(--surface);
  border-right: 1px solid var(--border); overflow-y: auto;
}
/* Desktop: the collapse button shrinks the rail to its icons; names show as
   tooltips, and the foot keeps the theme toggle and the two status LEDs. */
.shell.rail-collapsed .rail { width: 3.6rem; padding-inline: 0.45rem; align-items: center; }
.shell.rail-collapsed .lbl, .shell.rail-collapsed .foot-full { display: none; }
.shell.rail-collapsed #rail-toggle { margin-left: 0; }
.shell.rail-collapsed nav { width: 100%; }
.shell.rail-collapsed nav a, .shell.rail-collapsed nav .nav-btn { justify-content: center; padding-inline: 0; }
.shell.rail-collapsed .rail-foot { padding: 0; align-items: center; }
.shell.rail-collapsed #theme-toggle { padding: 0.35rem; }
.shell.rail-collapsed .rail-led { margin-right: 0; }
nav { display: flex; flex-direction: column; gap: 2px; }
nav a, nav .nav-btn {
  display: flex; align-items: center; gap: 0.6rem;
  color: var(--muted); text-decoration: none; font-size: 0.8rem; font-weight: 500;
  padding: 0.42rem 0.6rem; border-radius: 5px; border-left: 2px solid transparent;
  font-family: inherit; text-align: left; background: none; border-top: none;
  border-right: none; border-bottom: none; cursor: pointer; width: 100%;
}
nav a:hover, nav .nav-btn:hover { color: var(--text); background: var(--surface2); }
nav a.active { color: var(--text); background: var(--surface2); border-left-color: var(--accent); }
.rail-foot {
  margin-top: auto; display: flex; flex-direction: column; gap: 0.5rem;
  font-size: 0.7rem; color: var(--muted); padding: 0 0.6rem;
  font-variant-numeric: tabular-nums;
}
#theme-toggle {
  display: inline-flex; align-items: center; gap: 0.4rem;
  align-self: flex-start; cursor: pointer; font: inherit; color: var(--muted);
  background: none; border: 1px solid var(--border); border-radius: 5px;
  padding: 0.3rem 0.6rem;
}
#theme-toggle:hover { color: var(--text); border-color: var(--muted); }
.rail-led { margin-right: 0.4rem; }
.rail-foot a { color: var(--muted); text-decoration: none; }
.rail-foot a:hover { color: var(--text); }

/* ── Main column ── */
main { flex: 1; min-width: 0; max-width: 1240px; padding: 1.7rem 2.1rem 2.5rem; }
section { margin-bottom: 2.4rem; scroll-margin-top: 1.2rem; }
.sec-title {
  font-size: 0.66rem; font-weight: 600; text-transform: uppercase;
  letter-spacing: 0.13em; color: var(--muted); margin-bottom: 0.9rem;
}

/* ── Hero ── */
.hero {
  display: flex; flex-wrap: wrap; gap: 1.6rem 2.4rem; align-items: stretch;
  background: var(--surface); border: 1px solid var(--border); border-radius: 8px;
  padding: 1.4rem 1.7rem; margin-bottom: 1.4rem;
}
.hero .label, .kpi .label {
  font-size: 0.62rem; font-weight: 600; text-transform: uppercase;
  letter-spacing: 0.11em; color: var(--muted); margin-bottom: 0.4rem;
}
.hero-value {
  font-size: 3.1rem; font-weight: 740; line-height: 1.04; letter-spacing: -0.045em;
  color: var(--accent); font-variant-numeric: tabular-nums;
}
.hero-sub { display: flex; gap: 1.2rem; margin-top: 0.5rem; font-size: 0.76rem; color: var(--muted); font-variant-numeric: tabular-nums; }
.hero-side {
  margin-left: auto; display: flex; flex-direction: column; justify-content: center;
  gap: 0.32rem; padding-left: 2.2rem; border-left: 1px solid var(--border);
  font-size: 0.78rem; font-variant-numeric: tabular-nums;
}
.hero-side .label { margin-bottom: 0.2rem; }
/* The Powerball line links to the odds explainer in the docs. */
.hero-side a { color: var(--muted); text-decoration: none; }
.hero-side a:hover { text-decoration: underline; }

/* ── Round footnote: full-width line under the hero row ── */
.round-note { flex-basis: 100%; padding-top: 1.1rem; border-top: 1px solid var(--border); display: flex; justify-content: space-between; gap: 1rem; flex-wrap: wrap; font-size: 0.72rem; color: var(--muted); font-variant-numeric: tabular-nums; }

/* ── KPI strip ── */
.kpis {
  display: grid; grid-template-columns: repeat(auto-fit, minmax(150px, 1fr));
  gap: 1.1rem 1rem; margin-bottom: 1.4rem;
}
.kpi { border-left: 1px solid var(--border); padding-left: 0.9rem; min-width: 0; }
.kpi .val { font-size: 1.06rem; font-weight: 650; letter-spacing: -0.01em; font-variant-numeric: tabular-nums; }
/* Honest empty state ("None yet", a zero count): present but not shouting. */
.kpi .val.muted { color: var(--muted); font-weight: 500; }
.kpi .sub { font-size: 0.72rem; color: var(--muted); margin-top: 0.15rem; font-variant-numeric: tabular-nums; }
.kpi .sub.trunc { overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
/* A sub line that links to its FAQ answer (the Rejects card's miner line). */
.kpi a.sub { display: block; text-decoration: none; }
.kpi a.sub[hidden] { display: none; }
.kpi a.sub:hover { text-decoration: underline; }
.ok  { color: var(--ok); }
.warn { color: var(--warn); }
.bad { color: var(--bad); }
.accent { color: var(--accent); }

/* ── Panels / chart / table ── */
.panel { background: var(--surface); border: 1px solid var(--border); border-radius: 8px; padding: 1.15rem 1.3rem; }
/* A too-wide table scrolls inside its panel instead of stretching the page
   (which pushed every other card off-balance on narrow screens). */
#workers .panel { overflow-x: auto; container-type: inline-size; }
.panel-head { display: flex; justify-content: space-between; align-items: center; margin-bottom: 0.7rem; }
.panel-controls { display: flex; align-items: center; gap: 0.7rem; }
#chart-toggle {
  cursor: pointer; font: inherit; font-size: 0.72rem; color: var(--muted);
  background: none; border: 1px solid var(--border); border-radius: 5px;
  padding: 0.22rem 0.45rem;
}
#chart-toggle:hover { color: var(--text); border-color: var(--muted); }
.panel-title { font-size: 0.66rem; font-weight: 600; text-transform: uppercase; letter-spacing: 0.13em; color: var(--muted); }
#timeframe-select {
  font: inherit; font-size: 0.72rem; color: var(--text); background: var(--surface2);
  border: 1px solid var(--border); border-radius: 5px; padding: 0.22rem 0.45rem;
}
#hashrate-chart { height: 260px; width: 100%; }
table { width: 100%; border-collapse: collapse; font-size: 0.84rem; font-variant-numeric: tabular-nums; }
th {
  text-align: left; color: var(--muted); font-weight: 500; padding: 0.34rem 0.55rem;
  border-bottom: 1px solid var(--border); font-size: 0.66rem;
  text-transform: uppercase; letter-spacing: 0.09em; white-space: nowrap;
}
td { padding: 0.5rem 0.55rem; border-bottom: 1px solid var(--grid); white-space: nowrap; }
tr:last-child td { border-bottom: none; }
.empty-row { color: var(--muted); text-align: center; padding: 1.2rem; font-size: 0.84rem; }
/* Worker status LED — green when online, grey when offline. */
.led { width: 9px; height: 9px; border-radius: 50%; display: inline-block; vertical-align: middle; }
.led-on { background: var(--ok); box-shadow: 0 0 5px var(--ok); }
.led-warn { background: var(--warn); box-shadow: 0 0 5px var(--warn); }
.led-bad { background: var(--bad); box-shadow: 0 0 5px var(--bad); }
.led-off { background: var(--muted); opacity: 0.45; }
.led-sm { width: 7px; height: 7px; margin-right: 0.3rem; }
.col-led { text-align: center; }
/* A worker's name opens a panel with what the device itself reports. */
.worker-btn {
  font: inherit; color: inherit; background: none; border: none; padding: 0; cursor: pointer;
}
.worker-btn::before {
  content: '\25B8'; display: inline-block; width: 1em; color: var(--muted);
  transition: transform 0.2s;
}
.worker-btn[aria-expanded="true"]::before { transform: rotate(90deg) translateX(-1px); }
.worker-btn:hover, .worker-btn:hover::before { color: var(--accent); }
tr.device-row > td { padding: 0; white-space: normal; }
.device-slide { display: grid; grid-template-rows: 0fr; transition: grid-template-rows 0.22s ease-out; }
.device-slide.open { grid-template-rows: 1fr; }
/* As wide as what is visible, not as the table, and in view when it scrolls. */
.device-clip { overflow: hidden; min-height: 0; justify-self: start; position: sticky; left: 0; width: 100cqw; max-width: 100%; }
.device {
  margin: 0.55rem; padding: 0.75rem 0.9rem; background: var(--surface2);
  border: 1px solid var(--border); border-radius: 6px;
}
.device-head { display: flex; flex-wrap: wrap; gap: 0.2rem 0.9rem; color: var(--muted); font-size: 0.76rem; }
.device-head strong { color: var(--text); font-weight: 600; }
.device-head a { color: var(--accent); margin-left: auto; }
.device-vals { display: flex; flex-wrap: wrap; gap: 0.6rem 1.6rem; margin: 0.6rem 0 0; }
.device-vals dt { font-size: 0.62rem; text-transform: uppercase; letter-spacing: 0.09em; color: var(--muted); }
.device-vals dd { margin: 0.1rem 0 0; }
.device-msg { margin: 0; color: var(--muted); font-size: 0.8rem; }
@media (prefers-reduced-motion: reduce) {
  .device-slide, .worker-btn::before { transition: none; }
}
/* Reject-health tag beside a worker's reject count: amber/red while the worker
   is misbehaving, muted once it has recovered. */
.rj-tag {
  display: inline-block; margin-left: 0.45rem; padding: 0.02rem 0.35rem;
  font-size: 0.68rem; border: 1px solid currentColor; border-radius: 4px;
}
.rj-tag.recovered { color: var(--muted); border-color: var(--border); }
/* New chain tip: pulse the number itself in the accent color (two beats),
   matching the other highlighted values instead of flashing the background. */
@keyframes blockPulse {
  0%   { color: var(--text);   transform: scale(1); }
  15%  { color: var(--accent); transform: scale(1.14); }
  40%  { color: var(--accent); transform: scale(1); }
  55%  { color: var(--accent); transform: scale(1.08); }
  75%  { color: var(--accent); transform: scale(1); }
  100% { color: var(--text);   transform: scale(1); }
}
#v-height.block-new { animation: blockPulse 1.6s ease-in-out; transform-origin: left center; }

/* BTC price tick: pulse just the price digits green/red by direction. */
@keyframes pricePulse { 0% { color: var(--pulse); } 70% { color: var(--pulse); } 100% { color: inherit; } }
#v-btc-price-num.price-up   { --pulse: var(--ok);  animation: pricePulse 1.4s ease-out; }
#v-btc-price-num.price-down { --pulse: var(--bad); animation: pricePulse 1.4s ease-out; }
#pair-select {
  font: inherit; font-size: 0.62rem; color: var(--muted); text-transform: none;
  letter-spacing: normal; background: var(--surface2);
  border: 1px solid var(--border); border-radius: 4px; padding: 0.08rem 0.25rem;
}
/* .kpi .sub sets the muted color at higher specificity; win it back for the
   24h change line. */
.kpi .sub.ok  { color: var(--ok); }
.kpi .sub.warn { color: var(--warn); }
.kpi .sub.bad { color: var(--bad); }

/* ── Settings form / network badge ── */
#net-badge {
  font-size: 0.58rem; font-weight: 700; text-transform: uppercase; letter-spacing: 0.1em;
  color: var(--accent); border: 1px solid var(--accent); border-radius: 4px;
  padding: 0.1rem 0.35rem; margin-left: 0.5rem; align-self: center;
}
.field { margin-bottom: 0.95rem; }
.field label {
  display: block; font-size: 0.62rem; font-weight: 600; text-transform: uppercase;
  letter-spacing: 0.11em; color: var(--muted); margin-bottom: 0.35rem;
}
.field input, .field select {
  font: inherit; font-size: 0.85rem; color: var(--text); background: var(--surface2);
  border: 1px solid var(--border); border-radius: 5px; padding: 0.45rem 0.6rem;
  width: 100%; max-width: 520px; font-variant-numeric: tabular-nums;
}
.field input:focus, .field select:focus { outline: none; border-color: var(--accent); }
#settings-save {
  font: inherit; font-size: 0.8rem; font-weight: 600; cursor: pointer;
  color: var(--bg); background: var(--accent); border: none; border-radius: 5px;
  padding: 0.45rem 1.1rem;
}
#settings-save:disabled { opacity: 0.45; cursor: not-allowed; }
#settings-msg { font-size: 0.76rem; margin-left: 0.8rem; }
.settings-note { font-size: 0.72rem; color: var(--muted); margin-top: 0.9rem; line-height: 1.5; }
.paused-banner {
  margin-top: 0.9rem; padding: 0.6rem 0.8rem; font-size: 0.78rem; font-weight: 600;
  color: var(--bad); border: 1px solid var(--bad); border-radius: 5px;
}

/* ── Settings / Connect modals ── */
#settings-modal, #connect-modal {
  /* Pin to the viewport center — the UA default doesn't reliably vertically
     center a modal <dialog> across browsers. */
  position: fixed; top: 50%; left: 50%; transform: translate(-50%, -50%); margin: 0;
  width: min(640px, calc(100vw - 2rem)); max-height: calc(100vh - 2rem); overflow: auto;
  border: 1px solid var(--border);
  border-radius: 10px; background: var(--surface); color: var(--text);
  padding: 1.3rem 1.5rem; box-shadow: 0 24px 60px rgba(0,0,0,0.45);
}
#settings-modal::backdrop, #connect-modal::backdrop { background: rgba(0,0,0,0.55); backdrop-filter: blur(2px); }
.copy-btn {
  font: inherit; font-size: 0.8rem; font-weight: 600; cursor: pointer; flex: none;
  color: var(--bg); background: var(--accent); border: none; border-radius: 5px; padding: 0 0.9rem;
}
.connect-ro {
  font-size: 0.85rem; font-variant-numeric: tabular-nums; word-break: break-all;
  background: var(--surface2); border: 1px solid var(--border); border-radius: 5px; padding: 0.45rem 0.6rem;
}
.connect-hints { list-style: none; display: flex; flex-direction: column; gap: 0.5rem; font-size: 0.78rem; color: var(--muted); line-height: 1.5; }
.connect-hints code { background: var(--surface2); padding: 0.05rem 0.3rem; border-radius: 4px; }
.modal-head { display: flex; justify-content: space-between; align-items: center; margin-bottom: 1rem; }
.modal-x {
  font: inherit; font-size: 1.3rem; line-height: 1; cursor: pointer; color: var(--muted);
  background: none; border: none; padding: 0 0.2rem;
}
.modal-x:hover { color: var(--text); }
.modal-actions { display: flex; align-items: center; margin-top: 0.4rem; }

/* Top-bar "mining paused" pill: keeps the safety state visible while Settings
   lives in a modal. */
#paused-pill, #address-pill {
  display: none; align-items: center; gap: 0.35rem; cursor: pointer;
  font-size: 0.66rem; font-weight: 700; text-transform: uppercase; letter-spacing: 0.06em;
  color: var(--bad); border: 1px solid var(--bad); border-radius: 5px;
  padding: 0.3rem 0.5rem; background: none; font-family: inherit; text-align: left;
}
#paused-pill.show, #address-pill.show { display: inline-flex; }
/* Top-bar "node stale" pill: the pool has not built a job from a fresh template
   in a while, usually because bitcoind's RPC is down. */
#node-pill {
  display: none; align-items: center; gap: 0.35rem; cursor: pointer;
  font-size: 0.66rem; font-weight: 700; text-transform: uppercase; letter-spacing: 0.06em;
  color: var(--warn); border: 1px solid var(--warn); border-radius: 5px;
  padding: 0.3rem 0.5rem; background: none; font-family: inherit; text-align: left;
}
#node-pill.show { display: inline-flex; }
#node-pill.bad { color: var(--bad); border-color: var(--bad); }
/* Top-bar "stats not saving" pill: a configured stats database failed to open or
   stopped taking writes. Mining continues; found blocks, the round, the best
   shares and a newly saved payout address are what is at risk. The error text rides in the tooltip. */
#store-pill {
  display: none; align-items: center; gap: 0.35rem; cursor: pointer; text-decoration: none;
  font-size: 0.66rem; font-weight: 700; text-transform: uppercase; letter-spacing: 0.06em;
  color: var(--bad); border: 1px solid var(--bad); border-radius: 5px;
  padding: 0.3rem 0.5rem;
}
#store-pill.show { display: inline-flex; }

/* ── Narrow screens: rail becomes a top bar ── */
@media (max-width: 880px) {
  /* The rail becomes a drawer under the top bar, closed by default and
     pushing content down when open (no overlay to manage). The collapse
     setting from a desktop does not apply here. */
  .topbar { height: auto; min-height: 3.25rem; flex-wrap: wrap; padding: 0.5rem 1rem; }
  #nav-burger { display: grid; }
  #rail-toggle { display: none; }
  .frame { flex-direction: column; }
  .rail { display: none; }
  .shell.nav-open .rail {
    display: flex; width: 100%; height: auto; position: static;
    gap: 0.9rem; padding: 0.7rem 1rem; overflow: visible;
    border-right: none; border-bottom: 1px solid var(--border);
  }
  .shell.nav-open #nav-burger { color: var(--text); border-color: var(--accent); }
  .shell.nav-open .rail-foot {
    flex-direction: row; flex-wrap: wrap; align-items: center;
    margin-top: 0; gap: 0.8rem;
  }
  .rail-foot .hide-sm { display: none; }
  main { padding: 1.2rem 1rem 2rem; }
  .hero-side { margin-left: 0; padding-left: 0; border-left: none; }
}

/* Phone: the 12-column workers table can't fit; drop the columns a phone
   glance doesn't need (Mode, Vardiff, 3h/24h hashrate, Best share, Uptime)
   and let anything still wider scroll inside its panel. */
@media (max-width: 660px) {
  #workers th:nth-child(3), #workers td:nth-child(3),
  #workers th:nth-child(4), #workers td:nth-child(4),
  #workers th:nth-child(6), #workers td:nth-child(6),
  #workers th:nth-child(7), #workers td:nth-child(7),
  #workers th:nth-child(10), #workers td:nth-child(10),
  #workers th:nth-child(12), #workers td:nth-child(12) { display: none; }
}
</style>
</head>
<body>
<div class="shell">
<svg class="sprite" aria-hidden="true" focusable="false">
  <symbol id="i-menu" viewBox="0 0 24 24"><path d="M4 6h16M4 12h16M4 18h16"/></symbol>
  <symbol id="i-overview" viewBox="0 0 24 24"><path d="M4 17a8 8 0 1 1 16 0"/><path d="M12 17l4.5-5"/><circle cx="12" cy="17" r="1.2"/></symbol>
  <symbol id="i-workers" viewBox="0 0 24 24"><rect x="6.5" y="6.5" width="11" height="11" rx="2"/><rect x="10" y="10" width="4" height="4" rx=".6"/><path d="M9.5 3.5v3M14.5 3.5v3M9.5 17.5v3M14.5 17.5v3M3.5 9.5h3M3.5 14.5h3M17.5 9.5h3M17.5 14.5h3"/></symbol>
  <symbol id="i-network" viewBox="0 0 24 24"><rect x="2.5" y="9" width="6" height="6" rx="1.2"/><rect x="15.5" y="9" width="6" height="6" rx="1.2"/><rect x="9" y="9" width="6" height="6" rx="1.2"/><path d="M8.5 12h.5M15 12h.5"/></symbol>
  <symbol id="i-connect" viewBox="0 0 24 24"><path d="M9 3.5V8M15 3.5V8M6.5 8h11v3a5.5 5.5 0 0 1-11 0z"/><path d="M12 16.5v4"/></symbol>
  <symbol id="i-settings" viewBox="0 0 24 24"><path d="M4 7h9M18 7h2M4 17h3M12 17h8"/><circle cx="15.5" cy="7" r="2.3"/><circle cx="9.5" cy="17" r="2.3"/></symbol>
  <symbol id="i-metrics" viewBox="0 0 24 24"><path d="M4 20h16"/><path d="M7.5 16.5v-4M12 16.5v-9M16.5 16.5v-6.5"/></symbol>
  <symbol id="i-help" viewBox="0 0 24 24"><circle cx="12" cy="12" r="8.5"/><path d="M9.6 9.6a2.5 2.5 0 1 1 3.4 2.3c-.6.3-1 .8-1 1.5v.4"/><path d="M12 16.9v.1"/></symbol>
  <symbol id="i-theme" viewBox="0 0 24 24"><circle cx="12" cy="12" r="8"/><path d="M12 4a8 8 0 0 1 0 16z" fill="currentColor" stroke="none"/></symbol>
</svg>

<header class="topbar">
  <button type="button" id="nav-burger" aria-label="Open menu" aria-controls="rail" aria-expanded="false"><svg class="ico" aria-hidden="true"><use href="#i-menu"/></svg></button>
  <div class="brand"><img id="brand-logo" class="mark" src="/logo-dark.svg" alt="solo-pool-rs logo" width="64" height="64"><span class="name">solo-pool-rs</span><span id="net-badge" hidden></span></div>
  <div class="topbar-alerts">
    <button id="paused-pill" title="The payout address is not valid for the node's network. Open Settings.">&#9888; Mining paused</button>
    <button id="address-pill" title="The pool could not read whether a payout address was saved from the dashboard, so it is using the one in config.toml. Open Settings to check it.">&#9888; Check payout address</button>
    <button id="node-pill" title="No fresh block template from bitcoind. See the Network section.">&#9888; Node stale</button>
    <a id="store-pill" href="https://cbyam.github.io/solo-pool-rs/docs/faq.html#stats-not-saving" target="_blank" rel="noopener">&#9888; Stats not saving</a>
  </div>
</header>

<div class="frame">
<aside class="rail" id="rail">
  <button type="button" id="rail-toggle" aria-label="Collapse menu" aria-controls="rail" aria-expanded="true" title="Collapse menu"><svg class="ico" aria-hidden="true"><use href="#i-menu"/></svg></button>
  <nav id="rail-nav">
    <a href="#overview" data-section="overview" class="active" aria-label="Overview" title="Overview"><svg class="ico" aria-hidden="true"><use href="#i-overview"/></svg><span class="lbl">Overview</span></a>
    <a href="#workers" data-section="workers" aria-label="Workers" title="Workers"><svg class="ico" aria-hidden="true"><use href="#i-workers"/></svg><span class="lbl">Workers</span></a>
    <a href="#network" data-section="network" aria-label="Network" title="Network"><svg class="ico" aria-hidden="true"><use href="#i-network"/></svg><span class="lbl">Network</span></a>
    <button type="button" class="nav-btn" id="open-connect" aria-label="Connect" title="Connect"><svg class="ico" aria-hidden="true"><use href="#i-connect"/></svg><span class="lbl">Connect</span></button>
    <button type="button" class="nav-btn" id="open-settings" aria-label="Settings" title="Settings"><svg class="ico" aria-hidden="true"><use href="#i-settings"/></svg><span class="lbl">Settings</span></button>
    <a href="/metrics" aria-label="Raw metrics" title="Raw metrics"><svg class="ico" aria-hidden="true"><use href="#i-metrics"/></svg><span class="lbl">Raw metrics &#8599;</span></a>
    <a href="https://cbyam.github.io/solo-pool-rs/docs/faq.html" target="_blank" rel="noopener" aria-label="Help" title="Help"><svg class="ico" aria-hidden="true"><use href="#i-help"/></svg><span class="lbl">Help &#8599;</span></a>
  </nav>
  <div class="rail-foot">
    <button id="theme-toggle" title="Toggle light/dark theme" aria-label="Toggle light/dark theme"><svg class="ico" aria-hidden="true"><use href="#i-theme"/></svg><span class="lbl">Theme</span></button>
    <span class="hide-sm"><span id="conn-led" class="led led-off rail-led" title="Connecting&hellip;"></span><span class="lbl">Block <span id="rail-height">&mdash;</span></span></span>
    <span id="rail-node" title="Age of the newest block template the pool built from bitcoind"><span id="node-led" class="led led-off rail-led"></span><span class="lbl">Node &middot; <span id="rail-node-text">&mdash;</span></span></span>
    <span id="server-uptime" class="foot-full" title="How long this pool process has been running">Uptime &mdash;</span>
    <span id="last-updated" class="hide-sm foot-full">Loading&hellip;</span>
    <span class="hide-sm foot-full">v"##,
    env!("CARGO_PKG_VERSION"),
    r##" &middot; <a href="https://github.com/cbyam/solo-pool-rs">source</a></span>
  </div>
</aside>

<main>

<section id="overview">
  <div class="hero">
    <div>
      <div class="label">Pool hashrate &middot; 10m</div>
      <div class="hero-value" id="v-reported-current">&mdash;</div>
      <div class="hero-sub"><span id="v-reported-3h">3h avg: &mdash;</span><span id="v-reported-24h">24h avg: &mdash;</span></div>
    </div>
    <div class="hero-side">
      <div class="label">Block odds</div>
      <span id="v-prob-daily">Daily: &mdash;</span>
      <span id="v-prob-monthly">Monthly: &mdash;</span>
      <span id="v-prob-yearly" title="Mean time between blocks at this hashrate; the real wait is anything from minutes to many times this">Expected wait: &mdash;</span>
      <a id="v-prob-powerball" href="https://cbyam.github.io/solo-pool-rs/docs/so-you-want-to-mine.html#what-you-can-expect" target="_blank" rel="noopener" title="Better than Powerball is still a long shot. What these odds mean for a home miner.">vs Powerball: &mdash;</a>
    </div>

    <div class="round-note">
      <span id="v-round-work" title="Difficulty-work credited since the last block this pool found, or since the pool first ran. The average is that work spread over the round's length: a far longer baseline than the rolling windows above, so a steadier figure to check them against.">&mdash;</span>
      <span id="v-round-since">&mdash;</span>
    </div>
  </div>

  <div class="kpis">
    <div class="kpi">
      <div class="label">Miners</div>
      <div class="val" id="v-miners">&mdash;</div>
      <div class="sub"><span id="v-workers-online">Online: &mdash;</span> &middot; <span id="v-workers-degraded">Degraded: &mdash;</span></div>
      <div class="sub"><span id="v-workers-offline">Offline: &mdash;</span> &middot; <span id="v-workers-rejecting" title="Workers whose rejects in the last hour need a look">Rejecting: &mdash;</span></div>
    </div>
    <div class="kpi">
      <div class="label">Rejects</div>
      <div class="val" id="v-reject-rate">&mdash;</div>
      <div class="sub" id="v-stale-rate">Stale: &mdash;</div>
      <a class="sub trunc" id="v-reject-health" href="https://cbyam.github.io/solo-pool-rs/docs/faq.html#a-miner-is-marked-rejecting" target="_blank" rel="noopener" hidden></a>
    </div>
    <div class="kpi">
      <div class="label">Best share</div>
      <div class="val accent" id="v-best-share">&mdash;</div>
      <div class="sub">session: <span id="v-session-best-share">&mdash;</span></div>
      <div class="sub" title="All-time best share as a percentage of current network difficulty. 100% would have been a block."><span id="v-best-over-network">&mdash;</span> of network difficulty</div>
    </div>
    <div class="kpi">
      <div class="label">Best hashrate</div>
      <div class="val" id="v-best-hashrate">&mdash;</div>
      <div class="sub">session: <span id="v-session-best-hashrate">&mdash;</span></div>
    </div>
    <div class="kpi">
      <div class="label">Blocks found</div>
      <div class="val muted" id="v-blocks-found">&mdash;</div>
      <div class="sub">all time &middot; survives restarts</div>
    </div>
    <div class="kpi">
      <div class="label">Last block found</div>
      <div class="val" id="v-last-block-worker">&mdash;</div>
      <div class="sub" id="v-last-block-time">&mdash;</div>
      <div class="sub trunc" id="v-last-block-hash">&mdash;</div>
    </div>
    <div class="kpi" id="kpi-efficiency" hidden>
      <div class="label">Efficiency</div>
      <div class="val" id="v-efficiency" title="Power over hashrate, both as the miners report them. Lower is better.">&mdash;</div>
      <div class="sub" id="v-efficiency-power">&mdash;</div>
      <div class="sub" id="v-efficiency-source" title="Share of the hashrate whose miners report their power. For known models that do not, the pool uses the power they are rated for.">&mdash;</div>
      <div class="sub" id="v-efficiency-missing" title="Connected miners that did not answer, or report no power and are not a model the pool knows" hidden></div>
    </div>
  </div>

  <div class="panel">
    <div class="panel-head">
      <div class="panel-title">Hashrate over time <span title="Plots the 10-minute average hashrate, sampled every 10 minutes. Blocks this pool found are marked on the timeline." style="cursor:help;">&#9432;</span></div>
      <div class="panel-controls">
        <label id="chart-window-label" style="font-size:0.72rem; color:var(--muted);">Window
          <select id="timeframe-select">
            <option value="36h" selected>36h</option>
            <option value="1w">1w</option>
            <option value="1m">1m</option>
            <option value="6m">6m</option>
            <option value="all">all</option>
          </select>
        </label>
        <button id="chart-toggle" title="Hide or show the hashrate chart">Hide</button>
      </div>
    </div>
    <div id="hashrate-chart"></div>
  </div>
</section>

<section id="workers">
  <div class="sec-title">Workers</div>
  <div class="panel">
  <table>
    <thead>
      <tr>
        <th>Worker</th>
        <th class="col-led">Status</th>
        <th>Mode</th>
        <th>Vardiff</th>
        <th>Hashrate (1m)</th>
        <th>Hashrate (3h)</th>
        <th>Hashrate (24h)</th>
        <th>Accepted</th>
        <th>Rejected</th>
        <th>Best Share</th>
        <th>Last Share</th>
        <th>Uptime</th>
      </tr>
    </thead>
    <tbody id="workers-tbody">
      <tr><td colspan="12" class="empty-row">Loading workers&hellip;</td></tr>
    </tbody>
  </table>
  </div>
</section>

<section id="network">
  <div class="sec-title">Network</div>
  <div class="kpis">
    <div class="kpi">
      <div class="label">Network hashrate</div>
      <div class="val" id="v-net-hashrate">&mdash;</div>
      <div class="sub" id="v-net-diff">Diff: &mdash;</div>
    </div>
    <div class="kpi">
      <div class="label">Next adjustment</div>
      <div class="val" id="v-net-next-adj" style="font-size:0.92rem;" title="Estimated time until the next difficulty adjustment (2016-block epochs, ~10 min/block)">&mdash;</div>
      <div class="sub" id="v-net-adj-pct" title="Estimated difficulty change at the next retarget, from actual block timestamps in the current 2016-block epoch. Clamped to the protocol's [-75%, +300%] range.">Est. move: &mdash;</div>
    </div>
    <div class="kpi">
      <div class="label">Chain tip</div>
      <div class="val" id="v-height" title="Height of current best chain tip">&mdash;</div>
      <div class="sub"><span id="v-block-transaction-count">Txs: &mdash;</span></div>
      <div class="sub" id="v-block-reward">Reward: &mdash;</div>
      <div class="sub" id="v-node-sub" title="The pool rebuilds its block template on every new block and every 30 s; an old template means bitcoind's RPC is not answering"><span id="v-node-led" class="led led-off led-sm"></span><span id="v-node-text">Node: &mdash;</span></div>
    </div>
    <div class="kpi">
      <div class="label" style="display:flex; justify-content:space-between; align-items:center;">Market
        <select id="pair-select" title="Quote currency">
          <option selected>USD</option>
          <option>EUR</option>
          <option>GBP</option>
          <option>CAD</option>
          <option>AUD</option>
          <option>CHF</option>
          <option>JPY</option>
        </select>
      </div>
      <div class="val" id="v-btc-price" style="font-size:0.92rem;">BTC <span id="v-btc-price-num">&mdash;</span></div>
      <div class="sub" id="v-btc-change">24h: &mdash;</div>
    </div>
    <div class="kpi" id="kpi-policy" hidden>
      <div class="label" title="EXPERIMENTAL ([template_policy] in the config). Each block template is checked against Bitcoin Knots' data-carrier and token rules. Observe mode records what they would decline and mines the template unchanged. Enforce mode deprioritises declined transactions on the node so its templates leave them out.">Template policy</div>
      <div class="val" id="v-policy-head">&mdash;</div>
      <div class="sub" id="v-policy-mode"><span id="v-policy-led" class="led led-off led-sm"></span><span id="v-policy-mode-text">&mdash;</span></div>
      <div class="sub trunc" id="v-policy-rules">&mdash;</div>
      <div class="sub" id="v-policy-template">&mdash;</div>
      <div class="sub" id="v-policy-since">&mdash;</div>
    </div>
  </div>
</section>

<dialog id="settings-modal">
  <div class="modal-head">
    <span class="sec-title" style="margin:0;">Settings</span>
    <button type="button" class="modal-x" id="close-settings" aria-label="Close">&times;</button>
  </div>
  <form id="settings-form">
    <div class="field">
      <label for="set-address">Payout address &mdash; 100% of every block reward goes here</label>
      <input id="set-address" type="text" spellcheck="false" autocomplete="off" placeholder="bc1q&hellip;">
    </div>
    <div class="field">
      <label for="set-network">Network &mdash; detected from the connected node</label>
      <input id="set-network" type="text" disabled>
    </div>
    <div class="modal-actions">
      <button id="settings-save" type="submit">Save</button>
      <span id="settings-msg"></span>
    </div>
  </form>
  <div id="settings-paused" class="paused-banner" hidden>
    Mining is paused: the payout address is not valid for the node&rsquo;s network.
    No jobs are built until a valid address is saved.
  </div>
  <div id="settings-address-unknown" class="paused-banner" hidden>
    The stats database could not be read at startup, so the pool does not know
    whether a payout address was saved here before. It is using the address in
    config.toml.
    <span id="settings-address-advice"></span>
    Once the database is fixed and the pool has restarted, check the address
    here again.
  </div>
  <p class="settings-note">
    Saving validates the address against the node&rsquo;s network, then broadcasts
    a clean job so connected miners switch payout immediately. The network is
    read from the Bitcoin node itself and cannot be selected here &mdash; to mine
    a different chain, connect the pool to a node on that chain.
    <span id="settings-persist-note"></span>
  </p>
</dialog>

<dialog id="connect-modal">
  <div class="modal-head">
    <span class="sec-title" style="margin:0;">Connect a miner</span>
    <button type="button" class="modal-x" id="close-connect" aria-label="Close">&times;</button>
  </div>
  <div class="field">
    <label for="connect-url">Point your miner at this address</label>
    <div style="display:flex; gap:0.5rem;">
      <input id="connect-url" type="text" readonly spellcheck="false" value="&mdash;">
      <button type="button" id="connect-copy" class="copy-btn">Copy</button>
    </div>
    <p class="settings-note" id="connect-proto" style="margin-top:0.5rem;"></p>
  </div>
  <div class="field">
    <label>Payout address</label>
    <div class="connect-ro" id="connect-address">&mdash;</div>
    <p class="settings-note" style="margin-top:0.35rem;">Every block reward pays here in full. Change it on the <a href="#" id="connect-to-settings">Settings</a> page.</p>
  </div>
  <div class="field" id="connect-authority-field" hidden>
    <label for="connect-authority">Pool identity (SV2 authority public key)</label>
    <div style="display:flex; gap:0.5rem;">
      <input id="connect-authority" type="text" readonly spellcheck="false" value="&mdash;">
      <button type="button" id="connect-authority-copy" class="copy-btn">Copy</button>
    </div>
    <p class="settings-note" style="margin-top:0.35rem;">Optional: set this as the pool/authority public key on an SV2 miner to verify it is talking to this pool. Miners connect fine without it.</p>
  </div>
  <div class="field">
    <label>Firmware quick start</label>
    <ul class="connect-hints">
      <li><strong>Bitaxe / AxeOS</strong> &amp; multi-chip (NerdQAxe++, Nexus): open the miner&rsquo;s web UI &rarr; set the Stratum URL + port above, any worker name.</li>
      <li><strong>Avalon Nano / Q</strong>: in the Avalon Family app, add a pool using the host and port above.</li>
      <li><strong>cgminer / generic ASIC</strong>: <code>--url stratum+tcp://HOST:PORT</code> with any worker name.</li>
    </ul>
  </div>
  <p class="settings-note">
    solo-pool-rs <span id="connect-version">&mdash;</span> &middot; network <span id="connect-network">&mdash;</span> &middot;
    <a href="https://github.com/cbyam/solo-pool-rs">source</a> &middot;
    <a href="https://github.com/cbyam/solo-pool-rs/issues">support</a> &middot; MIT/Apache-2.0
  </p>
</dialog>

</main>
</div>
</div>

<script>
// ── Theme ────────────────────────────────────────────────────────────────────
const THEME_KEY = 'solo-pool-theme';
function currentTheme() { return document.documentElement.dataset.theme === 'light' ? 'light' : 'carbon'; }
function applyTheme(t) {
  if (t === 'light') document.documentElement.dataset.theme = 'light';
  else delete document.documentElement.dataset.theme;
  try { localStorage.setItem(THEME_KEY, t); } catch (_) {}
  const logo = document.getElementById('brand-logo');
  if (logo) logo.src = t === 'light' ? '/logo-light.svg' : '/logo-dark.svg';
}
(function initTheme() {
  let t = null;
  try { t = localStorage.getItem(THEME_KEY); } catch (_) {}
  if (t !== 'light' && t !== 'carbon') {
    t = window.matchMedia && window.matchMedia('(prefers-color-scheme: light)').matches ? 'light' : 'carbon';
  }
  applyTheme(t);
})();
function cssVar(name) {
  return getComputedStyle(document.documentElement).getPropertyValue(name).trim();
}

const DEFAULT_WINDOW = '36h';
let selectedWindow = DEFAULT_WINDOW;
let lastBlockHeight = 0;
// Degraded detection is *relative to each worker's own baseline*, not an absolute
// timeout — so low-hashrate / never-submitted / just-connected miners (whose
// natural share interval is long, or who haven't established one yet) are never
// falsely flagged. A worker is degraded only if it has an established cadence and
// has since gone silent for well beyond it.
const DEGRADED_SECS = 120;        // floor on the silence threshold (fast miners)
const DEGRADED_INTERVALS = 5;     // missed *expected* shares before flagging

// Has the worker established a share cadence we can reason about? Needs to be
// online, to have submitted at least once, and to have a measurable baseline
// hashrate (the 3h window retains the rate even after a recent stall).
function workerBaselineHps(w) {
  return (w.online && w.last_submit_ts > 0) ? (w.hashrate_3h_hps || 0) : 0;
}

function isDegraded(w, nowSec) {
  const baseHps = workerBaselineHps(w);
  if (baseHps <= 0) return false;                     // no baseline → never alarm
  // Expected seconds/share at the worker's own difficulty + baseline hashrate.
  const expected = (w.current_vardiff * 4294967296) / baseHps;
  const silentFor = nowSec - w.last_submit_ts;
  return silentFor > Math.max(DEGRADED_SECS, DEGRADED_INTERVALS * expected);
}

// Classify a worker's status LED: grey (offline) > yellow (online but degraded)
// > green (healthy). The reason rides in the tooltip, not the colour.
function workerLed(w, nowSec) {
  if (!w.online) return { cls: 'led-off', title: 'Offline' };
  if (isDegraded(w, nowSec)) {
    return { cls: 'led-warn', title: 'Degraded — no share in ' + fmtUptime(nowSec - w.last_submit_ts) + ' (well past its usual cadence)' };
  }
  return { cls: 'led-on', title: 'Online' };
}

// Reject health, judged per worker over the last hour (the /stats last_hour_*
// fields), so a miner that stops misbehaving clears on its own.
//   Stale rejects come from timing (work that outlived its job) and cannot
//   reach zero, so they are judged as a rate, and only once there are enough
//   shares for a rate to mean anything.
//   Every other reject (invalid, duplicate, low difficulty, bad extranonce) is
//   a device fault that honest hardware never sends, so one is enough to flag.
const STALE_WATCH_PCT = 1;      // amber
const STALE_ACT_PCT = 2;        // red
const STALE_MIN_SHARES = 200;   // about 50 minutes at the 15 s target
const OTHER_ACT_PCT = 1;        // red once device faults are repeated and
const OTHER_ACT_MIN = 3;        // at least this many
const RECOVERED_SECS = 86400;   // a cleared fault stays visible for a day
const HEALTH_RANK = { ok: 0, recovered: 1, watch: 2, act: 3 };

function otherRejectText(other) {
  return Object.entries(other)
    .sort((a, b) => b[1] - a[1])
    .map(([r, n]) => `${n} ${rejectLabel(r).toLowerCase()}`)
    .join(', ');
}

// { level: ok | recovered | watch | act, text, title } for one worker.
function rejectHealth(w, nowSec) {
  const other = w.last_hour_other_rejects || {};
  const otherN = Object.values(other).reduce((a, n) => a + n, 0);
  const stale = w.last_hour_stale || 0;
  const total = (w.last_hour_accepted || 0) + stale + otherN;
  const stalePct = total > 0 ? stale / total * 100 : 0;
  const otherPct = total > 0 ? otherN / total * 100 : 0;
  const staleJudged = total >= STALE_MIN_SHARES;

  const parts = [];
  let level = 'ok';
  if (otherN > 0) {
    level = (otherN >= OTHER_ACT_MIN && otherPct >= OTHER_ACT_PCT) ? 'act' : 'watch';
    parts.push(otherRejectText(other) + ' · ' + fmtUptime(nowSec - w.last_other_reject_ts) + ' ago');
  }
  if (staleJudged && stalePct >= STALE_WATCH_PCT) {
    if (stalePct >= STALE_ACT_PCT) level = 'act';
    else if (level === 'ok') level = 'watch';
    parts.push('stale ' + stalePct.toFixed(1) + '%');
  }
  if (level !== 'ok') {
    return {
      level,
      text: parts.join(' · '),
      title: 'Last hour: ' + total.toLocaleString() + ' shares, ' + stale.toLocaleString() +
        ' stale' + (otherN ? ', ' + otherRejectText(other) : ''),
    };
  }
  const since = nowSec - (w.last_other_reject_ts || 0);
  if (w.last_other_reject_ts > 0 && since < RECOVERED_SECS) {
    const reason = rejectLabel(w.last_other_reject_reason || '').toLowerCase();
    return {
      level: 'recovered',
      text: 'recovered · last ' + reason + ' ' + fmtUptime(since) + ' ago',
      title: 'No device rejects in the last hour',
    };
  }
  return { level: 'ok', text: '', title: '' };
}
// Timestamp (ms) of the last successful /stats refresh. Drives the rail
// connectivity LED: green while updates are landing, grey once they go stale.
let lastStatsOk = 0;

function updateConnLed() {
  const led = document.getElementById('conn-led');
  if (!led) return;
  const ageMs = lastStatsOk ? Date.now() - lastStatsOk : Infinity;
  // Refresh runs every 10s; tolerate one missed beat before flagging stale.
  if (ageMs < 25000) {
    led.classList.add('led-on'); led.classList.remove('led-off');
    led.title = 'Live — updated ' + Math.round(ageMs / 1000) + 's ago';
  } else {
    led.classList.add('led-off'); led.classList.remove('led-on');
    led.title = lastStatsOk
      ? 'Connection lost — no update for ' + Math.round(ageMs / 1000) + 's'
      : 'Connecting…';
  }
}

const myChart = echarts.init(document.getElementById('hashrate-chart'), null, { renderer: 'canvas' });
window.addEventListener('resize', () => myChart.resize());

document.getElementById('theme-toggle').addEventListener('click', () => {
  applyTheme(currentTheme() === 'light' ? 'carbon' : 'light');
  if (!chartCollapsed()) loadChart(selectedWindow); // re-skin chart from the new theme's CSS vars
});

// ── Menu ─────────────────────────────────────────────────────────────────────
// Desktop: the button above the menu collapses the rail to its icons,
// remembered like the theme. Narrow screens: the top-bar button opens the
// rail as a drawer, closed on every load; the collapse setting is not
// applied there.
const shellEl = document.querySelector('.shell');
const burgerEl = document.getElementById('nav-burger');
const railToggleEl = document.getElementById('rail-toggle');
const RAIL_COLLAPSED_KEY = 'railCollapsed';
const narrowMq = window.matchMedia('(max-width: 880px)');
// In memory too, so the button still works where storage is blocked.
let railCollapsedMem = false;
try { railCollapsedMem = localStorage.getItem(RAIL_COLLAPSED_KEY) === '1'; } catch (_) {}
function railCollapsedPref() { return railCollapsedMem; }
function syncMenu() {
  const collapsed = !narrowMq.matches && railCollapsedPref();
  shellEl.classList.toggle('rail-collapsed', collapsed);
  if (!narrowMq.matches) shellEl.classList.remove('nav-open');
  railToggleEl.setAttribute('aria-expanded', collapsed ? 'false' : 'true');
  const label = collapsed ? 'Expand menu' : 'Collapse menu';
  railToggleEl.setAttribute('aria-label', label);
  railToggleEl.title = label;
  const open = shellEl.classList.contains('nav-open');
  burgerEl.setAttribute('aria-expanded', open ? 'true' : 'false');
  burgerEl.setAttribute('aria-label', open ? 'Close menu' : 'Open menu');
}
syncMenu();
narrowMq.addEventListener('change', syncMenu);
railToggleEl.addEventListener('click', () => {
  railCollapsedMem = !railCollapsedMem;
  try { localStorage.setItem(RAIL_COLLAPSED_KEY, railCollapsedMem ? '1' : '0'); } catch (_) {}
  syncMenu();
});
burgerEl.addEventListener('click', () => {
  shellEl.classList.toggle('nav-open');
  syncMenu();
});
// On a narrow screen, any tap in the drawer that navigates or opens a modal
// also closes it.
document.getElementById('rail-nav').addEventListener('click', () => {
  if (!narrowMq.matches) return;
  shellEl.classList.remove('nav-open');
  syncMenu();
});

// ── Chart collapse toggle ────────────────────────────────────────────────────
// Persisted like the theme choice; while collapsed the periodic chart fetch
// is skipped, and expanding re-fetches so the chart is current immediately.
const CHART_COLLAPSED_KEY = 'chartCollapsed';
function chartCollapsed() {
  try { return localStorage.getItem(CHART_COLLAPSED_KEY) === '1'; } catch (_) { return false; }
}
function applyChartCollapsed(collapsed) {
  try { localStorage.setItem(CHART_COLLAPSED_KEY, collapsed ? '1' : '0'); } catch (_) {}
  document.getElementById('hashrate-chart').style.display = collapsed ? 'none' : '';
  document.getElementById('chart-window-label').style.display = collapsed ? 'none' : '';
  document.getElementById('chart-toggle').textContent = collapsed ? 'Show' : 'Hide';
  if (!collapsed) {
    myChart.resize(); // container was display:none; ECharts needs a re-measure
    loadChart(selectedWindow);
  }
}
document.getElementById('chart-toggle').addEventListener('click', () => {
  applyChartCollapsed(!chartCollapsed());
});

// ── Formatters ───────────────────────────────────────────────────────────────
function fmtHr(hps, short) {
  if (hps >= 1e21) return (hps / 1e21).toFixed(2) + (short ? ' Z'  : ' ZH/s');
  if (hps >= 1e18) return (hps / 1e18).toFixed(2) + (short ? ' E'  : ' EH/s');
  if (hps >= 1e15) return (hps / 1e15).toFixed(2) + (short ? ' P'  : ' PH/s');
  if (hps >= 1e12) return (hps / 1e12).toFixed(2) + (short ? ' T'  : ' TH/s');
  if (hps >= 1e9)  return (hps / 1e9 ).toFixed(2) + (short ? ' G'  : ' GH/s');
  if (hps >= 1e6)  return (hps / 1e6 ).toFixed(2) + (short ? ' M'  : ' MH/s');
  if (hps >= 1e3)  return (hps / 1e3 ).toFixed(2) + (short ? ' K'  : ' KH/s');
  return hps.toFixed(0) + (short ? ''    : ' H/s');
}

function fmtDiff(d) {
  if (d >= 1e12) return (d / 1e12).toFixed(2) + 'T';
  if (d >= 1e9)  return (d / 1e9 ).toFixed(2) + 'G';
  if (d >= 1e6)  return (d / 1e6 ).toFixed(2) + 'M';
  if (d >= 1e3)  return (d / 1e3 ).toFixed(1) + 'K';
  return d.toString();
}

function fmtNextAdjustment(height) {
  if (!height || height <= 0) return '—';
  // Difficulty retargets every 2016 blocks; estimate ~10 min/block.
  const into = height % 2016;
  const blocksLeft = 2016 - into;
  const secs = blocksLeft * 600;
  const d = Math.floor(secs / 86400);
  const h = Math.floor((secs % 86400) / 3600);
  const eta = d > 0 ? (d + 'd ' + h + 'h') : (h + 'h');
  return '~' + eta + ' (' + blocksLeft + ' blk)';
}

// Estimated difficulty change at the next retarget. Computed on the backend from
// accurate epoch block timestamps (rpc.estimate_difficulty_change_pct); null
// until first polled or right after a retarget.
function fmtAdjustmentPct(pct) {
  if (pct === null || pct === undefined || !isFinite(pct)) {
    return { text: '—', color: 'var(--muted)' };
  }
  const sign = pct >= 0 ? '+' : '';
  // Difficulty up = harder for miners (red), down = easier (green).
  const color = pct > 0.05 ? 'var(--bad)' : (pct < -0.05 ? 'var(--ok)' : 'var(--muted)');
  return { text: sign + pct.toFixed(2) + '%', color };
}

function fmtUptime(secs) {
  const d = Math.floor(secs / 86400);
  const h = Math.floor((secs % 86400) / 3600);
  const m = Math.floor((secs % 3600) / 60);
  const s = secs % 60;
  if (d) return d + 'd ' + h + 'h';
  if (h) return h + 'h ' + m + 'm';
  if (m) return m + 'm ' + s + 's';
  return s + 's';
}

function fmtTimestamp(ts) {
  if (!ts || ts === 0) return '—';
  return new Date(ts * 1000).toLocaleString();
}

// ── Chart ────────────────────────────────────────────────────────────────────
async function loadChart(window) {
  try {
    const resp = await fetch('/chart?window=' + window);
    if (!resp.ok) return;
    const options = await resp.json();
    // Skin the server-built option object from the active theme's CSS vars,
    // and patch in JS formatter callbacks that cannot be serialised from Rust.
    const accent = cssVar('--accent'), muted = cssVar('--muted'),
          grid = cssVar('--grid'), surface = cssVar('--surface2'),
          border = cssVar('--border'), text = cssVar('--text');
    const yAxis = Array.isArray(options.yAxis) ? options.yAxis[0] : options.yAxis;
    if (yAxis) {
      yAxis.axisLabel = Object.assign(yAxis.axisLabel || {}, { color: muted, formatter: v => fmtHr(v, true) });
      yAxis.splitLine = { lineStyle: { color: grid } };
    }
    const xAxis = Array.isArray(options.xAxis) ? options.xAxis[0] : options.xAxis;
    if (xAxis) {
      xAxis.splitLine = { lineStyle: { color: grid } };
      xAxis.axisLabel = Object.assign(xAxis.axisLabel || {}, {
        color: muted,
        formatter: v => {
          const d = new Date(v);
          if (d.getHours() === 0 && d.getMinutes() === 0) {
            return d.toLocaleDateString([], { month: 'short', day: 'numeric' });
          }
          return d.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit', hourCycle: 'h23' });
        }
      });
    }
    const series = Array.isArray(options.series) ? options.series[0] : options.series;
    if (series) {
      series.lineStyle = Object.assign(series.lineStyle || {}, { color: accent });
      series.areaStyle = { color: accent + '17' }; // ~9% alpha hex suffix
      markFoundBlocks(series, { accent, text, surface, border });
    }
    if (options.tooltip) {
      options.tooltip.backgroundColor = surface;
      options.tooltip.borderColor = border;
      options.tooltip.textStyle = { color: text, fontSize: 12 };
      options.tooltip.formatter = params => {
        if (!params || !params.length) return '';
        const pt = params[0];
        const ts = Array.isArray(pt.value) ? pt.value[0] : pt.value;
        const hps = Array.isArray(pt.value) ? pt.value[1] : 0;
        const date = new Date(ts).toLocaleString([], { year: 'numeric', month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' });
        // A null sample marks a stretch with no pool running (see with_gaps).
        if (hps === null || hps === undefined) return date + '<br/>No data: the pool was not running';
        return date + '<br/><span style="color:' + accent + '">Hashrate (10m)</span>: ' + fmtHr(hps, false);
      };
    }
    myChart.setOption(options, true);
  } catch (e) {
    console.error('Chart fetch error:', e);
  }
}

// ── Found-block markers ──────────────────────────────────────────────────────
// Blocks this pool found, from the last /stats. A dashed line at each one on
// the hashrate chart, with a dot on the series where it landed.
let foundBlocks = [];
let blocksMarked = 0;

function markFoundBlocks(series, c) {
  const pts = Array.isArray(series.data) ? series.data : [];
  if (!pts.length || !foundBlocks.length) return;
  const firstMs = pts[0][0];
  const inWindow = foundBlocks.filter(b => b.ts * 1000 >= firstMs);
  if (!inWindow.length) return;
  // Series value nearest the block time, for the dot.
  const valueAt = ms => {
    let best = null;
    for (const p of pts) {
      if (p[1] === null || p[1] === undefined) continue; // gap marker, no value
      if (!best || Math.abs(p[0] - ms) < Math.abs(best[0] - ms)) best = p;
    }
    return best ? best[1] : 0;
  };
  series.markLine = {
    symbol: ['none', 'none'], silent: true, animation: false,
    lineStyle: { color: c.text, type: 'dashed', width: 1, opacity: 0.7 },
    label: {
      show: true, position: 'insideEndTop', color: c.text, fontSize: 11, fontWeight: 600,
      padding: [2, 6], backgroundColor: c.surface, borderColor: c.border, borderWidth: 1, borderRadius: 4,
      formatter: p => 'Block ' + Number(p.name).toLocaleString(),
    },
    data: inWindow.map(b => ({ xAxis: b.ts * 1000, name: String(b.height) })),
  };
  series.markPoint = {
    symbol: 'circle', symbolSize: 12, silent: true, animation: false,
    itemStyle: { color: c.accent, borderColor: c.surface, borderWidth: 2 },
    label: { show: false },
    data: inWindow.map(b => ({ coord: [b.ts * 1000, valueAt(b.ts * 1000)] })),
  };
}

// ── Round footnote ───────────────────────────────────────────────────────────
// Credited share difficulty since the last block this pool found. Spread over
// the round's length it is the longest-baseline hashrate figure available, so
// it cross-checks the rolling windows. There is deliberately no live effort
// percentage: at solo scale a round runs centuries, so work over network
// difficulty sits in the fourth decimal place forever, and framing it as
// progress toward 100% invites the gambler's fallacy. The forward-looking
// side is the block-odds card above. Effort still appears for a round that
// actually closed, where it is a real luck figure.
function fmtPct(pct) {
  if (!isFinite(pct)) return '—';
  if (pct === 0) return '0%';
  // A lucky solo round can close in the thousandths of a percent; two
  // decimals would render every one of them as a flat 0.00%. Format with
  // toLocaleString: plain number-to-string goes exponent below 1e-6, which a
  // fresh install's best share against mainnet reaches ("6.7e-8%").
  if (pct < 0.01) return pct.toLocaleString('en-US', { maximumSignificantDigits: 2 }) + '%';
  return (pct < 1 ? pct.toFixed(2) : pct < 100 ? pct.toFixed(1) : Math.round(pct).toLocaleString()) + '%';
}

function fmtDate(ts) {
  return new Date(ts * 1000).toLocaleDateString([], { year: 'numeric', month: 'short', day: 'numeric' });
}

function renderRound(d, nowSec) {
  const work = d.round_work || 0;
  const start = d.round_start_ts || 0;
  const age = start > 0 ? nowSec - start : 0;
  let workText = fmtDiff(work) + ' difficulty-work this round';
  if (work > 0 && age > 0) {
    workText += ' · ' + fmtHr(work * 4294967296 / age, false) + ' average';
  }
  document.getElementById('v-round-work').textContent = workText;

  const blocks = Array.isArray(d.found_blocks) ? d.found_blocks : [];
  const prev = blocks[blocks.length - 1];
  let since = start > 0
    ? 'Round open since ' + fmtDate(start) + (prev ? '' : ' (pool start)')
    : 'Round open since this boot (no stats database, so it resets on restart)';
  if (prev && prev.network_difficulty > 0) {
    since += ' · previous round closed at ' + fmtPct(prev.round_work / prev.network_difficulty * 100) + ' effort';
  }
  document.getElementById('v-round-since').textContent = since;
}

// ── Blocks found ─────────────────────────────────────────────────────────────
function renderBlocks(d, nowSec) {
  const blocks = Array.isArray(d.found_blocks) ? d.found_blocks : [];
  const n = d.blocks_found || 0;
  const countEl = document.getElementById('v-blocks-found');
  countEl.textContent = n.toLocaleString();
  countEl.classList.toggle('muted', n === 0);
  countEl.classList.toggle('accent', n > 0);

  const workerEl = document.getElementById('v-last-block-worker');
  const timeEl = document.getElementById('v-last-block-time');
  const hashEl = document.getElementById('v-last-block-hash');
  // The tile is about 160px wide at a typical window size: two short lines
  // in the empty state, with the detail in tooltips, and the hash line
  // hidden until there is a hash.
  if (n === 0 || !d.last_block_ts) {
    workerEl.textContent = 'None yet';
    workerEl.classList.add('muted');
    workerEl.title = 'The chart marks it when it lands';
    if (lastExpectedWait) {
      timeEl.textContent = lastExpectedWait.replace('about', 'About every');
      timeEl.title = 'Mean time between blocks at ' + fmtHr(d.total_hashrate_10m || 0, false)
        + ', the current 10-minute pool hashrate. The real wait is anything from minutes to many times this.';
    } else {
      timeEl.textContent = 'Odds appear once a miner connects';
      timeEl.title = '';
    }
    hashEl.hidden = true;
  } else {
    const last = blocks[blocks.length - 1];
    workerEl.textContent = d.last_block_worker;
    workerEl.classList.remove('muted');
    workerEl.title = 'Worker that found the last block';
    timeEl.textContent = fmtTimestamp(d.last_block_ts)
      + ' (' + fmtUptime(Math.max(0, nowSec - d.last_block_ts)) + ' ago)'
      + (last && last.height ? ' · height ' + last.height.toLocaleString() : '');
    timeEl.title = '';
    hashEl.hidden = false;
    hashEl.textContent = d.last_block_hash;
    hashEl.title = 'Hash of the last block this pool found';
  }

  foundBlocks = blocks;
  // The chart loads before the first /stats lands, and a block can land
  // between chart refreshes: redraw whenever the count changes.
  if (n !== blocksMarked) {
    blocksMarked = n;
    if (!chartCollapsed()) loadChart(selectedWindow);
  }
}

// ── Node health ──────────────────────────────────────────────────────────────
// The engine rebuilds the template on every block and every 30 s ntime tick,
// so a healthy node keeps the template age well under a minute. If the RPC
// dies the old job stays in place and the chain tip freezes silently; the
// age is what exposes that.
const NODE_WARN_SECS = 90;
const NODE_BAD_SECS = 300;

function renderNode(d) {
  const age = d.template_age_secs;
  const err = d.template_error || '';
  const paused = err.startsWith('mining paused');
  let cls, railText, cardText, level = 'ok';
  if (paused) {
    cls = 'led-off'; railText = 'paused'; cardText = 'Node: template not requested while mining is paused';
  } else if (age === null || age === undefined) {
    cls = err ? 'led-warn' : 'led-off';
    railText = err ? 'no template' : 'waiting';
    cardText = err ? 'Node: no template yet · ' + err : 'Node: waiting for the first block template';
    level = err ? 'warn' : 'ok';
  } else {
    const stale = age >= NODE_WARN_SECS || !!err;
    level = age >= NODE_BAD_SECS ? 'bad' : (stale ? 'warn' : 'ok');
    cls = level === 'bad' ? 'led-bad' : (level === 'warn' ? 'led-warn' : 'led-on');
    railText = (stale ? 'stale ' : 'template ') + fmtUptime(age) + (stale ? '' : ' old');
    cardText = 'Node: template ' + fmtUptime(age) + ' old' + (err ? ' · ' + err : '');
  }
  for (const id of ['node-led', 'v-node-led']) {
    const el = document.getElementById(id);
    el.classList.remove('led-on', 'led-warn', 'led-bad', 'led-off');
    el.classList.add(cls);
  }
  document.getElementById('rail-node-text').textContent = railText;
  document.getElementById('v-node-text').textContent = cardText;
  const sub = document.getElementById('v-node-sub');
  sub.classList.toggle('warn', level === 'warn');
  sub.classList.toggle('bad', level === 'bad');
  const pill = document.getElementById('node-pill');
  pill.classList.toggle('show', level !== 'ok');
  pill.classList.toggle('bad', level === 'bad');
}

// Template policy (experimental). /stats carries the object only
// while the policy is on, so with it off the tile stays hidden and the page is
// as it was.
const POLICY_RULE_NAMES = {
  'tokens-runes': 'Runes',
  'tokens-olga': 'Olga',
  'parasite-cat21': 'CAT-21',
  'datacarrier': 'OP_RETURN',
  'txn-datacarrier-exceeded': 'OP_RETURN',
  'multi-op-return': 'Extra OP_RETURNs',
  'bare-datacarrier': 'Bare data',
  'txn-datacarrier-nonstandard': 'Script data',
  'bare-multisig': 'Bare multisig',
  'bare-pubkey': 'Bare pubkey',
  'witness-size': 'Large scripts',
  'script-size': 'Large scripts',
  'scriptcheck-size': 'Large scripts',
  'scriptpubkey-size': 'Large scripts',
  'scriptsig-size': 'Large scripts',
  'descendant': 'Descendants',
  'adopted': 'Set before restart',
};

// Merge rule tallies under their display names, largest first.
function policyByName(list) {
  const m = new Map();
  for (const r of list) {
    const name = POLICY_RULE_NAMES[r.rule] || r.rule;
    m.set(name, (m.get(name) || 0) + r.txs);
  }
  return [...m.entries()].sort((a, b) => b[1] - a[1]);
}

function policyRulesLine(el, list, emptyText, what) {
  const merged = policyByName(list);
  if (!merged.length) {
    el.textContent = emptyText;
    el.title = '';
    return;
  }
  const compact = new Intl.NumberFormat('en-US', { notation: 'compact', maximumFractionDigits: 1 });
  el.textContent = merged.slice(0, 2).map(([n, c]) => n + ' ' + compact.format(c)).join(' · ')
    + (merged.length > 2 ? ' · +' + (merged.length - 2) + ' more' : '');
  el.title = what + ', by the rule each broke:\n'
    + merged.map(([n, c]) => n + ': ' + c.toLocaleString()).join('\n');
}

// "/Satoshi:32.1.0/" -> "Core 32.1.0"; Knots adds its own "/Knots:..." part.
function policyNodeName(sub) {
  const knots = /Knots:([^/]+)/.exec(sub || '');
  if (knots) return 'Knots ' + knots[1];
  const core = /Satoshi:([^/]+)/.exec(sub || '');
  return core ? 'Core ' + core[1] : (sub || 'the node');
}

const txWord = n => n.toLocaleString() + (n === 1 ? ' tx' : ' txs');

function renderPolicy(d) {
  const p = d.template_policy;
  const card = document.getElementById('kpi-policy');
  card.hidden = !p;
  if (!p) return;
  const t = p.template, x = p.declined, all = p.declined_since_start, e = p.enforce;
  const share = (part, whole) => whole > 0 ? fmtPct(part / whole * 100) : '0%';
  const head = document.getElementById('v-policy-head');
  const led = document.getElementById('v-policy-led');
  const modeText = document.getElementById('v-policy-mode-text');
  const modeEl = document.getElementById('v-policy-mode');
  const rulesEl = document.getElementById('v-policy-rules');
  const tplEl = document.getElementById('v-policy-template');
  const sinceEl = document.getElementById('v-policy-since');
  const custom = p.non_default_rules.length
    ? 'Rules changed from the Knots 29.3 defaults: ' + p.non_default_rules.join(', ')
    : 'Rules: the Knots 29.3 defaults';
  const tplLine = 'Mining ' + txWord(t.txs);
  const atHeight = 'Template for height ' + p.height.toLocaleString() + '. ';
  tplEl.classList.remove('ok', 'warn');
  modeEl.classList.remove('warn');

  if (!e) {
    head.textContent = txWord(x.txs) + ' declined';
    head.title = 'Transactions in the template being mined that the rules would decline. Observe mode mines them anyway.';
    led.className = 'led led-off led-sm';
    modeText.textContent = 'Observing · mined anyway';
    modeEl.title = 'Observe mode: the pool records what the rules would decline and changes nothing. ' + custom;
    policyRulesLine(rulesEl, p.declined_by_rule, 'Nothing declined in this template', 'Declined in the template being mined');
    tplEl.textContent = tplLine + (x.txs ? ' · weight ' + share(x.weight, t.weight) + ' · fees ' + share(x.fees_sats, t.fees_sats) : '');
    tplEl.title = atHeight + 'The declined share of the template\'s weight and fees. The fee share is an upper bound on what enforcing would cost: the node would fill the space with other transactions.';
    sinceEl.textContent = 'Since start: ' + txWord(all.txs) + ' · '
      + (all.fees_sats / 1e8).toLocaleString('en-US', { maximumFractionDigits: 8 }) + ' BTC';
    sinceEl.title = 'Distinct transactions the rules would have declined since the pool started, and what they paid';
    return;
  }

  const node = policyNodeName(e.node);
  if (e.status === 'refused') {
    head.textContent = 'Not enforcing';
    head.title = 'Enforce mode stopped. The pool mines the node\'s templates as they are and has cancelled its fee deltas.';
    led.className = 'led led-warn led-sm';
    modeEl.classList.add('warn');
    modeText.textContent = 'Stopped: ' + (e.refused_reason || 'see the pool log');
    modeEl.title = 'Fix the node (on Knots, set blockprioritysize=0) and restart the pool.';
    policyRulesLine(rulesEl, p.declined_by_rule, 'Nothing declined in this template', 'Declined in the template being mined');
    tplEl.textContent = tplLine + (x.txs ? ' · ' + x.txs.toLocaleString() + ' declined' : '');
    tplEl.title = atHeight;
  } else {
    const starting = e.status === 'starting';
    head.textContent = txWord(e.deltas_active) + ' kept out';
    head.title = 'Declined mempool transactions the pool has deprioritised on the node, so its templates leave them out. '
      + 'The deltas are node-global: anything else that builds blocks from this node gets the same filter.';
    led.className = 'led ' + (starting ? 'led-warn' : 'led-on') + ' led-sm';
    modeText.textContent = (starting ? 'Starting on ' : 'Enforcing on ') + node
      + (e.rawtx ? '' : ' · no rawtx feed');
    modeEl.title = (e.rawtx
      ? 'New mempool transactions are classified as they arrive (ZMQ rawtx), with a full mempool sweep every 5 minutes. '
      : 'No [zmq] rawtx_endpoint: new transactions are found by a mempool sweep every 30 s, so more templates get held. ')
      + custom;
    policyRulesLine(rulesEl, e.kept_out_by_rule, starting ? 'Sweeping the mempool…' : 'Nothing to keep out', 'Kept out of templates');
    if (x.txs) {
      tplEl.textContent = tplLine + ' · ' + x.txs.toLocaleString() + ' declined';
      tplEl.classList.add('warn');
      tplEl.title = atHeight + 'The newest template still holds declined transactions. The pool keeps miners on the previous job for up to 30 s while deltas take effect, then mines the template as it is.';
    } else {
      tplEl.textContent = tplLine + ' · clean';
      tplEl.classList.add('ok');
      tplEl.title = atHeight + 'The template being mined holds no transaction the rules decline';
    }
  }
  const refused = e.deltas_refused_total || 0;
  sinceEl.textContent = e.templates_held_total.toLocaleString() + ' held · '
    + e.dirty_tip_jobs_total.toLocaleString() + ' mined dirty'
    + (refused ? ' · ' + refused.toLocaleString() + ' refused' : '');
  sinceEl.title = 'Since the pool started. Held: a template that still held a declined transaction was not mined (miners kept the previous job, for at most 30 s). '
    + 'Mined dirty: at a new tip, the template still held a declined transaction and was mined as it was, so miners kept working with every payment in it; that transaction could reach a block.\n'
    + 'Deltas set: ' + e.deltas_set_total.toLocaleString()
    + ' · cancelled (left the mempool unmined): ' + e.deltas_cancelled_total.toLocaleString()
    + ' · ignored by the node: ' + e.delta_ignored_total.toLocaleString()
    + ' · refused by the node (included, for example dust outputs): ' + refused.toLocaleString();
}

// Stats database health: the pool keeps mining without it, so the only sign
// of a broken store would otherwise be a found block missing after a restart.
let storeError = '';
let poolStart = 0;
let recheckAddress = false;
function renderStore(d) {
  const pill = document.getElementById('store-pill');
  const err = d.stats_store_error || '';
  // A page left open across a pool restart has to look again at whether the
  // payout address is known and valid. Repeats until the fetch works.
  // Uptime alone can miss a restart that falls between two polls; the start
  // time it implies cannot. The margin absorbs rounding and slow responses.
  const start = Date.now() / 1000 - d.uptime_secs;
  if (err !== storeError || Math.abs(start - poolStart) > 3) recheckAddress = true;
  // While the warning shows, a save from another device can settle it.
  if (document.getElementById('address-pill').classList.contains('show')) recheckAddress = true;
  storeError = err;
  poolStart = start;
  if (recheckAddress) recheckAddressState();
  pill.classList.toggle('show', !!err);
  pill.title = err
    ? 'The stats database is not saving (' + err + '). Mining continues, but found blocks, the round, best shares and a newly saved payout address will not survive a restart until it is fixed. Click for what to check.'
    : '';
}

// ── Stats refresh ────────────────────────────────────────────────────────────
async function refresh() {
  try {
    const resp = await fetch('/stats');
    if (!resp.ok) return;
    const d = await resp.json();

    const reported10m = d.total_hashrate_10m || 0;
    const reported3h  = d.total_hashrate_3h  || 0;

    document.getElementById('v-reported-current').textContent = fmtHr(reported10m, false);
    document.getElementById('v-reported-3h').textContent = '3h avg: ' + fmtHr(reported3h, false);
    document.getElementById('v-reported-24h').textContent = '24h avg: ' + fmtHr(d.total_hashrate_24h || 0, false);

    updateProbability(d.total_hashrate_10m || 0, d.network_hashrate_hps || 0);

    document.getElementById('v-miners').textContent = d.connected_miners;

    // Flash on new block height
    if (d.current_height !== lastBlockHeight) {
      const heightEl = document.getElementById('v-height');
      heightEl.classList.remove('block-new');
      // Trigger reflow to restart animation
      void heightEl.offsetWidth;
      heightEl.classList.add('block-new');
      lastBlockHeight = d.current_height;
    }
    document.getElementById('v-height').textContent = d.current_height.toLocaleString();
    document.getElementById('rail-height').textContent = d.current_height.toLocaleString();
    if (d.current_block_transaction_count != null) {
      document.getElementById('v-block-transaction-count').textContent = 'Txs: ' + d.current_block_transaction_count.toLocaleString();
    }
    if (d.current_coinbase_value) {
      const btc = d.current_coinbase_value / 1e8;
      document.getElementById('v-block-reward').textContent = 'Reward: ' + btc.toFixed(8) + ' BTC';
    }
    const nowSec = Math.floor(Date.now() / 1000);
    renderRound(d, nowSec);
    renderBlocks(d, nowSec);
    renderNode(d);
    renderStore(d);
    renderPolicy(d);
    document.getElementById('v-best-share').textContent = fmtDiff(d.best_share_difficulty);
    document.getElementById('v-session-best-share').textContent = fmtDiff(d.session_best_share_difficulty);
    document.getElementById('v-best-over-network').textContent = d.network_difficulty > 0 ? fmtPct(d.best_share_difficulty / d.network_difficulty * 100) : '—';

    // Network section (human-readable hashrate + difficulty + next-adjustment ETA)
    document.getElementById('v-net-hashrate').textContent = fmtHr(d.network_hashrate_hps || 0, false);
    document.getElementById('v-net-diff').textContent = 'Diff: ' + fmtDiff(d.network_difficulty || 0);
    document.getElementById('v-net-next-adj').textContent = fmtNextAdjustment(d.current_height || 0);
    const adj = fmtAdjustmentPct(d.est_difficulty_change_pct);
    const adjEl = document.getElementById('v-net-adj-pct');
    adjEl.textContent = 'Est. move: ' + adj.text;
    adjEl.style.color = adj.color;
    document.getElementById('v-session-best-hashrate').textContent = fmtHr(d.session_best_hashrate_hps, false);
    document.getElementById('v-best-hashrate').textContent = fmtHr(d.best_hashrate_hps, false);
    document.getElementById('server-uptime').textContent = 'Uptime ' + fmtUptime(d.uptime_secs);

    const total = d.shares_accepted + d.shares_rejected;
    const rejectPct = total > 0 ? (d.shares_rejected / total * 100).toFixed(1) : '0.0';
    const staleTotal = Array.isArray(d.worker_states) ? d.worker_states.reduce((sum, w) => sum + (w.shares_stale || 0), 0) : 0;
    const stalePct = total > 0 ? (staleTotal / total * 100).toFixed(1) : '0.0';
    const reasonTotals = {};
    (Array.isArray(d.worker_states) ? d.worker_states : []).forEach(w => {
      Object.entries(w.reject_reasons || {}).forEach(([r, n]) => {
        reasonTotals[r] = (reasonTotals[r] || 0) + n;
      });
    });
    const otherReasons = Object.entries(reasonTotals)
      .filter(([r, n]) => r !== 'stale' && n > 0)
      .sort((a, b) => b[1] - a[1])
      .map(([r, n]) => `${rejectLabel(r)}: ${n.toLocaleString()}`)
      .join(' · ');

    document.getElementById('v-reject-rate').textContent = `${d.shares_rejected.toLocaleString()} (${rejectPct}%)`;
    document.getElementById('v-stale-rate').textContent =
      `Stale: ${staleTotal.toLocaleString()} (${stalePct}%)` + (otherReasons ? ` · ${otherReasons}` : '');

    const workers = Array.isArray(d.worker_states) ? d.worker_states : [];
    const onlineCount = workers.filter(w => w.online).length;
    const offlineCount = workers.filter(w => !w.online).length;
    const nowSecKpi = Math.floor(Date.now() / 1000);
    const degradedCount = workers.filter(w => isDegraded(w, nowSecKpi)).length;

    document.getElementById('v-workers-online').textContent = 'Online: ' + onlineCount;
    document.getElementById('v-workers-offline').textContent = 'Offline: ' + offlineCount;
    document.getElementById('v-workers-degraded').textContent = 'Degraded: ' + degradedCount;

    // Reject health: count the workers that need a look, and name the worst
    // one on the Rejects card so it can be found without opening the table.
    const health = workers.map(w => ({ w, h: rejectHealth(w, nowSecKpi) }));
    const flagged = health.filter(x => x.h.level === 'watch' || x.h.level === 'act');
    const worst = health
      .filter(x => x.h.level !== 'ok')
      .sort((a, b) => HEALTH_RANK[b.h.level] - HEALTH_RANK[a.h.level])[0];
    const levelCls = lv => (lv === 'act' ? 'bad' : lv === 'watch' ? 'warn' : '');
    const rejEl = document.getElementById('v-workers-rejecting');
    rejEl.textContent = 'Rejecting: ' + flagged.length;
    rejEl.className = flagged.length ? levelCls(worst.h.level) : '';
    document.getElementById('v-reject-rate').className = 'val ' + levelCls(worst ? worst.h.level : 'ok');
    const healthEl = document.getElementById('v-reject-health');
    if (worst) {
      const name = worst.w.worker.includes('.') ? worst.w.worker.split('.')[1] : worst.w.worker;
      const more = flagged.length > 1 ? ' (+' + (flagged.length - 1) + ' more)' : '';
      healthEl.textContent = name + ': ' + worst.h.text + more;
      healthEl.title = worst.h.title + ' · click for what it means';
      healthEl.className = 'sub trunc ' + levelCls(worst.h.level);
      healthEl.hidden = false;
    } else {
      healthEl.textContent = '';
      healthEl.title = '';
      healthEl.className = 'sub trunc';
      healthEl.hidden = true;
    }

    // Workers table. Rows are built with DOM calls and textContent, never
    // from HTML strings: worker names are miner-supplied, and building nodes
    // means there is no escaping step to get wrong or forget.
    const tbody = document.getElementById('workers-tbody');
    const rows = [];
    if (workers.length === 0) {
      const tr = document.createElement('tr');
      const td = cell('No connected workers', 'empty-row');
      td.colSpan = 12;
      tr.appendChild(td);
      rows.push(tr);
    } else {
      workers
        .sort((a, b) => b.hashrate_60s_hps - a.hashrate_60s_hps)
        .forEach(w => {
          const workerName = w.worker.includes('.') ? w.worker.split('.')[1] : w.worker;
          const nowSec = Math.floor(Date.now() / 1000);
          const lastShareAgo = w.last_submit_ts > 0 ? fmtUptime(nowSec - w.last_submit_ts) : '—';
          const uptime = w.connected_ts > 0 ? fmtUptime(nowSec - w.connected_ts) : '—';
          const mode = (w.protocol || 'sv1').toUpperCase();
          const led = workerLed(w, nowSec);

          const ledCell = cell('', 'col-led');
          const dot = document.createElement('span');
          dot.className = 'led ' + led.cls;
          dot.title = led.title;
          ledCell.appendChild(dot);

          const tr = document.createElement('tr');
          [
            workerCell(w.worker, workerName),
            ledCell,
            cell(mode),
            cell(fmtDiff(w.current_vardiff)),
            cell(fmtHr(w.hashrate_60s_hps, false)),
            cell(fmtHr(w.hashrate_3h_hps, false)),
            cell(fmtHr(w.hashrate_24h_hps, false)),
            cell(w.shares_accepted.toLocaleString()),
            rejectCell(w, nowSec),
            cell(fmtDiff(w.best_share_difficulty)),
            cell(lastShareAgo),
            cell(uptime),
          ].forEach(td => tr.appendChild(td));
          rows.push(tr);
          const panel = devicePanels.get(w.worker);
          if (panel) {
            panel.worker = w;
            rows.push(panel.row);
          }
        });
    }
    // A worker that left the list takes its panel with it.
    const listed = new Set(workers.map(w => w.worker));
    [...devicePanels.keys()].filter(k => !listed.has(k)).forEach(k => devicePanels.delete(k));
    // The rows are new elements, so a name that had keyboard focus needs it back.
    const focused = document.activeElement && document.activeElement.dataset.worker;
    tbody.replaceChildren(...rows);
    if (focused !== undefined) {
      const btn = [...tbody.querySelectorAll('.worker-btn')].find(b => b.dataset.worker === focused);
      if (btn) btn.focus({ preventScroll: true });
    }
    devicePanels.forEach(loadDevice);

    document.getElementById('last-updated').textContent = 'Updated ' + new Date().toLocaleTimeString([], { hour: '2-digit', minute: '2-digit', second: '2-digit', hourCycle: 'h23' });
    lastStatsOk = Date.now();
  } catch (e) {
    console.error('Dashboard refresh error:', e);
  }
  updateConnLed();
}

// ── Miner-reported stats ─────────────────────────────────────────────────────
// Open panels by full worker name. The row element is kept across refreshes, so
// a panel stays open and does not slide in again. A device is asked only while
// its panel is open.
const devicePanels = new Map();

function make(tag, cls, text) {
  const node = document.createElement(tag);
  if (cls) node.className = cls;
  if (text !== undefined) node.textContent = text;
  return node;
}

function workerCell(worker, label) {
  const td = cell('');
  const btn = make('button', 'worker-btn', label);
  btn.type = 'button';
  btn.dataset.worker = worker;
  btn.title = 'Show what this miner reports about itself';
  btn.setAttribute('aria-expanded', String(devicePanels.has(worker)));
  btn.addEventListener('click', () => toggleDevice(worker, btn));
  td.appendChild(btn);
  return td;
}

function toggleDevice(worker, btn) {
  const open = devicePanels.get(worker);
  btn.setAttribute('aria-expanded', String(!open));
  if (open) {
    devicePanels.delete(worker);
    open.slide.classList.remove('open');
    // Removed after the slide; a refresh in between drops it sooner.
    setTimeout(() => open.row.remove(), 250);
    return;
  }
  const row = make('tr', 'device-row');
  const td = make('td');
  td.colSpan = 12;
  const slide = make('div', 'device-slide');
  const body = make('div', 'device-clip');
  slide.appendChild(body);
  td.appendChild(slide);
  row.appendChild(td);
  const panel = { row, slide, body, worker: { worker }, loading: false };
  showDeviceMessage(panel, 'Asking the miner…');
  devicePanels.set(worker, panel);
  const workerRow = btn.closest('tr');
  // A panel still sliding shut is replaced, not doubled.
  if (workerRow.nextSibling && workerRow.nextSibling.classList.contains('device-row')) workerRow.nextSibling.remove();
  workerRow.after(row);
  row.offsetHeight; // lay it out closed first, so opening it slides
  slide.classList.add('open');
  loadDevice(panel);
}

async function loadDevice(panel) {
  if (panel.loading) return;
  panel.loading = true;
  try {
    const resp = await fetch('/api/worker-device?worker=' + encodeURIComponent(panel.worker.worker));
    if (!resp.ok) throw new Error('HTTP ' + resp.status);
    showDevices(panel, (await resp.json()).devices);
  } catch (e) {
    showDeviceMessage(panel, 'The pool did not answer.');
  } finally {
    panel.loading = false;
  }
}

const DEVICE_ERRORS = {
  not_local: 'This miner is not on a private network address, so the pool does not contact it.',
  no_answer: 'The miner did not answer. Behind Docker or another router the pool cannot see its real address.',
  unsupported: 'This miner does not offer stats the pool can read. AxeOS-based and Avalon miners are supported.',
};

function showDeviceMessage(panel, text) {
  const box = make('div', 'device');
  box.appendChild(make('p', 'device-msg', text));
  panel.body.replaceChildren(box);
}

function showDevices(panel, devices) {
  if (!devices.length) {
    showDeviceMessage(panel, 'This miner is offline.');
    return;
  }
  panel.body.replaceChildren(...devices.map(d => {
    const box = make('div', 'device');
    if (!d.stats) {
      box.appendChild(make('p', 'device-msg', (devices.length > 1 ? d.address + ': ' : '') + (DEVICE_ERRORS[d.error] || 'No stats.')));
      return box;
    }
    const s = d.stats;
    const head = make('div', 'device-head');
    head.appendChild(make('strong', null, s.model || 'Miner'));
    if (s.firmware) head.appendChild(make('span', null, s.firmware));
    const link = make('a', null, 'Open miner page \u2197');
    link.href = 'http://' + (d.address.includes(':') ? '[' + d.address + ']' : d.address) + '/';
    link.target = '_blank';
    link.rel = 'noopener noreferrer';
    head.appendChild(link);
    box.appendChild(head);

    const vals = make('dl', 'device-vals');
    const add = (label, value, title) => {
      const item = make('div');
      if (title) item.title = title;
      item.appendChild(make('dt', null, label));
      item.appendChild(make('dd', null, value));
      vals.appendChild(item);
    };
    const averaged = s.hashrate_avg_hps !== null;
    const reported = averaged ? s.hashrate_avg_hps : s.hashrate_hps;
    const span = !averaged ? 'now' : s.hashrate_avg_secs >= 3600 ? Math.round(s.hashrate_avg_secs / 3600) + 'h' : Math.round(s.hashrate_avg_secs / 60) + 'm';
    add('Miner says (' + span + ')', fmtHr(reported, false), 'Hashrate the miner measures itself');
    // The pool's figure covers every device under the name, so with several
    // there is nothing to set beside one of them.
    if (devices.length === 1) add('From shares (3h)', fmtHr(panel.worker.hashrate_3h_hps || 0, false), 'Hashrate the pool works out from accepted shares. Luck moves it a few percent either way; it fills up over the first three hours.');
    if (s.temp_c !== null) {
      const max = s.temp_max_c !== null ? ' · max ' + Math.round(s.temp_max_c) + ' °C' : '';
      add('Chip temp', Math.round(s.temp_c) + ' °C' + max, max ? 'Average over the chips, and the hottest one' : '');
    }
    if (s.vr_temp_c !== null) add('Regulator', Math.round(s.vr_temp_c) + ' °C', 'Voltage regulator temperature');
    if (s.fan_pct !== null || s.fan_rpm !== null) {
      add('Fan', [s.fan_pct !== null ? Math.round(s.fan_pct) + '%' : null, s.fan_rpm !== null ? Math.round(s.fan_rpm).toLocaleString() + ' rpm' : null].filter(Boolean).join(' · '));
    }
    if (s.power_w !== null) {
      add('Power', s.power_w.toFixed(1) + ' W');
      if (reported > 0) add('Efficiency', (s.power_w / (reported / 1e12)).toFixed(1) + ' J/TH', 'Power now over the hashrate the miner reports');
    }
    if (s.frequency_mhz !== null) add('Frequency', Math.round(s.frequency_mhz) + ' MHz');
    if (s.core_voltage_mv !== null) add('Core voltage', Math.round(s.core_voltage_mv) + ' mV');
    if (s.wifi_rssi_dbm !== null) add('Wi-Fi', Math.round(s.wifi_rssi_dbm) + ' dBm');
    if (s.uptime_secs !== null) add('Miner uptime', fmtUptime(s.uptime_secs));
    box.appendChild(vals);
    return box;
  }));
}

const REJECT_LABELS = {
  stale: 'Stale',
  duplicate: 'Duplicate',
  low_difficulty: 'Low diff',
  job_not_found: 'Unknown job',
  bad_extranonce: 'Bad extranonce',
  invalid: 'Invalid',
};

function rejectLabel(reason) {
  return REJECT_LABELS[reason] || reason;
}

// Reject count plus, when the worker needs a look or has just recovered, a
// tag saying why (see rejectHealth).
function rejectCell(w, nowSec) {
  const td = cell(w.shares_rejected.toLocaleString(), null, rejectBreakdown(w));
  const h = rejectHealth(w, nowSec);
  if (h.level !== 'ok') {
    const tag = document.createElement('span');
    tag.className = 'rj-tag ' + (h.level === 'act' ? 'bad' : h.level === 'watch' ? 'warn' : 'recovered');
    tag.textContent = h.text;
    tag.title = h.title;
    td.appendChild(tag);
  }
  return td;
}

function rejectBreakdown(w) {
  const parts = Object.entries(w.reject_reasons || {})
    .filter(([, n]) => n > 0)
    .sort((a, b) => b[1] - a[1])
    .map(([r, n]) => `${rejectLabel(r)}: ${n.toLocaleString()}`);
  return parts.length ? parts.join(', ') : 'No rejects';
}

function fmtOdds(p) {
  if (p <= 0) return '—';
  const inv = Math.round(1 / p);
  if (inv >= 1e9)  return '1 in ' + (inv / 1e9).toFixed(1) + 'B';
  if (inv >= 1e6)  return '1 in ' + (inv / 1e6).toFixed(2) + 'M';
  if (inv >= 1e3)  return '1 in ' + (inv / 1e3).toFixed(1) + 'K';
  return '1 in ' + inv.toLocaleString();
}

// Mean time to a block at the current hashrate, as words. "1 in 492 per
// year" is exact but hard to feel; "about 490 years" is the same number.
function fmtWait(secs) {
  const years = secs / (365.25 * 86400);
  if (years >= 1) return 'about ' + Number(years.toPrecision(3)).toLocaleString() + ' years';
  const days = secs / 86400;
  if (days >= 60) return 'about ' + Math.round(days / 30.44) + ' months';
  if (days >= 2) return 'about ' + Math.round(days) + ' days';
  return 'about ' + Math.max(1, Math.round(secs / 3600)) + ' hours';
}
// Last computed expected wait, reused by the empty last-block card.
let lastExpectedWait = '';

function updateProbability(ourHps, netHps) {
  const el = id => document.getElementById(id);
  if (!ourHps || !netHps || netHps === 0) {
    el('v-prob-daily').textContent   = 'Daily: —';
    el('v-prob-monthly').textContent = 'Monthly: —';
    el('v-prob-yearly').textContent  = 'Expected wait: —';
    el('v-prob-powerball').textContent = 'vs Powerball: —';
    lastExpectedWait = '';
    return;
  }
  // Probability of finding a block per block (~10 min)
  const pBlock = ourHps / netHps;
  // Blocks per period
  const blocksPerDay   = 144;
  const blocksPerMonth = blocksPerDay * 30;
  // P(at least one block in N blocks) = 1 - (1 - pBlock)^N
  const pDaily   = 1 - Math.pow(1 - pBlock, blocksPerDay);
  const pMonthly = 1 - Math.pow(1 - pBlock, blocksPerMonth);
  // Powerball jackpot: 1 in 292,201,338 per ticket
  const pPowerball = 1 / 292201338;
  const ratio = pDaily / pPowerball;
  const vsText = ratio >= 1
    ? (ratio.toFixed(1) + '× better than Powerball (per day vs per draw)')
    : ((1 / ratio).toFixed(1) + '× worse than Powerball (per day vs per draw)');

  // Mean blocks until ours is 1/pBlock, at ~10 minutes each.
  lastExpectedWait = fmtWait(600 / pBlock);

  el('v-prob-daily').textContent   = 'Daily: '   + fmtOdds(pDaily);
  el('v-prob-monthly').textContent = 'Monthly: ' + fmtOdds(pMonthly);
  el('v-prob-yearly').textContent  = 'Expected wait: ' + lastExpectedWait;
  el('v-prob-powerball').textContent = vsText;
}

function attachTimeframeSelector() {
  const select = document.getElementById('timeframe-select');
  select.addEventListener('change', () => {
    selectedWindow = select.value;
    loadChart(selectedWindow);
  });
}

/// A table cell with text content (never markup), optional class and title.
function cell(text, cls, title) {
  const td = document.createElement('td');
  td.textContent = text;
  if (cls) td.className = cls;
  if (title) td.title = title;
  return td;
}

const PAIR_KEY = 'btcPair';
const PAIRS = ['USD', 'EUR', 'GBP', 'CAD', 'AUD', 'CHF', 'JPY'];
function currentPair() {
  try {
    const p = localStorage.getItem(PAIR_KEY);
    return PAIRS.includes(p) ? p : 'USD';
  } catch (_) { return 'USD'; }
}

let lastBtcPrice = null;
async function fetchBtcPrice() {
  const pair = currentPair();
  try {
    const vs = pair.toLowerCase();
    const resp = await fetch('https://api.coingecko.com/api/v3/simple/price?ids=bitcoin&vs_currencies=' + vs + '&include_24hr_change=true');
    if (!resp.ok) return;
    const data = await resp.json();
    if (pair !== currentPair()) return; // pair switched while the fetch was in flight
    const price = data?.bitcoin?.[vs];
    const change = data?.bitcoin?.[vs + '_24h_change'];
    if (price != null) {
      const el = document.getElementById('v-btc-price-num');
      el.textContent = new Intl.NumberFormat(undefined, {
        style: 'currency', currency: pair, maximumFractionDigits: 0,
      }).format(price);
      if (lastBtcPrice != null && price !== lastBtcPrice) {
        el.classList.remove('price-up', 'price-down');
        void el.offsetWidth; // restart the animation
        el.classList.add(price > lastBtcPrice ? 'price-up' : 'price-down');
      }
      lastBtcPrice = price;
    }
    if (change != null) {
      const chEl = document.getElementById('v-btc-change');
      chEl.textContent = (change >= 0 ? '+' : '') + change.toFixed(2) + '% (24h)';
      chEl.classList.remove('ok', 'bad');
      chEl.classList.add(change >= 0 ? 'ok' : 'bad');
    }
  } catch (_) {}
}

const pairSelect = document.getElementById('pair-select');
pairSelect.value = currentPair();
pairSelect.addEventListener('change', () => {
  try { localStorage.setItem(PAIR_KEY, pairSelect.value); } catch (_) {}
  lastBtcPrice = null; // a currency switch is not a price move; don't pulse
  fetchBtcPrice();
});

// ── Settings page ────────────────────────────────────────────────────────────
function updateNetBadge(network) {
  const badge = document.getElementById('net-badge');
  if (network && network !== 'mainnet') {
    badge.textContent = network;
    badge.hidden = false;
  } else {
    badge.hidden = true;
  }
}

// The payout address warnings: pills and banners, without touching the form.
function showAddressState(s) {
  document.getElementById('settings-paused').hidden = s.address_valid;
  document.getElementById('paused-pill').classList.toggle('show', !s.address_valid);
  // With no usable address at all, "mining paused" is the message.
  const unknown = !!s.saved_address_error && s.address_valid;
  document.getElementById('settings-address-unknown').hidden = !unknown;
  document.getElementById('address-pill').classList.toggle('show', unknown);
  document.getElementById('settings-address-advice').textContent = s.editable
    ? 'In use now: ' + s.coinbase_address + '. If that is not the one you want, enter the right one and save.'
    : 'In use now: ' + s.coinbase_address + '. Editing is disabled here, so if that is not the one you want, change it in config.toml and restart the pool.';
}

async function recheckAddressState() {
  try {
    const resp = await fetch('/api/settings');
    if (!resp.ok) return;
    showAddressState(await resp.json());
    recheckAddress = false;
  } catch (e) {
    console.error('Settings fetch error:', e);
  }
}

async function loadSettings() {
  try {
    const resp = await fetch('/api/settings');
    if (!resp.ok) return;
    const s = await resp.json();
    document.getElementById('set-address').value = s.coinbase_address;
    document.getElementById('set-network').value = s.network;
    updateNetBadge(s.network);
    showAddressState(s);
    const note = document.getElementById('settings-persist-note');
    note.textContent = '';
    if (!s.editable) {
      document.getElementById('set-address').disabled = true;
      document.getElementById('settings-save').disabled = true;
      note.textContent = 'Editing is disabled ([metrics] allow_runtime_settings = false).';
    } else if (!s.persisted) {
      note.textContent = storeError
        ? 'The stats database could not be opened, so changes apply until the next restart only.'
        : 'No stats database is configured, so changes apply until the next restart only.';
    }
  } catch (e) {
    console.error('Settings fetch error:', e);
  }
}

document.getElementById('settings-form').addEventListener('submit', async ev => {
  ev.preventDefault();
  const msg = document.getElementById('settings-msg');
  const btn = document.getElementById('settings-save');
  btn.disabled = true;
  msg.textContent = 'Saving…';
  msg.style.color = 'var(--muted)';
  try {
    const resp = await fetch('/api/settings', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
        coinbase_address: document.getElementById('set-address').value.trim(),
      }),
    });
    const body = await resp.json();
    if (resp.ok && body.ok) {
      msg.textContent = body.persisted
        ? 'Saved — new jobs pay this address.'
        : 'Applied, but not saved to the stats database. New jobs pay this address, but a restart may bring the old one back.';
      msg.style.color = 'var(--ok)';
      document.getElementById('settings-paused').hidden = true;
      document.getElementById('paused-pill').classList.remove('show');
      document.getElementById('settings-address-unknown').hidden = true;
      document.getElementById('address-pill').classList.remove('show');
    } else {
      msg.textContent = body.error || ('Save failed (HTTP ' + resp.status + ')');
      msg.style.color = 'var(--bad)';
    }
  } catch (e) {
    msg.textContent = 'Save failed: ' + e;
    msg.style.color = 'var(--bad)';
  } finally {
    btn.disabled = false;
  }
});

// ── Scroll spy for the rail nav ──────────────────────────────────────────────
// Position-based: the active link is the last section whose top has scrolled
// above a threshold near the top of the viewport. Robust for short sections and
// the final section (which an IntersectionObserver band can miss).
const navLinks = Array.from(document.querySelectorAll('#rail-nav a[data-section]'));
function updateActiveNav() {
  let current = navLinks[0];
  for (const link of navLinks) {
    const sec = document.getElementById(link.dataset.section);
    if (sec && sec.getBoundingClientRect().top <= 140) current = link;
  }
  navLinks.forEach(l => l.classList.toggle('active', l === current));
}
window.addEventListener('scroll', updateActiveNav, { passive: true });
window.addEventListener('resize', updateActiveNav);
// Immediate feedback on click (before the smooth-scroll settles).
navLinks.forEach(l => l.addEventListener('click', () => {
  navLinks.forEach(x => x.classList.remove('active'));
  l.classList.add('active');
}));
updateActiveNav();

// ── Settings modal ───────────────────────────────────────────────────────────
const settingsModal = document.getElementById('settings-modal');
function openSettings() { loadSettings(); settingsModal.showModal(); }
document.getElementById('open-settings').addEventListener('click', openSettings);
document.getElementById('paused-pill').addEventListener('click', openSettings);
document.getElementById('address-pill').addEventListener('click', openSettings);
document.getElementById('node-pill').addEventListener('click', () => {
  document.getElementById('network').scrollIntoView({ behavior: 'smooth' });
});
document.getElementById('close-settings').addEventListener('click', () => settingsModal.close());
// Click on the backdrop (outside the dialog content) closes it.
settingsModal.addEventListener('click', e => { if (e.target === settingsModal) settingsModal.close(); });

// ── Connect modal ─────────────────────────────────────────────────────────────
const connectModal = document.getElementById('connect-modal');
async function openConnect() {
  try {
    const resp = await fetch('/api/info');
    if (resp.ok) {
      const i = await resp.json();
      const host = window.location.hostname || 'your-pool-host';
      document.getElementById('connect-url').value = 'stratum+tcp://' + host + ':' + i.stratum_port;
      document.getElementById('connect-proto').textContent = i.sv2_enabled
        ? 'Stratum V1 and V2 (Noise-encrypted) are auto-detected on this one port — point any miner here.'
        : 'Stratum V1 on this port (SV2 is disabled in this pool’s config).';
      document.getElementById('connect-address').textContent = i.coinbase_address || '—';
      document.getElementById('connect-authority-field').hidden = !i.sv2_authority_pubkey;
      document.getElementById('connect-authority').value = i.sv2_authority_pubkey || '—';
      document.getElementById('connect-version').textContent = 'v' + i.version;
      document.getElementById('connect-network').textContent = i.network;
    }
  } catch (e) { console.error('Info fetch error:', e); }
  connectModal.showModal();
}
document.getElementById('open-connect').addEventListener('click', openConnect);
document.getElementById('close-connect').addEventListener('click', () => connectModal.close());
connectModal.addEventListener('click', e => { if (e.target === connectModal) connectModal.close(); });
function wireCopy(inputId, btnId) {
  document.getElementById(btnId).addEventListener('click', () => {
    const el = document.getElementById(inputId);
    const btn = document.getElementById(btnId);
    const done = ok => { const p = btn.textContent; btn.textContent = ok ? 'Copied' : 'Copy manually'; setTimeout(() => btn.textContent = p, 1500); };
    // navigator.clipboard only exists in secure contexts (HTTPS/localhost);
    // this dashboard is usually plain HTTP on the LAN, so fall back to
    // selecting the text and execCommand('copy'). The selection is left in
    // place so a manual Ctrl/Cmd+C works if even that fails.
    const legacy = () => {
      el.focus(); el.select(); el.setSelectionRange(0, el.value.length);
      let ok = false;
      try { ok = document.execCommand('copy'); } catch (e) { ok = false; }
      done(ok);
    };
    if (navigator.clipboard && window.isSecureContext) navigator.clipboard.writeText(el.value).then(() => done(true)).catch(legacy);
    else legacy();
  });
}
wireCopy('connect-url', 'connect-copy');
wireCopy('connect-authority', 'connect-authority-copy');
// Jump from Connect → Settings to edit the payout address.
document.getElementById('connect-to-settings').addEventListener('click', e => {
  e.preventDefault(); connectModal.close(); openSettings();
});

// Pool-wide J/TH. The pool asks the miners for this, so only while the page is
// in view. The card stays hidden until at least one miner can be read.
async function loadEfficiency() {
  if (document.hidden) return;
  let e;
  try {
    const resp = await fetch('/api/efficiency');
    if (!resp.ok) return;
    e = await resp.json();
  } catch (_) {
    return;
  }
  document.getElementById('kpi-efficiency').hidden = e.j_per_th === null;
  if (e.j_per_th === null) return;
  const measured = Math.round(100 * e.measured_hps / (e.measured_hps + e.estimated_hps));
  const about = e.estimated_hps > 0 ? '~' : '';
  document.getElementById('v-efficiency').textContent = about + e.j_per_th.toFixed(1) + ' J/TH';
  document.getElementById('v-efficiency-power').textContent = 'Power: ' + about + Math.round(e.power_w).toLocaleString() + ' W';
  document.getElementById('v-efficiency-source').textContent =
    e.estimated_hps <= 0 ? 'Reported by the miners' : e.measured_hps <= 0 ? 'Estimated' : measured + '% measured, ' + (100 - measured) + '% estimated';
  const missing = document.getElementById('v-efficiency-missing');
  missing.hidden = e.not_counted === 0;
  missing.textContent = e.not_counted + (e.not_counted === 1 ? ' miner' : ' miners') + ' not counted';
}

attachTimeframeSelector();
if (chartCollapsed()) {
  applyChartCollapsed(true);
} else {
  loadChart(DEFAULT_WINDOW);
}
updateConnLed();
refresh();
loadSettings();
fetchBtcPrice();
loadEfficiency();
setInterval(refresh, 10000);
setInterval(loadEfficiency, 60000);
document.addEventListener('visibilitychange', loadEfficiency);
// Re-evaluate the connectivity LED between refreshes so it goes stale on its
// own even if refresh() stops landing (server down, tab throttled, etc.).
setInterval(updateConnLed, 5000);
setInterval(() => { if (!chartCollapsed()) loadChart(selectedWindow); }, 60000);
setInterval(fetchBtcPrice, 60000);
</script>
</body>
</html>"##
);

#[cfg(test)]
mod tests {
    use super::{authority_host, check_mutation_origin, DASHBOARD_CSP, DASHBOARD_HTML};
    use axum::http::{header, HeaderMap, HeaderValue};
    use std::collections::HashSet;

    fn headers(host: Option<&str>, origin: Option<&str>) -> HeaderMap {
        let mut h = HeaderMap::new();
        if let Some(host) = host {
            h.insert(header::HOST, HeaderValue::from_str(host).unwrap());
        }
        if let Some(origin) = origin {
            h.insert(header::ORIGIN, HeaderValue::from_str(origin).unwrap());
        }
        h
    }

    #[test]
    fn with_gaps_breaks_the_line_only_across_real_downtime() {
        use super::with_gaps;
        // Ten-minute cadence with one late tick: no break.
        let steady = vec![(0, 1.0), (600, 2.0), (1500, 3.0)];
        assert_eq!(
            with_gaps(steady, 1500),
            vec![(0, Some(1.0)), (600, Some(2.0)), (1500, Some(3.0))]
        );

        // An hour with nothing recorded: a null midway, so ECharts leaves a
        // gap between the shutdown sample and the first sample after boot.
        let restart = vec![(0, 5.0), (600, 5.0), (4200, 4.0)];
        assert_eq!(
            with_gaps(restart, 1500),
            vec![
                (0, Some(5.0)),
                (600, Some(5.0)),
                (2400, None),
                (4200, Some(4.0))
            ]
        );

        // A recorded zero is data (pool up, miners gone), never a gap.
        let miners_down = vec![(0, 5.0), (600, 0.0), (1200, 0.0)];
        assert!(with_gaps(miners_down, 1500)
            .iter()
            .all(|(_, v)| v.is_some()));

        assert!(with_gaps(vec![], 1500).is_empty());
        assert_eq!(with_gaps(vec![(7, 1.0)], 1500), vec![(7, Some(1.0))]);
    }

    #[test]
    fn authority_host_strips_port_brackets_and_case() {
        assert_eq!(
            authority_host("192.168.1.5:9090").as_deref(),
            Some("192.168.1.5")
        );
        assert_eq!(authority_host("[::1]:9090").as_deref(), Some("::1"));
        assert_eq!(authority_host("[fe80::1]").as_deref(), Some("fe80::1"));
        assert_eq!(authority_host("::1").as_deref(), Some("::1"));
        assert_eq!(
            authority_host("Umbrel.Local:9090").as_deref(),
            Some("umbrel.local")
        );
        assert_eq!(authority_host("pool.lan.").as_deref(), Some("pool.lan"));
        assert_eq!(authority_host(""), None);
        assert_eq!(authority_host(":9090"), None);
    }

    #[test]
    fn local_hosts_are_accepted_without_configuration() {
        for host in [
            "127.0.0.1:9090",
            "192.168.1.5:9090",
            "[::1]:9090",
            "localhost:9090",
            "umbrel:9090",
            "umbrel.local:9090",
            "pool.lan",
            "pool.home.arpa:9090",
            "nas.internal",
        ] {
            assert!(
                check_mutation_origin(&headers(Some(host), None), &[]).is_ok(),
                "{host} should be accepted"
            );
        }
    }

    #[test]
    fn public_dns_names_are_refused_unless_listed() {
        // The DNS-rebinding case: a public name pointed at the pool's LAN
        // address after the attacker's page loaded.
        let h = headers(Some("attacker.example:9090"), None);
        let err = check_mutation_origin(&h, &[]).unwrap_err();
        assert!(err.contains("allowed_hosts"), "unexpected error: {err}");

        // Listing it (compared without port or case) opts the name in.
        let allowed = vec!["pool.tail1234.ts.net".to_string()];
        let h = headers(Some("Pool.Tail1234.TS.net:9090"), None);
        assert!(check_mutation_origin(&h, &allowed).is_ok());
    }

    #[test]
    fn origin_must_match_host_when_present() {
        // Same-origin fetch from the dashboard itself.
        let h = headers(Some("192.168.1.5:9090"), Some("http://192.168.1.5:9090"));
        assert!(check_mutation_origin(&h, &[]).is_ok());

        // Cross-site form POST: real Host, foreign Origin.
        let h = headers(Some("192.168.1.5:9090"), Some("http://attacker.example"));
        let err = check_mutation_origin(&h, &[]).unwrap_err();
        assert!(err.contains("cross-origin"), "unexpected error: {err}");

        // Opaque origin (sandboxed iframe, some redirects).
        let h = headers(Some("192.168.1.5:9090"), Some("null"));
        assert!(check_mutation_origin(&h, &[]).is_err());
    }

    #[test]
    fn missing_host_is_refused() {
        assert!(check_mutation_origin(&headers(None, None), &[]).is_err());
    }

    /// Miner-supplied strings (worker names) reach the page through the
    /// workers table. It is built with DOM calls and textContent, so there
    /// is no HTML-string path for them to travel and no escaping to keep
    /// right. Keep it that way: no innerHTML anywhere in the page.
    #[test]
    fn page_never_assigns_inner_html() {
        assert!(
            !DASHBOARD_HTML.contains("innerHTML"),
            "build nodes with textContent instead of assigning innerHTML"
        );
        assert!(
            !DASHBOARD_HTML.contains("escHtml"),
            "escHtml was removed on purpose"
        );
    }

    /// A fresh install's best share against mainnet difficulty is a tiny
    /// percentage. `Number(x.toPrecision(n))` stringifies anything below
    /// 1e-6 in exponent form ("6.7e-8%"), so fmtPct must not go through it.
    #[test]
    fn fmt_pct_avoids_exponent_form() {
        let start = DASHBOARD_HTML
            .find("function fmtPct(")
            .expect("fmtPct present");
        let len = DASHBOARD_HTML[start..].find("\n}").expect("fmtPct ends");
        let body = &DASHBOARD_HTML[start..start + len];
        assert!(
            !body.contains("Number("),
            "Number() stringifies values below 1e-6 in exponent form"
        );
        assert!(body.contains("maximumSignificantDigits"));
    }

    /// Every external script must pin its bytes. A CDN that serves something
    /// else, or an on-path rewrite, then fails to load instead of running
    /// with this origin's access to the mutating routes.
    #[test]
    fn every_external_script_carries_an_integrity_hash() {
        for (idx, _) in DASHBOARD_HTML.match_indices("<script src=\"http") {
            let tag = &DASHBOARD_HTML[idx..idx + DASHBOARD_HTML[idx..].find('>').unwrap()];
            assert!(
                tag.contains("integrity=\"sha384-"),
                "unpinned script: {tag}"
            );
            assert!(
                tag.contains("crossorigin=\"anonymous\""),
                "SRI needs CORS: {tag}"
            );
        }
    }

    /// Every host the page loads from must be allowed by the policy, and the
    /// policy must not have become a one-line blob with a missing separator.
    #[test]
    fn csp_covers_every_host_the_page_uses() {
        for directive in [
            "script-src",
            "connect-src",
            "frame-ancestors 'none'",
            "object-src 'none'",
        ] {
            assert!(DASHBOARD_CSP.contains(directive), "missing {directive}");
        }
        for host in ["https://cdn.jsdelivr.net", "https://api.coingecko.com"] {
            assert!(
                DASHBOARD_HTML.contains(host),
                "test is stale: {host} no longer used"
            );
            assert!(DASHBOARD_CSP.contains(host), "CSP blocks {host}");
        }
        // Each directive is ';'-separated with no stray line-continuation
        // whitespace inside a token.
        assert!(
            !DASHBOARD_CSP.contains("  "),
            "double space in CSP: {DASHBOARD_CSP:?}"
        );
    }

    /// Every element id the embedded JS looks up must exist in the markup —
    /// a missing one throws inside refresh() and kills the whole update loop.
    #[test]
    fn all_ids_referenced_by_js_exist_in_markup() {
        let mut wanted = HashSet::new();
        // Direct lookups, plus updateProbability's `el('…')` helper shorthand.
        for pat in ["getElementById('", "el('"] {
            for (idx, _) in DASHBOARD_HTML.match_indices(pat) {
                let rest = &DASHBOARD_HTML[idx + pat.len()..];
                if let Some(end) = rest.find('\'') {
                    wanted.insert(&rest[..end]);
                }
            }
        }
        // Sanity: the scrape itself worked.
        assert!(wanted.len() > 20, "id scrape found too few: {wanted:?}");

        let missing: Vec<&&str> = wanted
            .iter()
            .filter(|id| !DASHBOARD_HTML.contains(&format!("id=\"{id}\"")))
            .collect();
        assert!(
            missing.is_empty(),
            "ids referenced by JS but absent from markup: {missing:?}"
        );
    }
}
