//! Native Rust client for the existing ESP32 Switch 2 BLE Waker protocol
//! (`firmware/esp32-ns2-waker/esp32-ns2-waker.ino` & `deploy/picokvm/wake`).
//!
//! Reuses `waker.conf` (`WAKER_ID`, `WAKER_HOST`, `WAKER_PORT`, `WAKER_TOKEN`), UDP port 47995
//! discovery (`DISCOVER_NS2_WAKER`), and HTTP endpoints (`/status`, `/pair`, `/unpair`, `/learn`,
//! `/wake`, optional `/reboot`).
//!
//! Guarantees:
//! - Never exposes `WAKER_TOKEN` to the Web frontend or logs.
//! - Request deduplication, bounded retry (at most 1 rediscovery), and strict timeouts.
//! - Tracks staleness explicitly so offline devices are never mistaken for live status.
//! - Post-wake verification checks HDMI input signal (sending BLE wake != confirmed awake).

use std::fs::{self, File};
use std::io::Write;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rand::RngCore;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::Mutex;
use tracing::{info, warn};

pub const ESP32_DISCOVERY_UDP_PORT: u16 = 47995;
const HTTP_TIMEOUT: Duration = Duration::from_secs(4);
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);
const WAKE_COOLDOWN: Duration = Duration::from_secs(4);
const STALE_THRESHOLD_SECS: u64 = 60;

#[derive(Debug, Clone)]
pub struct WakerConf {
    pub id: String,
    pub host: String,
    pub port: u16,
    pub token: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Esp32OnlineState {
    Online,
    Offline,
    Discovering,
    Unpaired,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WakeVerifyState {
    Idle,
    Sending,
    SentVerifyingHdmi,
    VerifiedHdmiActive,
    SentHdmiUnconfirmed,
    Failed,
}

#[derive(Debug, Clone, Serialize)]
pub struct WakeAttemptSummary {
    pub state: WakeVerifyState,
    pub started_at_unix: Option<u64>,
    pub finished_at_unix: Option<u64>,
    pub attempts: u32,
    pub message: String,
    pub error: Option<String>,
    pub hdmi_verified: bool,
}

impl Default for WakeAttemptSummary {
    fn default() -> Self {
        Self {
            state: WakeVerifyState::Idle,
            started_at_unix: None,
            finished_at_unix: None,
            attempts: 0,
            message: "No wake request triggered in this session".to_string(),
            error: None,
            hdmi_verified: false,
        }
    }
}

/// Non-sensitive ESP32 status snapshot returned to Web Console (never contains `WAKER_TOKEN`).
#[derive(Debug, Clone, Serialize)]
pub struct Esp32StatusSnapshot {
    pub state: Esp32OnlineState,
    pub paired: bool,
    pub device_id: Option<String>,
    pub ip: Option<String>,
    pub port: Option<u16>,
    pub ssid: Option<String>,
    pub rssi_dbm: Option<i32>,
    pub firmware_version: Option<String>,
    pub uptime_secs: Option<u64>,
    pub ble_state: String,
    pub learned: bool,
    pub learning: bool,
    pub waking: bool,
    pub controller_mac: Option<String>,
    pub bt_mac_active: Option<String>,
    pub reset_reason: Option<String>,
    pub brownout_count: Option<u32>,
    pub power_warning: Option<String>,
    pub reboot_supported: Option<bool>,
    pub last_heartbeat_unix: Option<u64>,
    pub stale: bool,
    pub last_error: Option<String>,
    pub wake_post_tap: String,
    pub wake_claim_extra_tap: bool,
    pub wake_status: WakeAttemptSummary,
}

/// Normalize a user-provided post-wake A-tap policy string into `(canonical_str, tap_count)`.
pub fn parse_wake_post_tap(raw: &str) -> Result<(&'static str, u8), String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" | "0" | "off" => Ok(("none", 0)),
        "once" | "1" => Ok(("once", 1)),
        "triple" | "3" | "unlock" => Ok(("triple", 3)),
        other => Err(format!(
            "invalid wake_post_tap `{other}` (expected \"none\", \"once\", or \"triple\")"
        )),
    }
}

fn tap_count_to_label(count: u8) -> &'static str {
    match count {
        0 => "none",
        3 => "triple",
        _ => "once",
    }
}

#[derive(Debug, Clone, Deserialize)]
struct Esp32HttpStatus {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    ip: Option<String>,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    ssid: Option<String>,
    #[serde(default)]
    rssi: Option<i32>,
    #[serde(default)]
    paired: Option<bool>,
    #[serde(default)]
    learned: Option<bool>,
    #[serde(default)]
    learning: Option<bool>,
    #[serde(default)]
    waking: Option<bool>,
    #[serde(default)]
    controller_mac: Option<String>,
    #[serde(default)]
    bt_mac_active: Option<String>,
    #[serde(default)]
    uptime_s: Option<u64>,
    #[serde(default)]
    firmware_version: Option<String>,
    #[serde(default)]
    reset_reason: Option<String>,
    #[serde(default)]
    brownout_count: Option<u32>,
    #[serde(default)]
    power_warning: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredBeacon {
    pub id: String,
    pub ip: String,
    #[serde(default = "default_port_80")]
    pub port: u16,
    #[serde(default)]
    pub paired: bool,
    #[serde(default)]
    pub learned: bool,
}

fn default_port_80() -> u16 {
    80
}

struct Esp32Runtime {
    snapshot: Esp32StatusSnapshot,
    last_wake_trigger: Option<Instant>,
    last_poll_at: Option<Instant>,
    poll_in_flight: bool,
    wake_in_flight: bool,
    discovery_in_flight: bool,
}

/// Manages ESP32 BLE waker discovery, health polling, pairing, learning, and wake requests.
pub struct Esp32Manager {
    conf_path: PathBuf,
    scripts_dir: PathBuf,
    discovery_port: u16,
    wake_post_tap_count: AtomicU8,
    wake_claim_extra_tap: AtomicBool,
    runtime: Mutex<Esp32Runtime>,
}

impl Esp32Manager {
    pub fn new(conf_path: PathBuf) -> Arc<Self> {
        Self::with_options(
            conf_path,
            PathBuf::from("."),
            ESP32_DISCOVERY_UDP_PORT,
            "once",
            true,
        )
    }

    pub fn with_options(
        conf_path: PathBuf,
        scripts_dir: PathBuf,
        discovery_port: u16,
        wake_post_tap: &str,
        wake_claim_extra_tap: bool,
    ) -> Arc<Self> {
        let (tap_label, tap_count) = parse_wake_post_tap(wake_post_tap).unwrap_or(("once", 1));
        let initial_conf = load_waker_conf(&conf_path);
        let initial_snap = match initial_conf {
            Some(c) => Esp32StatusSnapshot {
                state: Esp32OnlineState::Offline,
                paired: true,
                device_id: Some(c.id),
                ip: Some(c.host),
                port: Some(c.port),
                ssid: None,
                rssi_dbm: None,
                firmware_version: None,
                uptime_secs: None,
                ble_state: "unknown".to_string(),
                learned: false,
                learning: false,
                waking: false,
                controller_mac: None,
                bt_mac_active: None,
                reset_reason: None,
                brownout_count: None,
                power_warning: None,
                reboot_supported: None,
                last_heartbeat_unix: None,
                stale: true,
                last_error: None,
                wake_post_tap: tap_label.to_string(),
                wake_claim_extra_tap,
                wake_status: WakeAttemptSummary::default(),
            },
            None => Esp32StatusSnapshot {
                state: Esp32OnlineState::Unpaired,
                paired: false,
                device_id: None,
                ip: None,
                port: None,
                ssid: None,
                rssi_dbm: None,
                firmware_version: None,
                uptime_secs: None,
                ble_state: "unpaired".to_string(),
                learned: false,
                learning: false,
                waking: false,
                controller_mac: None,
                bt_mac_active: None,
                reset_reason: None,
                brownout_count: None,
                power_warning: None,
                reboot_supported: None,
                last_heartbeat_unix: None,
                stale: false,
                last_error: None,
                wake_post_tap: tap_label.to_string(),
                wake_claim_extra_tap,
                wake_status: WakeAttemptSummary::default(),
            },
        };

        Arc::new(Self {
            conf_path,
            scripts_dir,
            discovery_port,
            wake_post_tap_count: AtomicU8::new(tap_count),
            wake_claim_extra_tap: AtomicBool::new(wake_claim_extra_tap),
            runtime: Mutex::new(Esp32Runtime {
                snapshot: initial_snap,
                last_wake_trigger: None,
                last_poll_at: None,
                poll_in_flight: false,
                wake_in_flight: false,
                discovery_in_flight: false,
            }),
        })
    }

    pub fn wake_post_tap(&self) -> &'static str {
        tap_count_to_label(self.wake_post_tap_count.load(Ordering::Relaxed))
    }

    pub fn wake_claim_extra_tap(&self) -> bool {
        self.wake_claim_extra_tap.load(Ordering::Relaxed)
    }

    pub async fn set_wake_post_tap(&self, mode: &str) -> Result<&'static str, String> {
        let (label, count) = parse_wake_post_tap(mode)?;
        self.wake_post_tap_count.store(count, Ordering::Relaxed);
        let mut rt = self.runtime.lock().await;
        rt.snapshot.wake_post_tap = label.to_string();
        Ok(label)
    }

    pub async fn set_wake_claim_extra_tap(&self, enabled: bool) -> bool {
        self.wake_claim_extra_tap.store(enabled, Ordering::Relaxed);
        let mut rt = self.runtime.lock().await;
        rt.snapshot.wake_claim_extra_tap = enabled;
        enabled
    }

    /// Execute an allowlisted USB HID button action via `<scripts_dir>/wake <action>` (no shell).
    pub async fn send_hid_action(&self, action: &str) -> Result<String, String> {
        let arg = match action {
            "a" => "a",
            "unlock" => "unlock",
            "home" => "home",
            other => {
                return Err(format!(
                    "unsupported HID action `{other}` (expected \"a\", \"unlock\", or \"home\")"
                ));
            }
        };
        let wake_bin = self.scripts_dir.join("wake");
        if !wake_bin.is_file() {
            return Err(format!(
                "USB HID helper script not found at {}",
                wake_bin.display()
            ));
        }
        let arg_owned = arg.to_string();
        let output = tokio::task::spawn_blocking(move || {
            std::process::Command::new(&wake_bin)
                .arg(&arg_owned)
                .output()
        })
        .await
        .map_err(|e| format!("HID action task failed: {e}"))?
        .map_err(|e| format!("failed to run wake helper: {e}"))?;

        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            Ok(if stdout.is_empty() {
                format!("USB HID `{arg}` sent")
            } else {
                stdout
            })
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            Err(if stderr.is_empty() {
                format!(
                    "USB HID `{arg}` failed (ensure Switch 2 is awake and USB UDC is configured)"
                )
            } else {
                stderr
            })
        }
    }

    /// Return cached snapshot, marking stale if last heartbeat exceeded threshold.
    pub async fn cached_status(&self) -> Esp32StatusSnapshot {
        let mut rt = self.runtime.lock().await;
        refresh_staleness(&mut rt.snapshot);
        rt.snapshot.clone()
    }

    /// Trigger at most one non-blocking background `/status` probe when `min_interval` has elapsed.
    ///
    /// - Zero polling when no browser is viewing the console (only invoked by Overview/SSE handlers).
    /// - Deduplicated across concurrent browser tabs via `poll_in_flight` + `last_poll_at`.
    /// - Skips silently when no paired ESP32 (`waker.conf`) is configured.
    pub async fn maybe_trigger_background_poll(self: &Arc<Self>, min_interval: Duration) {
        let should_spawn = {
            let mut rt = self.runtime.lock().await;
            if rt.poll_in_flight
                || rt.discovery_in_flight
                || rt.wake_in_flight
                || rt.last_poll_at.is_some_and(|t| t.elapsed() < min_interval)
            {
                false
            } else if !rt.snapshot.paired && !self.conf_path.is_file() {
                rt.last_poll_at = Some(Instant::now());
                false
            } else {
                rt.poll_in_flight = true;
                rt.last_poll_at = Some(Instant::now());
                true
            }
        };

        if should_spawn {
            let mgr = Arc::clone(self);
            tokio::spawn(async move {
                let _ = mgr.poll_status().await;
                let mut rt = mgr.runtime.lock().await;
                rt.poll_in_flight = false;
            });
        }
    }

    /// Actively probe the configured ESP32 `/status` endpoint (single bounded timeout, no infinite retry).
    pub async fn poll_status(&self) -> Esp32StatusSnapshot {
        let now = Instant::now();
        let Some(conf) = load_waker_conf(&self.conf_path) else {
            let mut rt = self.runtime.lock().await;
            rt.last_poll_at = Some(now);
            rt.snapshot.state = Esp32OnlineState::Unpaired;
            rt.snapshot.paired = false;
            rt.snapshot.stale = false;
            rt.snapshot.ble_state = "unpaired".to_string();
            return rt.snapshot.clone();
        };

        match http_request(&conf.host, conf.port, "GET", "/status", None, None).await {
            Ok((200, body)) => {
                if let Ok(parsed) = serde_json::from_str::<Esp32HttpStatus>(&body) {
                    let mut rt = self.runtime.lock().await;
                    rt.last_poll_at = Some(Instant::now());
                    apply_http_status(&mut rt.snapshot, &conf, parsed);
                    return rt.snapshot.clone();
                }
                let mut rt = self.runtime.lock().await;
                rt.last_poll_at = Some(Instant::now());
                rt.snapshot.state = Esp32OnlineState::Offline;
                rt.snapshot.stale = true;
                rt.snapshot.last_error = Some("Invalid JSON from ESP32 /status".into());
                rt.snapshot.clone()
            }
            Ok((code, _)) => {
                let mut rt = self.runtime.lock().await;
                rt.last_poll_at = Some(Instant::now());
                rt.snapshot.state = Esp32OnlineState::Offline;
                rt.snapshot.stale = true;
                rt.snapshot.last_error = Some(format!("ESP32 /status returned HTTP {code}"));
                rt.snapshot.clone()
            }
            Err(err) => {
                let mut rt = self.runtime.lock().await;
                rt.last_poll_at = Some(Instant::now());
                rt.snapshot.state = Esp32OnlineState::Offline;
                rt.snapshot.stale = true;
                rt.snapshot.last_error = Some(err);
                rt.snapshot.clone()
            }
        }
    }

    /// Trigger bounded LAN UDP discovery on port 47995 (deduplicated; updates `waker.conf` if paired device moved IP).
    pub async fn discover(&self) -> Result<Vec<DiscoveredBeacon>, String> {
        {
            let mut rt = self.runtime.lock().await;
            if rt.discovery_in_flight {
                return Err("ESP32 discovery is already in progress".into());
            }
            rt.discovery_in_flight = true;
            rt.snapshot.state = Esp32OnlineState::Discovering;
        }

        let beacons = discover_udp_beacons(self.discovery_port, DISCOVERY_TIMEOUT).await;

        let conf = load_waker_conf(&self.conf_path);
        if let (Ok(ref list), Some(mut existing)) = (&beacons, conf) {
            if let Some(matched) = list
                .iter()
                .find(|b| existing.id == "manual" || b.id.eq_ignore_ascii_case(&existing.id))
            {
                if matched.ip != existing.host || matched.port != existing.port {
                    info!(
                        old_ip = %existing.host,
                        new_ip = %matched.ip,
                        "rediscovered paired ESP32 at updated IP"
                    );
                    existing.host = matched.ip.clone();
                    existing.port = matched.port;
                    existing.id = matched.id.clone();
                    let _ = save_waker_conf(&self.conf_path, &existing);
                }
            }
        }

        {
            let mut rt = self.runtime.lock().await;
            rt.discovery_in_flight = false;
        }
        // Follow up with a single status check
        let _ = self.poll_status().await;
        beacons
    }

    /// Pair with an ESP32 waker at `host:port` (compatible with `deploy/picokvm/wake pair`).
    pub async fn pair(
        &self,
        host: &str,
        port: u16,
        local_hostname: &str,
    ) -> Result<Esp32StatusSnapshot, String> {
        validate_esp32_host(host)?;
        let mut tok_bytes = [0u8; 16];
        rand::rngs::OsRng.fill_bytes(&mut tok_bytes);
        let token = hex::encode(tok_bytes);
        let body = format!("token={token}&host={}", url_encode(local_hostname));

        let (code, resp_body) = http_request(
            host,
            port,
            "POST",
            "/pair",
            Some(&body),
            Some("application/x-www-form-urlencoded"),
        )
        .await?;

        if code != 200 {
            return Err(format!(
                "ESP32 /pair rejected request (HTTP {code}): {resp_body}"
            ));
        }

        let parsed = serde_json::from_str::<Esp32HttpStatus>(&resp_body).ok();
        let dev_id = parsed
            .as_ref()
            .and_then(|p| p.id.clone())
            .unwrap_or_else(|| "manual".to_string());
        let conf = WakerConf {
            id: dev_id,
            host: host.to_string(),
            port,
            token,
        };
        save_waker_conf(&self.conf_path, &conf)?;

        let mut rt = self.runtime.lock().await;
        if let Some(p) = parsed {
            apply_http_status(&mut rt.snapshot, &conf, p);
        } else {
            rt.snapshot.paired = true;
            rt.snapshot.ip = Some(conf.host);
            rt.snapshot.port = Some(conf.port);
            rt.snapshot.device_id = Some(conf.id);
        }
        Ok(rt.snapshot.clone())
    }

    /// Unpair the configured ESP32 waker cleanly.
    pub async fn unpair(&self) -> Result<Esp32StatusSnapshot, String> {
        if let Some(conf) = load_waker_conf(&self.conf_path) {
            let _ = http_request_with_token(&conf, "POST", "/unpair").await;
        }
        let _ = fs::remove_file(&self.conf_path);
        let mut rt = self.runtime.lock().await;
        rt.snapshot.state = Esp32OnlineState::Unpaired;
        rt.snapshot.paired = false;
        rt.snapshot.device_id = None;
        rt.snapshot.ip = None;
        rt.snapshot.port = None;
        rt.snapshot.learned = false;
        rt.snapshot.ble_state = "unpaired".to_string();
        rt.snapshot.stale = false;
        rt.snapshot.last_error = None;
        Ok(rt.snapshot.clone())
    }

    /// Trigger ESP32 BLE Learn Mode (`POST /learn?seconds=30`).
    pub async fn start_learn(&self, seconds: u32) -> Result<String, String> {
        let conf = load_waker_conf(&self.conf_path)
            .ok_or_else(|| "No paired ESP32 BLE waker configured".to_string())?;
        let secs = seconds.clamp(10, 90);
        let path = format!("/learn?seconds={secs}");
        let (code, body) = http_request_with_token(&conf, "POST", &path).await?;
        if code != 200 {
            return Err(format!("ESP32 /learn failed (HTTP {code}): {body}"));
        }
        let mut rt = self.runtime.lock().await;
        rt.snapshot.learning = true;
        rt.snapshot.ble_state = "learning".to_string();
        Ok(body)
    }

    /// Trigger Nintendo Switch 2 BLE wake with request deduplication, bounded single-rediscovery
    /// retry, timeout protection, and asynchronous HDMI signal verification.
    pub async fn trigger_wake<F, Fut>(
        self: &Arc<Self>,
        check_hdmi_active: F,
    ) -> Result<WakeAttemptSummary, String>
    where
        F: Fn() -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = bool> + Send,
    {
        let mut conf = load_waker_conf(&self.conf_path)
            .ok_or_else(|| "No paired ESP32 BLE waker configured".to_string())?;

        // Deduplication & cooldown check
        {
            let mut rt = self.runtime.lock().await;
            if rt.wake_in_flight {
                return Err("Wake request is already in flight (deduplicated)".into());
            }
            if let Some(last) = rt.last_wake_trigger {
                if last.elapsed() < WAKE_COOLDOWN {
                    let rem = WAKE_COOLDOWN
                        .saturating_sub(last.elapsed())
                        .as_secs()
                        .max(1);
                    return Err(format!(
                        "Wake cooldown active; retry in {rem}s to avoid duplicate BLE bursts"
                    ));
                }
            }
            rt.wake_in_flight = true;
            rt.last_wake_trigger = Some(Instant::now());
            rt.snapshot.wake_status = WakeAttemptSummary {
                state: WakeVerifyState::Sending,
                started_at_unix: Some(now_unix_secs()),
                finished_at_unix: None,
                attempts: 1,
                message: format!("Sending BLE wake burst to {}:{}...", conf.host, conf.port),
                error: None,
                hdmi_verified: false,
            };
        }

        // Persist configured post-wake A-tap policy (`none`/`once`/`triple` + optional fresh-connect
        // controller-claim extra tap) BEFORE sending BLE wake, because Switch 2 Dock may power-cycle
        // USB/PicoKVM within ~2s of waking.
        let tap_count = self.wake_post_tap_count.load(Ordering::Relaxed);
        let claim_extra = self.wake_claim_extra_tap.load(Ordering::Relaxed);
        if let Some(parent) = self.conf_path.parent() {
            let marker = parent.join("wake_pending_tap_a");
            if tap_count == 0 {
                let _ = fs::remove_file(&marker);
            } else {
                let content: &[u8] = match (tap_count >= 3, claim_extra) {
                    (false, false) => b"1\n",
                    (false, true) => b"2\n",
                    (true, false) => b"3\n",
                    (true, true) => b"4\n",
                };
                if let Ok(mut f) = File::create(&marker) {
                    let _ = f.write_all(content);
                    let _ = f.sync_all();
                }
            }
            if let Ok(dir) = File::open(parent) {
                let _ = dir.sync_all();
            }
        }

        // Attempt 1
        let mut attempts = 1u32;
        let mut result = http_request_with_token(&conf, "POST", "/wake").await;

        // Bounded retry: at most 1 UDP rediscovery if transport failed (never retry HTTP 401/409!)
        if result.is_err() {
            warn!(
                host = %conf.host,
                "ESP32 wake transport failed; attempting single bounded UDP rediscovery"
            );
            if let Ok(beacons) = discover_udp_beacons(self.discovery_port, DISCOVERY_TIMEOUT).await
            {
                if let Some(matched) = beacons
                    .iter()
                    .find(|b| conf.id == "manual" || b.id.eq_ignore_ascii_case(&conf.id))
                {
                    conf.host = matched.ip.clone();
                    conf.port = matched.port;
                    let _ = save_waker_conf(&self.conf_path, &conf);
                    attempts = 2;
                    result = http_request_with_token(&conf, "POST", "/wake").await;
                }
            }
        }

        let summary = match result {
            Ok((200, _body)) => {
                let s = WakeAttemptSummary {
                    state: WakeVerifyState::SentVerifyingHdmi,
                    started_at_unix: Some(now_unix_secs()),
                    finished_at_unix: None,
                    attempts,
                    message: "BLE wake burst sent; verifying HDMI signal activation (up to 20s)..."
                        .into(),
                    error: None,
                    hdmi_verified: false,
                };
                let mut rt = self.runtime.lock().await;
                rt.wake_in_flight = false;
                rt.snapshot.waking = true;
                rt.snapshot.wake_status = s.clone();
                drop(rt);

                // Spawn bounded post-wake verification task (checks every 1.5s for ~21s):
                // - If PicoKVM stayed powered on (did NOT reboot) and UDC transitions to `configured`,
                //   consume the marker and perform the configured 1x or 3x A tap automatically.
                // - Also verifies HDMI input signal activation.
                let mgr = Arc::clone(self);
                tokio::spawn(async move {
                    let mut verified = false;
                    let mut tapped_in_proc = false;
                    for _ in 0..14 {
                        tokio::time::sleep(Duration::from_millis(1500)).await;
                        if !tapped_in_proc && tap_count > 0 && is_linux_udc_configured() {
                            tapped_in_proc = true;
                            if let Some(parent) = mgr.conf_path.parent() {
                                let _ = fs::remove_file(parent.join("wake_pending_tap_a"));
                            }
                            tokio::time::sleep(Duration::from_millis(1200)).await;
                            let total_taps = tap_count + u8::from(claim_extra);
                            for i in 0..total_taps {
                                match mgr.send_hid_action("a").await {
                                    Ok(_) => {
                                        info!(
                                            tap = i + 1,
                                            total = total_taps,
                                            claim_tap = claim_extra && i == 0,
                                            "in-process post-wake USB HID A tap succeeded"
                                        );
                                    }
                                    Err(e) => {
                                        warn!(tap = i + 1, error = %e, "in-process post-wake A tap failed");
                                        break;
                                    }
                                }
                                if i + 1 < total_taps {
                                    let gap_ms = if claim_extra && i == 0 { 600 } else { 250 };
                                    tokio::time::sleep(Duration::from_millis(gap_ms)).await;
                                }
                            }
                        }
                        if check_hdmi_active().await {
                            verified = true;
                            if tapped_in_proc || tap_count == 0 {
                                break;
                            }
                        }
                    }
                    let mut rt = mgr.runtime.lock().await;
                    rt.snapshot.waking = false;
                    rt.snapshot.wake_status.finished_at_unix = Some(now_unix_secs());
                    rt.snapshot.wake_status.hdmi_verified = verified;
                    if verified {
                        rt.snapshot.wake_status.state = WakeVerifyState::VerifiedHdmiActive;
                        rt.snapshot.wake_status.message =
                            "HDMI input signal confirmed active after BLE wake".into();
                    } else {
                        rt.snapshot.wake_status.state = WakeVerifyState::SentHdmiUnconfirmed;
                        rt.snapshot.wake_status.message =
                            "BLE wake burst was accepted by ESP32, but HDMI signal has not become active yet".into();
                    }
                });

                Ok(s)
            }
            Ok((code, body)) => {
                let err_msg = format!("ESP32 rejected /wake (HTTP {code}): {body}");
                let mut rt = self.runtime.lock().await;
                rt.wake_in_flight = false;
                rt.snapshot.wake_status = WakeAttemptSummary {
                    state: WakeVerifyState::Failed,
                    started_at_unix: rt.snapshot.wake_status.started_at_unix,
                    finished_at_unix: Some(now_unix_secs()),
                    attempts,
                    message: "Wake request rejected by ESP32".into(),
                    error: Some(err_msg.clone()),
                    hdmi_verified: false,
                };
                Err(err_msg)
            }
            Err(err) => {
                let mut rt = self.runtime.lock().await;
                rt.wake_in_flight = false;
                rt.snapshot.state = Esp32OnlineState::Offline;
                rt.snapshot.stale = true;
                rt.snapshot.last_error = Some(err.clone());
                rt.snapshot.wake_status = WakeAttemptSummary {
                    state: WakeVerifyState::Failed,
                    started_at_unix: rt.snapshot.wake_status.started_at_unix,
                    finished_at_unix: Some(now_unix_secs()),
                    attempts,
                    message: "Failed to reach ESP32 BLE waker".into(),
                    error: Some(err.clone()),
                    hdmi_verified: false,
                };
                Err(err)
            }
        };

        summary
    }

    /// Attempt controlled reboot if the running ESP32 firmware exposes `POST /reboot`.
    /// Current stock firmware (`esp32-ns2-waker.ino`) only exposes serial `reboot`, so HTTP 404
    /// is surfaced honestly as unsupported rather than faked.
    pub async fn reboot(&self) -> Result<String, String> {
        let conf = load_waker_conf(&self.conf_path)
            .ok_or_else(|| "No paired ESP32 BLE waker configured".to_string())?;
        let (code, body) = http_request_with_token(&conf, "POST", "/reboot").await?;
        let mut rt = self.runtime.lock().await;
        if code == 200 {
            rt.snapshot.reboot_supported = Some(true);
            Ok("ESP32 reboot command accepted".into())
        } else if code == 404 {
            rt.snapshot.reboot_supported = Some(false);
            Err("Current ESP32 firmware does not expose HTTP /reboot endpoint".into())
        } else {
            Err(format!("ESP32 /reboot failed (HTTP {code}): {body}"))
        }
    }
}

fn apply_http_status(snap: &mut Esp32StatusSnapshot, conf: &WakerConf, parsed: Esp32HttpStatus) {
    let now = now_unix_secs();
    snap.state = Esp32OnlineState::Online;
    snap.paired = parsed.paired.unwrap_or(true);
    snap.device_id = parsed.id.or_else(|| Some(conf.id.clone()));
    snap.ip = parsed.ip.or_else(|| Some(conf.host.clone()));
    snap.port = parsed.port.or(Some(conf.port));
    snap.ssid = parsed.ssid;
    snap.rssi_dbm = parsed.rssi;
    snap.firmware_version = parsed.firmware_version;
    snap.uptime_secs = parsed.uptime_s;
    snap.learned = parsed.learned.unwrap_or(false);
    snap.learning = parsed.learning.unwrap_or(false);
    snap.waking = parsed.waking.unwrap_or(false);
    snap.controller_mac = parsed.controller_mac;
    snap.bt_mac_active = parsed.bt_mac_active;
    snap.reset_reason = parsed.reset_reason;
    snap.brownout_count = parsed.brownout_count;
    snap.power_warning = parsed.power_warning;
    snap.last_heartbeat_unix = Some(now);
    snap.stale = false;
    snap.last_error = None;
    snap.ble_state = if snap.waking {
        "waking".to_string()
    } else if snap.learning {
        "learning".to_string()
    } else if snap.learned {
        "ready".to_string()
    } else {
        "not_learned".to_string()
    };
}

fn refresh_staleness(snap: &mut Esp32StatusSnapshot) {
    if snap.state == Esp32OnlineState::Online {
        let now = now_unix_secs();
        if let Some(hb) = snap.last_heartbeat_unix {
            if now.saturating_sub(hb) > STALE_THRESHOLD_SECS {
                snap.stale = true;
            }
        }
    }
}

pub fn load_waker_conf(path: &Path) -> Option<WakerConf> {
    let text = fs::read_to_string(path).ok()?;
    let mut id = String::new();
    let mut host = String::new();
    let mut port: u16 = 80;
    let mut token = String::new();

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        let val = v.trim().trim_matches('"').trim_matches('\'');
        match k.trim() {
            "WAKER_ID" => id = val.to_string(),
            "WAKER_HOST" => host = val.to_string(),
            "WAKER_PORT" => port = val.parse().unwrap_or(80),
            "WAKER_TOKEN" => token = val.to_string(),
            _ => {}
        }
    }
    if host.is_empty() || token.is_empty() {
        return None;
    }
    if id.is_empty() {
        id = "manual".to_string();
    }
    Some(WakerConf {
        id,
        host,
        port,
        token,
    })
}

pub fn save_waker_conf(path: &Path, conf: &WakerConf) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create waker.conf dir: {e}"))?;
    }
    let body = format!(
        "WAKER_ID={}\nWAKER_HOST={}\nWAKER_PORT={}\nWAKER_TOKEN={}\n",
        conf.id, conf.host, conf.port, conf.token
    );
    let tmp = path.with_extension("conf.tmp");
    {
        let mut f = File::create(&tmp).map_err(|e| format!("create temp waker.conf: {e}"))?;
        f.write_all(body.as_bytes())
            .map_err(|e| format!("write temp waker.conf: {e}"))?;
        f.sync_all()
            .map_err(|e| format!("fsync temp waker.conf: {e}"))?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp, path).map_err(|e| format!("atomic rename waker.conf: {e}"))?;
    if let Some(parent) = path.parent() {
        if let Ok(dir) = File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

async fn discover_udp_beacons(
    port: u16,
    timeout: Duration,
) -> Result<Vec<DiscoveredBeacon>, String> {
    let sock = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0))
        .await
        .map_err(|e| format!("UDP discovery bind failed: {e}"))?;
    let _ = sock.set_broadcast(true);

    let probe = b"DISCOVER_NS2_WAKER";
    let _ = sock
        .send_to(probe, SocketAddrV4::new(Ipv4Addr::BROADCAST, port))
        .await;

    let mut found: Vec<DiscoveredBeacon> = Vec::new();
    let deadline = tokio::time::Instant::now() + timeout;
    let mut buf = [0u8; 1024];

    loop {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            break;
        }
        match tokio::time::timeout(rem, sock.recv_from(&mut buf)).await {
            Ok(Ok((n, _peer))) => {
                if let Ok(text) = std::str::from_utf8(&buf[..n]) {
                    if text.contains("gamestream-ns2-waker") {
                        if let Ok(beacon) = serde_json::from_str::<DiscoveredBeacon>(text.trim()) {
                            if !found.iter().any(|b| b.id == beacon.id && b.ip == beacon.ip) {
                                found.push(beacon);
                            }
                        }
                    }
                }
            }
            _ => break,
        }
    }
    Ok(found)
}

async fn http_request_with_token(
    conf: &WakerConf,
    method: &str,
    path: &str,
) -> Result<(u16, String), String> {
    let addr = format!("{}:{}", conf.host, conf.port);
    let mut stream = tokio::time::timeout(HTTP_TIMEOUT, TcpStream::connect(&addr))
        .await
        .map_err(|_| format!("connect timeout to ESP32 {addr}"))?
        .map_err(|e| format!("connect failed to ESP32 {addr}: {e}"))?;

    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nX-Wake-Token: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        conf.token
    );
    tokio::time::timeout(HTTP_TIMEOUT, stream.write_all(req.as_bytes()))
        .await
        .map_err(|_| "ESP32 HTTP write timeout".to_string())?
        .map_err(|e| format!("ESP32 HTTP write error: {e}"))?;

    read_simple_http_response(&mut stream).await
}

async fn http_request(
    host: &str,
    port: u16,
    method: &str,
    path: &str,
    body: Option<&str>,
    content_type: Option<&str>,
) -> Result<(u16, String), String> {
    let addr = format!("{host}:{port}");
    let mut stream = tokio::time::timeout(HTTP_TIMEOUT, TcpStream::connect(&addr))
        .await
        .map_err(|_| format!("connect timeout to ESP32 {addr}"))?
        .map_err(|e| format!("connect failed to ESP32 {addr}: {e}"))?;

    let payload = body.unwrap_or("");
    let ct_hdr = content_type
        .map(|ct| format!("Content-Type: {ct}\r\n"))
        .unwrap_or_default();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{ct_hdr}Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
        payload.len()
    );
    tokio::time::timeout(HTTP_TIMEOUT, stream.write_all(req.as_bytes()))
        .await
        .map_err(|_| "ESP32 HTTP write timeout".to_string())?
        .map_err(|e| format!("ESP32 HTTP write error: {e}"))?;

    read_simple_http_response(&mut stream).await
}

async fn read_simple_http_response(stream: &mut TcpStream) -> Result<(u16, String), String> {
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 1024];
    let deadline = tokio::time::Instant::now() + HTTP_TIMEOUT;
    while buf.len() < 32 * 1024 {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            return Err("ESP32 HTTP response timeout".into());
        }
        match tokio::time::timeout(rem, stream.read(&mut tmp)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => buf.extend_from_slice(&tmp[..n]),
            Ok(Err(e)) => return Err(format!("ESP32 HTTP read error: {e}")),
            Err(_) => return Err("ESP32 HTTP response timeout".into()),
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let status = text
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| "Malformed HTTP response from ESP32".to_string())?;
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default();
    Ok((status, body))
}

fn validate_esp32_host(host: &str) -> Result<(), String> {
    let trimmed = host.trim();
    if trimmed.is_empty() || trimmed.len() > 253 {
        return Err("Invalid ESP32 host".into());
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
    {
        return Err("ESP32 host contains invalid characters".into());
    }
    Ok(())
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn is_linux_udc_configured() -> bool {
    #[cfg(target_os = "linux")]
    {
        if let Ok(entries) = fs::read_dir("/sys/class/udc") {
            for entry in entries.flatten() {
                if let Ok(st) = fs::read_to_string(entry.path().join("state")) {
                    if st.trim() == "configured" {
                        return true;
                    }
                }
            }
        }
        false
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn mock_esp32_status_and_wake_verification() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();

        tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut s, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = [0u8; 1024];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let body = if req.starts_with("GET /status") {
                    r#"{"ok":true,"id":"AA:BB:CC:DD:EE:FF","ip":"127.0.0.1","port":80,"ssid":"HomeWiFi","rssi":-58,"paired":true,"learned":true,"learning":false,"waking":false,"controller_mac":"11:22:33:44:55:66","bt_mac_active":"11:22:33:44:55:66","uptime_s":1234}"#
                } else if req.starts_with("POST /wake") {
                    r#"{"ok":true,"waking":true,"duration_ms":1800}"#
                } else {
                    r#"{"ok":false}"#
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes()).await;
            }
        });

        let dir = std::env::temp_dir().join(format!("gs-esp32-test-{}", uuid::Uuid::new_v4()));
        let conf_path = dir.join("waker.conf");
        save_waker_conf(
            &conf_path,
            &WakerConf {
                id: "AA:BB:CC:DD:EE:FF".into(),
                host: "127.0.0.1".into(),
                port,
                token: "0123456789abcdef0123456789abcdef".into(),
            },
        )
        .unwrap();

        let mgr = Esp32Manager::new(conf_path);
        let st = mgr.poll_status().await;
        assert_eq!(st.state, Esp32OnlineState::Online);
        assert_eq!(st.rssi_dbm, Some(-58));
        assert!(st.learned);
        assert!(!st.stale);

        let wake = mgr.trigger_wake(|| async { true }).await.unwrap();
        assert_eq!(wake.state, WakeVerifyState::SentVerifyingHdmi);

        // Immediate duplicate wake is deduplicated by cooldown
        assert!(mgr.trigger_wake(|| async { true }).await.is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
