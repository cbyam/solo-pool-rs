/// network/device.rs
///
/// What a connected miner says about itself: temperature, power, fan and its
/// own hashrate, read from its HTTP API when someone opens its panel on the
/// dashboard. Nothing is polled in the background and nothing is stored.
///
/// The pool is asked for a worker by name, never for an address. It contacts
/// only the address that worker is connected from, and only if that address is
/// a private one, so a miner on the internet cannot aim the pool at a host of
/// its choosing.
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
use tokio::{net::TcpStream, sync::Mutex};

/// Everything about one request: connect, send, and read the whole reply.
const FETCH_TIMEOUT: Duration = Duration::from_secs(3);
/// A NerdQAxe++ sends about 3 kB.
const MAX_REPLY_BYTES: usize = 64 * 1024;
/// How long an answer is reused, so several open dashboards cost a small
/// device one request between them. Below the dashboard's 10 s refresh.
const REUSE_FOR: Duration = Duration::from_secs(5);
/// Devices asked per request, for a worker name shared by many.
pub const MAX_DEVICES_PER_WORKER: usize = 8;
const MAX_TEXT_CHARS: usize = 48;

/// The fields passed on from a miner's reply. A fixed list on purpose: the
/// reply also holds the Wi-Fi name, the MAC address and the pool user. A field
/// the firmware does not report, or reports as a placeholder, is null.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct DeviceStats {
    pub model: Option<String>,
    pub firmware: Option<String>,
    pub hashrate_hps: f64,
    /// The miner's own one-hour average, once it has been up that long.
    pub hashrate_1h_hps: Option<f64>,
    pub power_w: Option<f64>,
    pub temp_c: Option<f64>,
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

#[derive(Default)]
pub struct DeviceClient {
    recent: DashMap<IpAddr, Slot>,
}

impl DeviceClient {
    /// Ask every device in `addrs`, at the same time.
    pub async fn query(self: &Arc<Self>, mut addrs: Vec<IpAddr>) -> Vec<DeviceView> {
        addrs.truncate(MAX_DEVICES_PER_WORKER);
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
        let answer = fetch(SocketAddr::new(address, 80)).await;
        *slot = Some((Instant::now(), answer.clone()));
        answer
    }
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

async fn fetch(target: SocketAddr) -> Answer {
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
    let text = |key: &str| {
        let text: String = reply
            .get(key)?
            .as_str()?
            .chars()
            .filter(|c| !c.is_control())
            .take(MAX_TEXT_CHARS)
            .collect();
        (!text.trim().is_empty()).then(|| text.trim().to_string())
    };
    reply.get("ASICModel")?;
    let hashrate_ghs = number("hashRate")?.max(0.0);
    let uptime_secs = reply.get("uptimeSeconds").and_then(Value::as_u64);
    Some(DeviceStats {
        model: text("deviceModel").or_else(|| text("ASICModel")),
        firmware: text("version"),
        hashrate_hps: hashrate_ghs * 1e9,
        hashrate_1h_hps: positive("hashRate_1h")
            .filter(|_| uptime_secs.is_some_and(|up| up >= 3600))
            .map(|ghs| ghs * 1e9),
        power_w: positive("power"),
        temp_c: positive("temp"),
        vr_temp_c: positive("vrTemp"),
        fan_pct: number("fanspeed").filter(|v| (0.0..=100.0).contains(v)),
        fan_rpm: number("fanrpm").filter(|v| *v >= 0.0),
        frequency_mhz: positive("frequency"),
        core_voltage_mv: positive("coreVoltageActual"),
        wifi_rssi_dbm: number("wifiRSSI").filter(|v| *v < 0.0),
        uptime_secs,
    })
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
        assert_eq!(stats.hashrate_1h_hps, Some(5749.381007e9));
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
            stats.hashrate_1h_hps,
            stats.power_w,
            stats.temp_c,
            stats.vr_temp_c,
            stats.fan_pct,
            stats.wifi_rssi_dbm,
        ];
        assert_eq!(none, [None; 6]);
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
            let stats = fetch(device(reply).await).await.unwrap();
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
                fetch(device(reply).await).await,
                Err(DeviceError::Unsupported)
            );
        }
        // Promises more than it sends, then goes quiet.
        let stalled = "HTTP/1.1 200 OK\r\nContent-Length: 500\r\n\r\n{".to_string();
        let started = Instant::now();
        assert_eq!(
            fetch(device(stalled).await).await,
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
}
