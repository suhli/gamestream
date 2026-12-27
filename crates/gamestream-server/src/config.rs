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

    /// Port assignments.
    pub http_port: u16,
    pub https_port: u16,
    pub rtsp_port: u16,
    pub video_port: u16,
    pub control_port: u16,
    pub audio_port: u16,
    /// Optional management HTTP API port (disabled when `None`).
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
    /// Optional test-only fault injection (disabled by default).
    pub test_faults: NetworkFaultProfile,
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
            test_faults: NetworkFaultProfile::default(),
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

impl ServerConfig {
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
        assert_eq!(parsed.video.fec_percentage, 20);
        assert_eq!(parsed.observability.stats_log_interval_secs, 0);
    }
}
