//! TOML server configuration and defaults for embedded and desktop test environments.

use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::path::{Path, PathBuf};

#[cfg(feature = "backend-rv1106")]
use backend_rv1106::Rv1106Config;
use backend_test::NetworkFaultProfile;
use gamestream_protocol::{
    DEFAULT_AUDIO_PORT, DEFAULT_CONTROL_PORT, DEFAULT_HTTPS_PORT, DEFAULT_HTTP_PORT,
    DEFAULT_RTSP_PORT, DEFAULT_VIDEO_PORT,
};
use media_core::VideoCodec;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    /// Hostname advertised via mDNS and `/serverinfo`.
    pub hostname: String,
    /// Bind address (e.g., `0.0.0.0` or `127.0.0.1`).
    pub bind_addr: IpAddr,
    /// Optional explicit IPv4 advertised in `/serverinfo` and RTSP `sessionUrl0`.
    pub advertise_ip: Option<Ipv4Addr>,
    /// MAC address reported in `/serverinfo`.
    pub mac_address: String,

    /// Port assignments (base GameStream ports before applying `port_offset`).
    pub http_port: u16,
    pub https_port: u16,
    pub rtsp_port: u16,
    pub video_port: u16,
    pub control_port: u16,
    pub audio_port: u16,
    /// Global non-negative port offset applied once to all GameStream ports
    /// (`http_port`, `https_port`, `rtsp_port`, `video_port`, `control_port`, `audio_port`).
    /// Does NOT affect mDNS (`5353`), local Management API, or UPnP SSDP (`1900`).
    pub port_offset: u16,
    /// Enable automatic UPnP IGD WAN port mapping for the effective GameStream ports.
    pub upnp: bool,
    /// Optional management HTTP API port (disabled when `None`; not affected by `port_offset`).
    pub management_port: Option<u16>,
    /// Bind address for the optional management HTTP API (defaults to loopback `127.0.0.1`).
    pub management_bind_addr: IpAddr,

    /// Enable `_nvstream._tcp.local.` mDNS broadcaster.
    pub mdns_enabled: bool,

    /// Persistent directory for `server.cert.pem`, `server.key.pem`, `server_uuid.txt`, `paired_clients.json`.
    pub data_dir: PathBuf,

    /// Optional static PIN used only for automated tests or headless kiosk pairing.
    /// In normal interactive usage leave `None` and submit the Moonlight PIN via CLI or `/api/pin`.
    pub static_pin: Option<String>,
    /// Pairing timeout in seconds.
    pub pairing_timeout_secs: u64,
    /// Control channel / session inactivity timeout in seconds.
    pub session_timeout_secs: u64,

    /// Video pipeline configuration.
    pub video: VideoSettings,
    /// Rockchip RV1106 native capture/encode process configuration.
    #[cfg(feature = "backend-rv1106")]
    pub rv1106: Rv1106Config,
    /// Audio pipeline configuration.
    pub audio: AudioSettings,
    /// Input backend configuration.
    pub input: InputSettings,
    /// Observability configuration (high-frequency logging disabled by default).
    pub observability: ObservabilitySettings,
    /// Embedded Web Management Console configuration (disabled by default; never mapped via UPnP).
    pub web_console: WebConsoleSettings,
    /// Optional test-only fault injection (disabled by default).
    pub test_faults: NetworkFaultProfile,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct WebConsoleSettings {
    /// Enable the embedded Web Management Console HTTP/HTTPS server.
    pub enabled: bool,
    /// Bind address for the Web Management Console (default `0.0.0.0`, restricted by `allowed_cidrs`).
    pub bind_addr: IpAddr,
    /// TCP port for the Web Management Console (separate from GameStream ports; never UPnP-mapped).
    pub port: u16,
    /// Allowed client IP CIDR ranges (default: loopback + RFC1918 LAN + Tailscale CGNAT/ULA).
    pub allowed_cidrs: Vec<String>,
    /// Optional local network interface allowlist (empty = allow any interface matching `allowed_cidrs`).
    pub allowed_interfaces: Vec<String>,
    /// Serve the Web Management Console over HTTPS (reusing server TLS certificate in `data_dir`).
    pub tls_enabled: bool,
    /// Web admin session TTL in seconds (default 24h).
    pub session_ttl_secs: u64,
    /// Metrics sampling interval in milliseconds when active (default 1000 ms / 1 Hz).
    pub metrics_interval_ms: u64,
    /// Bounded in-memory ring buffer size for metrics history (default 3600 = 1 hour @ 1 Hz).
    pub metrics_history_capacity: usize,
    /// Bounded in-memory ring buffer size for structured logs (default 2000 entries).
    pub log_buffer_capacity: usize,
    /// Maximum concurrent browser HDMI preview viewers (default 2).
    pub preview_max_clients: usize,
    /// Maximum queued frames per preview viewer before dropping stale frames (default 3).
    pub preview_max_queue_frames: usize,
    /// Path to ESP32 BLE waker configuration file (`waker.conf`).
    pub waker_conf_path: PathBuf,
    /// Path to `tailscaled` Unix socket.
    pub tailscale_socket: String,
    /// Path to `tailscaled` persistent state file.
    pub tailscale_state: PathBuf,
    /// Directory containing deployment helper scripts (`start.sh`, `stop.sh`, `wake`, `usb-gamepad.sh`).
    pub scripts_dir: PathBuf,
    /// Post-BLE-wake USB HID A-button tap behavior: `"none"`, `"once"` (default), or `"triple"` (unlock).
    pub wake_post_tap: String,
    /// When true (default), add 1 preliminary A press on fresh USB controller connection after wake
    /// so Switch / Switch 2 can claim/register the newly enumerated 1P controller before the action tap(s).
    pub wake_claim_extra_tap: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoSettings {
    /// Backend selector: `"test-synthetic"`, `"test-file"`, `"rv1106"`.
    pub source: String,
    /// Encoder selector: `"passthrough"`, `"rv1106"`.
    pub encoder: String,
    /// Optional path to a looping Annex-B `.h264` or `.h265` file (when `source = "test-file"`).
    pub file_path: Option<PathBuf>,
    pub codec: VideoCodec,
    pub enable_h265: bool,
    pub encrypt_video: bool,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub fec_percentage: u8,
    pub max_queue_frames: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioSettings {
    pub enabled: bool,
    /// Backend selector: `"test-silence"`, `"test-sine"`, `"unavailable"`, `"rv1106"`.
    pub source: String,
    pub fec_enabled: bool,
    pub max_queue_packets: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct InputSettings {
    /// Backend selector: `"log"`, `"noop"`, `"usb-gadget"`.
    pub sink: String,
    /// Linux USB HID gadget device path (used when `sink = "usb-gadget"`).
    pub device_path: String,
    pub nintendo_button_layout: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ObservabilitySettings {
    pub log_level: String,
    /// Periodically log runtime performance summaries (`0` = disabled by default).
    pub stats_log_interval_secs: u64,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            hostname: "PicoKVM-GameStream".to_string(),
            bind_addr: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            advertise_ip: None,
            mac_address: "02:00:00:11:06:01".to_string(),
            http_port: DEFAULT_HTTP_PORT,
            https_port: DEFAULT_HTTPS_PORT,
            rtsp_port: DEFAULT_RTSP_PORT,
            video_port: DEFAULT_VIDEO_PORT,
            control_port: DEFAULT_CONTROL_PORT,
            audio_port: DEFAULT_AUDIO_PORT,
            port_offset: 0,
            upnp: false,
            management_port: None,
            management_bind_addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
            mdns_enabled: true,
            data_dir: PathBuf::from("./data"),
            static_pin: None,
            pairing_timeout_secs: 60,
            session_timeout_secs: 15,
            video: VideoSettings::default(),
            #[cfg(feature = "backend-rv1106")]
            rv1106: Rv1106Config::default(),
            audio: AudioSettings::default(),
            input: InputSettings::default(),
            observability: ObservabilitySettings::default(),
            web_console: WebConsoleSettings::default(),
            test_faults: NetworkFaultProfile::default(),
        }
    }
}

impl Default for WebConsoleSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            bind_addr: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            port: 8080,
            allowed_cidrs: vec![
                "127.0.0.0/8".to_string(),
                "10.0.0.0/8".to_string(),
                "172.16.0.0/12".to_string(),
                "192.168.0.0/16".to_string(),
                "100.64.0.0/10".to_string(),
                "::1/128".to_string(),
                "fc00::/7".to_string(),
                "fe80::/10".to_string(),
            ],
            allowed_interfaces: Vec::new(),
            tls_enabled: false,
            session_ttl_secs: 86_400,
            metrics_interval_ms: 1_000,
            metrics_history_capacity: 3_600,
            log_buffer_capacity: 2_000,
            preview_max_clients: 2,
            preview_max_queue_frames: 3,
            waker_conf_path: PathBuf::from("/userdata/gamestream/data/waker.conf"),
            tailscale_socket: "/run/tailscale/tailscaled.sock".to_string(),
            tailscale_state: PathBuf::from("/userdata/tailscale/tailscaled.state"),
            scripts_dir: PathBuf::from("."),
            wake_post_tap: "once".to_string(),
            wake_claim_extra_tap: true,
        }
    }
}

impl Default for VideoSettings {
    fn default() -> Self {
        Self {
            source: "test-synthetic".to_string(),
            encoder: "passthrough".to_string(),
            file_path: None,
            codec: VideoCodec::H264,
            enable_h265: false,
            encrypt_video: true,
            width: 1280,
            height: 720,
            fps: 60,
            bitrate_kbps: 10_000,
            fec_percentage: 20,
            max_queue_frames: 3,
        }
    }
}

impl Default for AudioSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            source: "test-silence".to_string(),
            fec_enabled: true,
            max_queue_packets: 8,
        }
    }
}

impl Default for InputSettings {
    fn default() -> Self {
        Self {
            sink: "log".to_string(),
            device_path: "/run/gamestream/hidg-gamepad".to_string(),
            nintendo_button_layout: true,
        }
    }
}

impl Default for ObservabilitySettings {
    fn default() -> Self {
        Self {
            log_level: "info".to_string(),
            stats_log_interval_secs: 0,
        }
    }
}

/// Final effective GameStream listening ports computed once from raw config ports + `port_offset`.
///
/// Port `0` retains OS ephemeral allocation semantics (used by automated tests).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectivePorts {
    pub http: u16,
    pub https: u16,
    pub rtsp: u16,
    pub video: u16,
    pub control: u16,
    pub audio: u16,
}

impl ServerConfig {
    /// Compute and validate the final effective GameStream ports from base ports + `port_offset`.
    ///
    /// - Preserves ephemeral port `0` when the base port is `0`.
    /// - Uses `checked_add` to reject any `u16` overflow (`> 65535`).
    /// - Rejects same-protocol port collisions across TCP (`http`, `https`, `rtsp`, and overlapping
    ///   `management_port`) and UDP (`video`, `control`, `audio`, `rtsp`).
    /// - Does NOT mutate `self`, ensuring `port_offset` can never be accidentally double-applied.
    pub fn resolve_effective_ports(&self) -> Result<EffectivePorts, String> {
        let apply = |name: &str, base: u16| -> Result<u16, String> {
            if base == 0 {
                return Ok(0);
            }
            base.checked_add(self.port_offset).ok_or_else(|| {
                format!(
                    "port overflow for {name}: base port {base} + port_offset {} exceeds 65535",
                    self.port_offset
                )
            })
        };

        let ports = EffectivePorts {
            http: apply("http_port", self.http_port)?,
            https: apply("https_port", self.https_port)?,
            rtsp: apply("rtsp_port", self.rtsp_port)?,
            video: apply("video_port", self.video_port)?,
            control: apply("control_port", self.control_port)?,
            audio: apply("audio_port", self.audio_port)?,
        };

        // Check same-protocol TCP port conflicts (non-ephemeral ports only)
        let mut tcp_ports: Vec<(&str, u16)> = vec![
            ("http", ports.http),
            ("https", ports.https),
            ("rtsp", ports.rtsp),
        ];
        if let Some(mgmt) = self.management_port {
            let addrs_overlap = self.bind_addr.is_unspecified()
                || self.management_bind_addr.is_unspecified()
                || self.bind_addr == self.management_bind_addr;
            if addrs_overlap {
                tcp_ports.push(("management", mgmt));
            }
        }
        if self.web_console.enabled {
            let addrs_overlap = self.bind_addr.is_unspecified()
                || self.web_console.bind_addr.is_unspecified()
                || self.bind_addr == self.web_console.bind_addr;
            if addrs_overlap {
                tcp_ports.push(("web_console", self.web_console.port));
            }
        }
        check_protocol_conflicts("TCP", &tcp_ports)?;

        // Check same-protocol UDP port conflicts (RTSP listens on UDP too)
        let udp_ports = [
            ("video", ports.video),
            ("control", ports.control),
            ("audio", ports.audio),
            ("rtsp", ports.rtsp),
        ];
        check_protocol_conflicts("UDP", &udp_ports)?;

        Ok(ports)
    }

    pub fn from_toml_file(path: &Path) -> Result<Self, String> {
        let content = std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read config {}: {e}", path.display()))?;
        toml::from_str(&content)
            .map_err(|e| format!("failed to parse TOML {}: {e}", path.display()))
    }

    pub fn to_toml_string(&self) -> Result<String, String> {
        toml::to_string_pretty(self).map_err(|e| format!("failed to serialize TOML: {e}"))
    }

    /// Resolve the IPv4 address advertised to Moonlight clients in `/serverinfo` & `/launch`.
    pub fn resolved_advertise_ipv4(&self) -> Ipv4Addr {
        if let Some(ip) = self.advertise_ip {
            return ip;
        }
        if let IpAddr::V4(v4) = self.bind_addr {
            if !v4.is_unspecified() {
                return v4;
            }
        }
        detect_primary_ipv4().unwrap_or(Ipv4Addr::LOCALHOST)
    }
}

/// Zero-dependency primary IPv4 route detection using an unconnected UDP socket.
pub fn detect_primary_ipv4() -> Option<Ipv4Addr> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    match sock.local_addr().ok()?.ip() {
        IpAddr::V4(v4) if !v4.is_loopback() => Some(v4),
        _ => None,
    }
}

fn check_protocol_conflicts(proto: &str, entries: &[(&str, u16)]) -> Result<(), String> {
    for i in 0..entries.len() {
        let (name_a, port_a) = entries[i];
        if port_a == 0 {
            continue;
        }
        for &(name_b, port_b) in &entries[i + 1..] {
            if port_b == 0 {
                continue;
            }
            if port_a == port_b {
                return Err(format!(
                    "{proto} port conflict: `{name_a}` and `{name_b}` both resolve to port {port_a}"
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toml_config_roundtrip() {
        let cfg = ServerConfig::default();
        let text = cfg.to_toml_string().unwrap();
        let parsed: ServerConfig = toml::from_str(&text).unwrap();
        assert_eq!(parsed.hostname, cfg.hostname);
        assert_eq!(parsed.http_port, 47989);
        assert_eq!(parsed.port_offset, 0);
        assert!(!parsed.upnp);
        assert_eq!(parsed.video.fec_percentage, 20);
        assert_eq!(parsed.observability.stats_log_interval_secs, 0);
    }

    #[test]
    fn port_offset_zero_keeps_defaults() {
        let cfg = ServerConfig::default();
        let eff = cfg.resolve_effective_ports().unwrap();
        assert_eq!(eff.https, 47984);
        assert_eq!(eff.http, 47989);
        assert_eq!(eff.video, 47998);
        assert_eq!(eff.control, 47999);
        assert_eq!(eff.audio, 48000);
        assert_eq!(eff.rtsp, 48010);
    }

    #[test]
    fn port_offset_1000_shifts_all_gamestream_ports_only() {
        let cfg = ServerConfig {
            port_offset: 1000,
            management_port: Some(47991),
            ..Default::default()
        };
        let eff = cfg.resolve_effective_ports().unwrap();
        assert_eq!(eff.https, 48984);
        assert_eq!(eff.http, 48989);
        assert_eq!(eff.video, 48998);
        assert_eq!(eff.control, 48999);
        assert_eq!(eff.audio, 49000);
        assert_eq!(eff.rtsp, 49010);
        // Calling resolve_effective_ports multiple times never double-applies offset
        assert_eq!(cfg.resolve_effective_ports().unwrap(), eff);
        // Management port is untouched by port_offset
        assert_eq!(cfg.management_port, Some(47991));
    }

    #[test]
    fn custom_base_ports_combine_with_offset() {
        let cfg = ServerConfig {
            https_port: 50000,
            http_port: 50005,
            video_port: 50010,
            control_port: 50011,
            audio_port: 50012,
            rtsp_port: 50020,
            port_offset: 200,
            ..Default::default()
        };
        let eff = cfg.resolve_effective_ports().unwrap();
        assert_eq!(eff.https, 50200);
        assert_eq!(eff.http, 50205);
        assert_eq!(eff.video, 50210);
        assert_eq!(eff.control, 50211);
        assert_eq!(eff.audio, 50212);
        assert_eq!(eff.rtsp, 50220);
    }

    #[test]
    fn port_offset_rejects_overflow_negative_toml_and_conflicts() {
        // Overflow: 48010 + 18000 > 65535
        let overflow = ServerConfig {
            port_offset: 18000,
            ..Default::default()
        };
        let err = overflow.resolve_effective_ports().unwrap_err();
        assert!(err.contains("overflow"), "unexpected err: {err}");

        // Negative port_offset rejected by TOML parser (u16)
        assert!(toml::from_str::<ServerConfig>("port_offset = -100\n").is_err());

        // TCP conflict: http == https
        let tcp_conflict = ServerConfig {
            http_port: 47984,
            https_port: 47984,
            ..Default::default()
        };
        let err = tcp_conflict.resolve_effective_ports().unwrap_err();
        assert!(err.contains("TCP port conflict"), "unexpected err: {err}");

        // UDP conflict: video == control
        let udp_conflict = ServerConfig {
            video_port: 48000,
            audio_port: 48000,
            ..Default::default()
        };
        let err = udp_conflict.resolve_effective_ports().unwrap_err();
        assert!(err.contains("UDP port conflict"), "unexpected err: {err}");

        // Management port colliding with offset HTTP port on overlapping bind address
        let mgmt_conflict = ServerConfig {
            port_offset: 1000,
            management_port: Some(48989),
            ..Default::default()
        };
        let err = mgmt_conflict.resolve_effective_ports().unwrap_err();
        assert!(err.contains("TCP port conflict"), "unexpected err: {err}");
    }

    #[test]
    fn ephemeral_zero_ports_are_preserved() {
        let cfg = ServerConfig {
            http_port: 0,
            https_port: 0,
            rtsp_port: 0,
            video_port: 0,
            control_port: 0,
            audio_port: 0,
            port_offset: 1000,
            ..Default::default()
        };
        let eff = cfg.resolve_effective_ports().unwrap();
        assert_eq!(
            eff,
            EffectivePorts {
                http: 0,
                https: 0,
                rtsp: 0,
                video: 0,
                control: 0,
                audio: 0,
            }
        );
    }
}
