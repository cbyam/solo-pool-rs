/// network/device.rs
///
/// What a connected miner says about itself: temperature, power, fan and its
/// own hashrate, read from its API when someone opens its panel on the
/// dashboard, and once a minute for the Efficiency card while a dashboard is
/// open. Two kinds are known: AxeOS over HTTP, and the cgminer API of Avalon
/// miners. Nothing is asked with no dashboard open, and nothing is stored.
///
/// The pool is asked for a worker by name, or for all of them, never for an
/// address. It contacts only addresses that workers are connected from, and
/// only private ones, so a miner on the internet cannot aim the pool at a host
/// of its choosing.
///
/// Read-only, and separate from the mining path: it runs inside the dashboard
/// request that caused it.
use bytes::Bytes;
use dashmap::DashMap;
use http_body_util::{BodyExt, Empty, Limited};
use hyper_util::rt::TokioIo;
use serde::Serialize;
use serde_json::Value;
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::Mutex,
};

const HTTP_PORT: u16 = 80;
const CGMINER_PORT: u16 = 4028;
/// Asks for three reports in one reply. All three only read.
const CGMINER_REQUEST: &[u8] = br#"{"command":"version+summary+estats"}"#;
/// Everything about one request: connect, send, and read the whole reply.
const FETCH_TIMEOUT: Duration = Duration::from_secs(3);
/// A NerdQAxe++ sends about 3 kB, an Avalon Nano 3s about 2.5 kB.
const MAX_REPLY_BYTES: usize = 64 * 1024;
/// How long an answer is reused, so several open dashboards cost a small
/// device one request between them. Below the dashboard's 10 s refresh.
const REUSE_FOR: Duration = Duration::from_secs(5);
/// Devices asked per request, for a worker name shared by many.
pub const MAX_DEVICES_PER_WORKER: usize = 8;
const MAX_TEXT_CHARS: usize = 48;
/// Devices asked for the pool-wide figure.
const MAX_DEVICES_PER_POOL: usize = 64;
/// How long the pool-wide figure is reused, however many dashboards are open.
/// A little under the dashboard's 60 s refresh.
const EFFICIENCY_REUSE: Duration = Duration::from_secs(50);
/// The same when no miner gave a usable reading, as with Docker's default
/// network: asking again every minute would only repeat the failures.
const EFFICIENCY_RETRY: Duration = Duration::from_secs(300);

/// The fields passed on from a miner's reply. A fixed list on purpose: the
/// reply also holds the Wi-Fi name, the MAC address and the pool user. A field
/// the firmware does not report, or reports as a placeholder, is null.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct DeviceStats {
    pub model: Option<String>,
    pub firmware: Option<String>,
    pub hashrate_hps: f64,
    /// The miner's own average over `hashrate_avg_secs`, once it has been up
    /// that long.
    pub hashrate_avg_hps: Option<f64>,
    pub hashrate_avg_secs: Option<u64>,
    pub power_w: Option<f64>,
    pub temp_c: Option<f64>,
    /// The hottest chip, from miners that report it beside the average.
    pub temp_max_c: Option<f64>,
    pub vr_temp_c: Option<f64>,
    pub fan_pct: Option<f64>,
    pub fan_rpm: Option<f64>,
    pub frequency_mhz: Option<f64>,
    pub core_voltage_mv: Option<f64>,
    pub wifi_rssi_dbm: Option<f64>,
    pub uptime_secs: Option<u64>,
}

/// Why there are no stats.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceError {
    /// The connection does not come from a private address.
    NotLocal,
    /// No connection, or no complete reply in time.
    NoAnswer,
    /// Something answered, but not with an API the pool knows.
    Unsupported,
}

#[derive(Debug, Serialize)]
pub struct DeviceView {
    pub address: IpAddr,
    pub stats: Option<DeviceStats>,
    pub error: Option<DeviceError>,
}

type Answer = Result<DeviceStats, DeviceError>;
/// The lock is held while a device is asked, so requests that arrive together
/// share one answer.
type Slot = Arc<Mutex<Option<(Instant, Answer)>>>;

/// Power over hashrate for the whole pool, from what the miners report.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct PoolEfficiency {
    /// Null when no miner gave a usable reading.
    pub j_per_th: Option<f64>,
    pub power_w: f64,
    /// Hashrate of the miners that report their power.
    pub measured_hps: f64,
    /// Hashrate of the miners whose power is estimated from their rating.
    pub estimated_hps: f64,
    /// Connected devices left out: no answer, or neither power nor a rating.
    pub not_counted: usize,
}

struct EfficiencyRound {
    at: Instant,
    connected: Vec<IpAddr>,
    result: PoolEfficiency,
}

#[derive(Default)]
pub struct DeviceClient {
    recent: DashMap<IpAddr, Slot>,
    /// Locked while the miners are asked, so dashboards share one round.
    efficiency: Mutex<Option<EfficiencyRound>>,
}

impl DeviceClient {
    /// Ask every device in `addrs`, at the same time.
    pub async fn query(self: &Arc<Self>, mut addrs: Vec<IpAddr>) -> Vec<DeviceView> {
        addrs.truncate(MAX_DEVICES_PER_WORKER);
        self.ask(addrs).await
    }

    /// Efficiency over every device in `addrs`.
    pub async fn efficiency(self: &Arc<Self>, mut addrs: Vec<IpAddr>) -> PoolEfficiency {
        // Nobody connected, for example right after a restart: not worth
        // remembering.
        if addrs.is_empty() {
            return PoolEfficiency::default();
        }
        let mut last = self.efficiency.lock().await;
        if let Some(round) = &*last {
            // A failure is kept longer, unless other miners are connected now:
            // after a restart they come back one by one.
            let reuse = match round.result.j_per_th {
                Some(_) => EFFICIENCY_REUSE,
                None if round.connected == addrs => EFFICIENCY_RETRY,
                None => Duration::ZERO,
            };
            if round.at.elapsed() < reuse {
                return round.result;
            }
        }
        let connected = addrs.clone();
        addrs.truncate(MAX_DEVICES_PER_POOL);
        let views = self.ask(addrs).await;
        let mut now = pool_efficiency(views.iter().map(|v| v.stats.as_ref()));
        now.not_counted += connected.len() - views.len();
        *last = Some(EfficiencyRound {
            at: Instant::now(),
            connected,
            result: now,
        });
        now
    }

    async fn ask(self: &Arc<Self>, addrs: Vec<IpAddr>) -> Vec<DeviceView> {
        // Forget devices nobody looks at. A slot in use is held elsewhere.
        self.recent.retain(|_, slot| {
            Arc::strong_count(slot) > 1
                || slot
                    .try_lock()
                    .is_ok_and(|s| s.as_ref().is_some_and(|(at, _)| at.elapsed() < REUSE_FOR))
        });
        let tasks: Vec<_> = addrs
            .into_iter()
            .map(|address| {
                let client = self.clone();
                (
                    address,
                    tokio::spawn(async move { client.query_one(address).await }),
                )
            })
            .collect();
        let mut views = Vec::with_capacity(tasks.len());
        for (address, task) in tasks {
            let answer = task.await.unwrap_or(Err(DeviceError::NoAnswer));
            views.push(DeviceView {
                address,
                error: answer.as_ref().err().copied(),
                stats: answer.ok(),
            });
        }
        views
    }

    async fn query_one(&self, address: IpAddr) -> Answer {
        if !is_private(address) {
            return Err(DeviceError::NotLocal);
        }
        let slot = self.recent.entry(address).or_default().clone();
        let mut slot = slot.lock().await;
        if let Some((at, answer)) = &*slot {
            if at.elapsed() < REUSE_FOR {
                return answer.clone();
            }
        }
        let answer = fetch(
            SocketAddr::new(address, HTTP_PORT),
            SocketAddr::new(address, CGMINER_PORT),
        )
        .await;
        *slot = Some((Instant::now(), answer.clone()));
        answer
    }
}

fn pool_efficiency<'a>(devices: impl Iterator<Item = Option<&'a DeviceStats>>) -> PoolEfficiency {
    let mut pool = PoolEfficiency::default();
    for device in devices {
        let Some(stats) = device else {
            pool.not_counted += 1;
            continue;
        };
        let hps = stats.hashrate_avg_hps.unwrap_or(stats.hashrate_hps);
        if let Some(watts) = stats.power_w {
            pool.power_w += watts;
            pool.measured_hps += hps;
        } else if let Some(watts) = rated_power(stats.model.as_deref(), hps) {
            pool.power_w += watts;
            pool.estimated_hps += hps;
        } else {
            pool.not_counted += 1;
        }
    }
    let hps = pool.measured_hps + pool.estimated_hps;
    pool.j_per_th = (hps > 0.0 && pool.power_w > 0.0).then_some(pool.power_w / (hps / 1e12));
    pool
}

/// Power for a model that does not report it: its rated J/TH at the hashrate it
/// runs at now, up to its rated power. `None` for a model not listed.
fn rated_power(model: Option<&str>, hps: f64) -> Option<f64> {
    let name: String = model?
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_ascii_lowercase();
    let (j_per_th, max_watts) = match name.as_str() {
        // The 4 TH/s Nano 3 calls itself "Avalonnano".
        "avalonnano" | "avalonnano3" => (35.0, 140.0),
        "avalonnano3s" => (23.3, 140.0),
        _ => return None,
    };
    Some((j_per_th * hps / 1e12).min(max_watts))
}

/// Addresses of a home or office network. Loopback and link-local are left
/// out: they reach the pool's own host and cloud metadata services, and no
/// miner connects from them.
fn is_private(address: IpAddr) -> bool {
    match address.to_canonical() {
        IpAddr::V4(v4) => v4.is_private(),
        IpAddr::V6(v6) => v6.is_unique_local(),
    }
}

/// Try AxeOS, then cgminer. An Avalon answers HTTP too, with its login page.
async fn fetch(http: SocketAddr, cgminer: SocketAddr) -> Answer {
    let first = match fetch_axeos(http).await {
        Err(e) => e,
        ok => return ok,
    };
    match fetch_cgminer(cgminer).await {
        // Most devices have nothing on this port. What HTTP said counts more.
        Err(DeviceError::NoAnswer) => Err(first),
        other => other,
    }
}

async fn fetch_cgminer(target: SocketAddr) -> Answer {
    let reply = tokio::time::timeout(FETCH_TIMEOUT, async {
        let mut stream = TcpStream::connect(target).await?;
        stream.write_all(CGMINER_REQUEST).await?;
        // The miner closes the connection after its reply.
        let mut reply = Vec::new();
        stream
            .take(MAX_REPLY_BYTES as u64 + 1)
            .read_to_end(&mut reply)
            .await?;
        Ok::<_, std::io::Error>(reply)
    })
    .await
    .map_err(|_| DeviceError::NoAnswer)?
    .map_err(|_| DeviceError::NoAnswer)?;
    if reply.len() > MAX_REPLY_BYTES {
        return Err(DeviceError::Unsupported);
    }
    // cgminer ends its replies with a NUL.
    let end = reply.iter().rposition(|b| *b != 0).map_or(0, |i| i + 1);
    let reply: Value =
        serde_json::from_slice(&reply[..end]).map_err(|_| DeviceError::Unsupported)?;
    parse_avalon(&reply).ok_or(DeviceError::Unsupported)
}

async fn fetch_axeos(target: SocketAddr) -> Answer {
    let body = tokio::time::timeout(FETCH_TIMEOUT, get_system_info(target))
        .await
        .map_err(|_| DeviceError::NoAnswer)??;
    let reply: Value = serde_json::from_slice(&body).map_err(|_| DeviceError::Unsupported)?;
    parse_axeos(&reply).ok_or(DeviceError::Unsupported)
}

/// `GET /api/system/info`, without following redirects.
async fn get_system_info(target: SocketAddr) -> Result<Bytes, DeviceError> {
    let no_answer = |_| DeviceError::NoAnswer;
    let stream = TcpStream::connect(target)
        .await
        .map_err(|_| DeviceError::NoAnswer)?;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(no_answer)?;
    let request = hyper::Request::get("/api/system/info")
        .header(hyper::header::HOST, target.ip().to_string())
        .header(hyper::header::CONNECTION, "close")
        .body(Empty::<Bytes>::new())
        .map_err(|_| DeviceError::NoAnswer)?;
    let exchange = async {
        let response = sender.send_request(request).await.map_err(no_answer)?;
        if response.status() != hyper::StatusCode::OK {
            return Err(DeviceError::Unsupported);
        }
        let body = Limited::new(response.into_body(), MAX_REPLY_BYTES)
            .collect()
            .await
            .map_err(|e| {
                if e.is::<http_body_util::LengthLimitError>() {
                    DeviceError::Unsupported
                } else {
                    DeviceError::NoAnswer
                }
            })?;
        Ok(body.to_bytes())
    };
    // Drive the connection here rather than in a task of its own, so the
    // timeout drops it with everything else.
    tokio::pin!(exchange);
    tokio::select! {
        result = &mut exchange => result,
        _ = connection => exchange.await,
    }
}

/// Read a reply from AxeOS or firmware derived from it (Bitaxe, NerdAxe,
/// NerdQAxe). `None` if it does not look like one.
fn parse_axeos(reply: &Value) -> Option<DeviceStats> {
    let number = |key: &str| reply.get(key).and_then(Value::as_f64);
    // Sensors that are missing read 0 or -1.
    let positive = |key: &str| number(key).filter(|v| *v > 0.0);
    let text = |key: &str| short_text(reply.get(key));
    reply.get("ASICModel")?;
    let hashrate_ghs = number("hashRate")?.max(0.0);
    let uptime_secs = reply.get("uptimeSeconds").and_then(Value::as_u64);
    let hour_ghs = positive("hashRate_1h").filter(|_| uptime_secs.is_some_and(|up| up >= 3600));
    Some(DeviceStats {
        model: text("deviceModel").or_else(|| text("ASICModel")),
        firmware: text("version"),
        hashrate_hps: hashrate_ghs * 1e9,
        hashrate_avg_hps: hour_ghs.map(|ghs| ghs * 1e9),
        hashrate_avg_secs: hour_ghs.map(|_| 3600),
        power_w: positive("power"),
        temp_c: positive("temp"),
        temp_max_c: None,
        vr_temp_c: positive("vrTemp"),
        fan_pct: number("fanspeed").filter(|v| (0.0..=100.0).contains(v)),
        fan_rpm: number("fanrpm").filter(|v| *v >= 0.0),
        frequency_mhz: positive("frequency"),
        core_voltage_mv: positive("coreVoltageActual"),
        wifi_rssi_dbm: number("wifiRSSI").filter(|v| *v < 0.0),
        uptime_secs,
    })
}

/// A device's string, without control characters and cut to a sane length.
fn short_text(value: Option<&Value>) -> Option<String> {
    let text: String = value?
        .as_str()?
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_TEXT_CHARS)
        .collect();
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// Read the combined `version`, `summary` and `estats` reports of an Avalon.
/// `None` for other miners that speak the cgminer API: their `estats` differ
/// from vendor to vendor.
///
/// The sensors sit in one text field per hash board, `MM ID0` and so on, as
/// `Name[value]` pairs that vary with the model and firmware. A name that is
/// missing reads as null. No power: the last number in `PS[...]` looks like
/// watts, but nothing the miner reports says so.
fn parse_avalon(reply: &Value) -> Option<DeviceStats> {
    let version = reply.pointer("/version/0/VERSION/0");
    let summary = reply.pointer("/summary/0/SUMMARY/0")?;
    let boards: Vec<&str> = reply
        .pointer("/estats/0/STATS")?
        .as_array()?
        .iter()
        .filter_map(Value::as_object)
        .flatten()
        .filter(|(key, _)| key.starts_with("MM ID"))
        .filter_map(|(_, value)| value.as_str())
        .collect();
    let first = *boards.first()?;
    // Sensors that are missing read 0 or -273.
    let positive = |board: &str, name: &str| bracketed(board, name).filter(|v| *v > 0.0);
    // With several boards, the one that needs attention is the hottest.
    let hottest = |name: &str| {
        boards
            .iter()
            .filter_map(|board| positive(board, name))
            .reduce(f64::max)
    };
    let mhs = |key: &str| summary.get(key).and_then(Value::as_f64);
    let uptime_secs = summary.get("Elapsed").and_then(Value::as_u64);
    let avg_mhs = mhs("MHS 15m").filter(|v| *v > 0.0 && uptime_secs.is_some_and(|up| up >= 900));
    Some(DeviceStats {
        model: short_text(version.and_then(|v| v.get("PROD")))
            .or_else(|| short_text(version.and_then(|v| v.get("MODEL")))),
        firmware: short_text(version.and_then(|v| v.get("LVERSION"))),
        hashrate_hps: mhs("MHS 1m").or_else(|| mhs("MHS av"))?.max(0.0) * 1e6,
        hashrate_avg_hps: avg_mhs.map(|v| v * 1e6),
        hashrate_avg_secs: avg_mhs.map(|_| 900),
        temp_c: hottest("TAvg"),
        temp_max_c: hottest("TMax"),
        fan_pct: bracketed(first, "FanR").filter(|v| (0.0..=100.0).contains(v)),
        fan_rpm: bracketed(first, "Fan1").filter(|v| *v >= 0.0),
        frequency_mhz: positive(first, "Freq"),
        uptime_secs,
        ..Default::default()
    })
}

/// The number in `Name[12.5]` or `Name[29%]`. The name must stand alone, so
/// `Avg` does not match `TAvg[90]`.
fn bracketed(text: &str, name: &str) -> Option<f64> {
    let open = format!("{name}[");
    let (at, _) = text
        .match_indices(&open)
        .find(|(at, _)| *at == 0 || text.as_bytes()[at - 1] == b' ')?;
    let (value, _) = text[at + open.len()..].split_once(']')?;
    let value: f64 = value.trim().trim_end_matches('%').parse().ok()?;
    value.is_finite().then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A NerdQAxe++ reply, cut down, with made-up identities.
    fn nerdqaxe() -> Value {
        serde_json::json!({
            "deviceModel": "NerdQAxe++", "ASICModel": "BM1370", "asicCount": 4,
            "macAddr": "AA:BB:CC:DD:EE:FF", "ssid": "home-wifi", "hostip": "192.168.1.20",
            "stratumUser": "bc1qexample.axe", "wifiRSSI": -59, "power": 95.625,
            "temp": 59.9375, "vrTemp": 49.625, "hashRate": 5730.376,
            "hashRate_1h": 5749.381007, "fanspeed": 75, "fanrpm": 2193,
            "frequency": 713, "coreVoltageActual": 1191, "uptimeSeconds": 17858,
            "version": "v2.0.0"
        })
    }

    #[test]
    fn a_nerdqaxe_reply_is_read_without_its_identifiers() {
        let stats = parse_axeos(&nerdqaxe()).unwrap();
        assert_eq!(stats.model.as_deref(), Some("NerdQAxe++"));
        assert_eq!(stats.hashrate_hps, 5730.376e9);
        assert_eq!(stats.hashrate_avg_hps, Some(5749.381007e9));
        assert_eq!(stats.hashrate_avg_secs, Some(3600));
        assert_eq!(stats.power_w, Some(95.625));
        assert_eq!(stats.temp_c, Some(59.9375));
        assert_eq!(stats.uptime_secs, Some(17858));
        let sent = serde_json::to_string(&stats).unwrap();
        for private in ["AA:BB", "home-wifi", "bc1qexample", "192.168"] {
            assert!(!sent.contains(private), "{private} leaked: {sent}");
        }
    }

    #[test]
    fn missing_sensors_and_young_averages_are_null() {
        let stats = parse_axeos(&serde_json::json!({
            "ASICModel": "BM1366", "hashRate": 0, "temp": -1, "vrTemp": 0, "power": "12",
            "wifiRSSI": 0, "hashRate_1h": 400.0, "uptimeSeconds": 120,
            "version": format!("v1\n{}", "x".repeat(500))
        }))
        .unwrap();
        assert_eq!(stats.model.as_deref(), Some("BM1366"));
        assert_eq!(stats.hashrate_hps, 0.0);
        assert_eq!(stats.firmware.unwrap().len(), MAX_TEXT_CHARS);
        let none = [
            stats.hashrate_avg_hps,
            stats.power_w,
            stats.temp_c,
            stats.vr_temp_c,
            stats.fan_pct,
            stats.wifi_rssi_dbm,
        ];
        assert_eq!(none, [None; 6]);
    }

    /// An Avalon Nano 3s reply, cut down, with made-up identities.
    fn avalon() -> Value {
        serde_json::json!({
            "version": [{"VERSION": [{
                "PROD": "Avalon Nano3s", "MODEL": "Nano3s",
                "LVERSION": "25061101_97e23a6", "DNA": "0201000000000001",
                "MAC": "e0e1a9000001"
            }]}],
            "summary": [{"SUMMARY": [{
                "Elapsed": 1488345, "MHS av": 6645154.20, "MHS 5s": 12631541.23,
                "MHS 1m": 7568834.14, "MHS 15m": 6919643.20
            }]}],
            "estats": [{"STATS": [
                {"STATS": 0, "ID": "AVALON0", "MM ID0": "Ver[Nano3s-25061101_97e23a6] \
                    DNA[0201000000000001] SYSTEMSTATU[Work: In Work, Hash Board: 1] \
                    ITemp[-273] OTemp[65] TMax[95] TAvg[90] TarT[90] Fan1[1340] \
                    FanR[29%] PS[0 0 27456 4 0 3652 134] Freq[466.46] MTmax[94] MTavg[90]"},
                {"STATS": 1, "ID": "POOL0"}
            ]}],
            "id": 1
        })
    }

    #[test]
    fn an_avalon_reply_is_read_without_its_identifiers() {
        let stats = parse_avalon(&avalon()).unwrap();
        assert_eq!(
            stats,
            DeviceStats {
                model: Some("Avalon Nano3s".into()),
                firmware: Some("25061101_97e23a6".into()),
                hashrate_hps: 7568834.14e6,
                hashrate_avg_hps: Some(6919643.20e6),
                hashrate_avg_secs: Some(900),
                temp_c: Some(90.0),
                temp_max_c: Some(95.0),
                fan_pct: Some(29.0),
                fan_rpm: Some(1340.0),
                frequency_mhz: Some(466.46),
                uptime_secs: Some(1488345),
                ..Default::default()
            }
        );
        let sent = serde_json::to_string(&stats).unwrap();
        assert!(!sent.contains("0001"), "an identifier leaked: {sent}");
    }

    #[test]
    fn an_avalon_with_other_firmware_loses_only_what_is_missing() {
        let mut reply = avalon();
        reply["version"] = Value::Null;
        reply["estats"][0]["STATS"] = serde_json::json!([
            {"MM ID0": "TMax[70] TAvg[bad] Fan1[", "MM ID1": "TAvg[61] TMax[88]"}
        ]);
        let stats = parse_avalon(&reply).unwrap();
        assert_eq!(stats.model, None);
        assert_eq!((stats.temp_c, stats.temp_max_c), (Some(61.0), Some(88.0)));
        assert_eq!((stats.fan_rpm, stats.fan_pct), (None, None));

        // Another vendor's cgminer has no such field.
        reply["estats"][0]["STATS"] = serde_json::json!([{"ID": "BTM_SOC0", "temp1": 60}]);
        assert_eq!(parse_avalon(&reply), None);
        assert_eq!(parse_avalon(&nerdqaxe()), None);
    }

    #[test]
    fn a_bracketed_name_must_stand_alone() {
        let text = "MTavg[1] TAvg[2.5] FanR[29%] E[] X[a]";
        assert_eq!(bracketed(text, "TAvg"), Some(2.5));
        assert_eq!(bracketed(text, "FanR"), Some(29.0));
        for name in ["avg", "Avg", "E", "X", "Fan"] {
            assert_eq!(bracketed(text, name), None, "{name}");
        }
    }

    #[test]
    fn other_json_is_not_a_miner() {
        for reply in ["{}", "[]", "null", r#"{"hashRate": 5}"#] {
            assert_eq!(parse_axeos(&serde_json::from_str(reply).unwrap()), None);
        }
    }

    #[test]
    fn only_private_addresses_are_contacted() {
        for ok in ["10.0.0.5", "172.16.100.20", "192.168.1.9", "fd00::5"] {
            assert!(is_private(ok.parse().unwrap()), "{ok}");
        }
        assert!(is_private("::ffff:192.168.1.9".parse().unwrap()));
        for no in [
            "127.0.0.1",
            "169.254.169.254",
            "0.0.0.0",
            "8.8.8.8",
            "172.32.0.1",
            "::1",
            "fe80::1",
            "2001:db8::1",
            "::ffff:127.0.0.1",
        ] {
            assert!(!is_private(no.parse().unwrap()), "{no}");
        }
    }

    /// Serve `reply` to one connection, then keep it open.
    async fn device(reply: String) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 1024];
            let n = stream.read(&mut request).await.unwrap();
            assert!(request[..n].starts_with(b"GET /api/system/info HTTP/1.1\r\n"));
            let _ = stream.write_all(reply.as_bytes()).await;
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        address
    }

    fn with_length(status: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    #[tokio::test]
    async fn replies_are_read_with_a_length_or_in_chunks() {
        let body = nerdqaxe().to_string();
        let (a, b) = body.split_at(100);
        let chunked = format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{a}\r\n{:x}\r\n{b}\r\n0\r\n\r\n",
            a.len(),
            b.len()
        );
        for reply in [with_length("200 OK", &body), chunked] {
            let stats = fetch_axeos(device(reply).await).await.unwrap();
            assert_eq!(stats.model.as_deref(), Some("NerdQAxe++"));
        }
    }

    #[tokio::test]
    async fn anything_else_is_an_error_and_never_hangs() {
        let page = with_length("200 OK", "<!DOCTYPE html>");
        let redirect = "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1/\r\n\
                        Content-Length: 0\r\n\r\n";
        let huge = with_length("200 OK", &" ".repeat(MAX_REPLY_BYTES + 1));
        for reply in [page, redirect.to_string(), huge] {
            assert_eq!(
                fetch_axeos(device(reply).await).await,
                Err(DeviceError::Unsupported)
            );
        }
        // Promises more than it sends, then goes quiet.
        let stalled = "HTTP/1.1 200 OK\r\nContent-Length: 500\r\n\r\n{".to_string();
        let started = Instant::now();
        assert_eq!(
            fetch_axeos(device(stalled).await).await,
            Err(DeviceError::NoAnswer)
        );
        assert!(started.elapsed() < FETCH_TIMEOUT + Duration::from_secs(2));
    }

    /// Against a real miner: `MINER=<ip> cargo test --lib real_miner -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "needs a miner; set MINER to its address"]
    async fn a_real_miner_answers() {
        let address: IpAddr = std::env::var("MINER").unwrap().parse().unwrap();
        let views = Arc::new(DeviceClient::default()).query(vec![address]).await;
        println!("{}", serde_json::to_string(&views).unwrap());
        assert_eq!(views[0].error, None);
    }

    /// Answer one cgminer request with `reply`, then close, as cgminer does.
    async fn cgminer(reply: Vec<u8>) -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = vec![0u8; CGMINER_REQUEST.len()];
            stream.read_exact(&mut request).await.unwrap();
            assert_eq!(request, CGMINER_REQUEST);
            let _ = stream.write_all(&reply).await;
        });
        address
    }

    /// A port nothing listens on.
    async fn closed() -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap()
    }

    #[tokio::test]
    async fn an_avalon_is_found_behind_its_login_page() {
        let page = with_length("200 OK", "<!DOCTYPE html>");
        let mut reply = avalon().to_string().into_bytes();
        reply.push(0);
        let stats = fetch(device(page.clone()).await, cgminer(reply).await)
            .await
            .unwrap();
        assert_eq!(stats.model.as_deref(), Some("Avalon Nano3s"));

        // Neither API: say what the web server said, or that nothing did.
        let answer = fetch(device(page.clone()).await, closed().await).await;
        assert_eq!(answer, Err(DeviceError::Unsupported));
        let answer = fetch(closed().await, closed().await).await;
        assert_eq!(answer, Err(DeviceError::NoAnswer));
        // Endless or garbled replies are refused.
        for reply in [vec![b' '; MAX_REPLY_BYTES + 10], b"not json".to_vec()] {
            let answer = fetch(closed().await, cgminer(reply).await).await;
            assert_eq!(answer, Err(DeviceError::Unsupported));
        }
    }

    #[tokio::test]
    async fn a_recent_answer_is_reused_and_public_addresses_are_refused() {
        let client = Arc::new(DeviceClient::default());
        let address: IpAddr = "10.255.255.1".parse().unwrap();
        let known = parse_axeos(&nerdqaxe()).unwrap();
        let slot = Arc::new(Mutex::new(Some((Instant::now(), Ok(known.clone())))));
        client.recent.insert(address, slot);
        let views = client
            .query(vec![address, "8.8.8.8".parse().unwrap()])
            .await;
        assert_eq!(views[0].stats, Some(known));
        assert_eq!(views[1].error, Some(DeviceError::NotLocal));
        assert!(!client.recent.contains_key(&views[1].address));
    }

    #[test]
    fn pool_efficiency_weighs_miners_by_hashrate_and_says_what_is_estimated() {
        let miner = |model: &str, ths: f64, power_w| DeviceStats {
            model: Some(model.into()),
            hashrate_hps: ths * 1e12,
            power_w,
            ..Default::default()
        };
        let reports = miner("NerdQAxe++", 5.0, Some(90.0));
        // Above its rated hashrate, so the rated power is the limit.
        let fast = miner("Avalon Nano3s", 7.0, None);
        // Turned down: 2 TH/s at 35 J/TH.
        let slow = miner("Avalonnano", 2.0, None);
        let unknown = miner("Avalon X", 50.0, None);
        let pool = pool_efficiency(
            [
                Some(&reports),
                Some(&fast),
                Some(&slow),
                Some(&unknown),
                None,
            ]
            .into_iter(),
        );
        assert_eq!(pool.power_w, 90.0 + 140.0 + 70.0);
        assert_eq!((pool.measured_hps, pool.estimated_hps), (5e12, 9e12));
        assert_eq!(pool.not_counted, 2);
        assert!((pool.j_per_th.unwrap() - 300.0 / 14.0).abs() < 1e-9);

        // A miner's own average is steadier than its reading of the moment.
        let averaged = DeviceStats {
            hashrate_avg_hps: Some(6e12),
            ..reports
        };
        let pool = pool_efficiency([Some(&averaged)].into_iter());
        assert_eq!(pool.j_per_th, Some(15.0));

        // Nothing usable is null, never zero or infinity.
        let idle = miner("NerdQAxe++", 0.0, Some(10.0));
        for devices in [vec![], vec![None], vec![Some(&unknown)], vec![Some(&idle)]] {
            assert_eq!(pool_efficiency(devices.into_iter()).j_per_th, None);
        }
    }

    #[tokio::test]
    async fn one_round_of_questions_serves_every_dashboard() {
        let client = Arc::new(DeviceClient::default());
        let address: IpAddr = "10.255.255.1".parse().unwrap();
        let known = parse_axeos(&nerdqaxe()).unwrap();
        let slot = Arc::new(Mutex::new(Some((Instant::now(), Ok(known)))));
        client.recent.insert(address, slot);
        assert_eq!(client.efficiency(vec![]).await.j_per_th, None);
        // A round with nothing readable does not hide a miner that joins.
        let public: IpAddr = "8.8.8.8".parse().unwrap();
        assert_eq!(client.efficiency(vec![public]).await.j_per_th, None);
        let first = client.efficiency(vec![public, address]).await;
        assert_eq!(first.not_counted, 1);
        assert!(first.j_per_th.is_some());
        // The device's own answer is gone, so only the remembered figure can
        // give the same result.
        client.recent.clear();
        assert_eq!(client.efficiency(vec![address]).await, first);
    }
}
