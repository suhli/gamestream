//! Safe system/service state machine, USB Gadget status inspector, and validated atomic TOML
//! configuration editor.
//!
//! Security boundaries:
//! - Strictly allowlisted actions ONLY — no arbitrary shell command execution.
//! - Idempotent operation lock prevents duplicate overlapping restarts/reboots.
//! - Atomic TOML config writes (`tmp` -> validate -> `rename`) prevent unbootable corrupt configs.
//! - Never modifies vendor init scripts, `/etc/inittab`, EDID, DTB, or firmware.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use gamestream_server::{ServerConfig, ServerState};
use media_core::VideoCodec;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tracing::info;

use crate::http::CidrAllowlist;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationPhase {
    Idle,
    Running,
    Succeeded,
    Failed,
}

#[derive(Debug, Clone, Serialize)]
pub struct OperationStatus {
    pub operation_id: Option<String>,
    pub action: Option<String>,
    pub phase: OperationPhase,
    pub message: String,
    pub started_at_unix: Option<u64>,
    pub finished_at_unix: Option<u64>,
    pub error: Option<String>,
}

impl Default for OperationStatus {
    fn default() -> Self {
        Self {
            operation_id: None,
            action: None,
            phase: OperationPhase::Idle,
            message: "Idle".to_string(),
            started_at_unix: None,
            finished_at_unix: None,
            error: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct UsbGadgetStatus {
    pub configured_sink: String,
    pub device_path: String,
    pub device_present: bool,
    pub udc_name: Option<String>,
    pub udc_state: String,
    pub udc_speed: Option<String>,
    pub nintendo_button_layout: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ServiceEntry {
    pub id: &'static str,
    pub name: &'static str,
    pub status: String,
    pub detail: String,
    pub controllable: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct SystemStatusResponse {
    pub version: &'static str,
    pub hostname: String,
    pub server_uuid: String,
    pub uptime_secs: u64,
    pub config_path: Option<String>,
    pub config_writable: bool,
    pub usb_gadget: UsbGadgetStatus,
    pub services: Vec<ServiceEntry>,
    pub operation: OperationStatus,
}

/// Safe subset of `ServerConfig` editable via the Web Management Console.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EditableConfigDto {
    pub hostname: String,
    pub port_offset: u16,
    pub upnp: bool,
    pub mdns_enabled: bool,
    pub pairing_timeout_secs: u64,
    pub session_timeout_secs: u64,
    pub video_codec: String,
    pub enable_h265: bool,
    pub encrypt_video: bool,
    pub video_width: u32,
    pub video_height: u32,
    pub video_fps: u32,
    pub video_bitrate_kbps: u32,
    pub video_fec_percentage: u8,
    pub audio_enabled: bool,
    pub audio_fec_enabled: bool,
    pub nintendo_button_layout: bool,
    pub log_level: String,
    pub web_console_port: u16,
    pub web_console_bind_addr: String,
    pub web_console_allowed_cidrs: Vec<String>,
    pub web_console_allowed_interfaces: Vec<String>,
    #[serde(default = "default_wake_post_tap")]
    pub wake_post_tap: String,
    #[serde(default = "default_wake_claim_extra_tap")]
    pub wake_claim_extra_tap: bool,
}

fn default_wake_post_tap() -> String {
    "once".to_string()
}

fn default_wake_claim_extra_tap() -> bool {
    true
}

impl EditableConfigDto {
    pub fn from_config(cfg: &ServerConfig) -> Self {
        Self {
            hostname: cfg.hostname.clone(),
            port_offset: cfg.port_offset,
            upnp: cfg.upnp,
            mdns_enabled: cfg.mdns_enabled,
            pairing_timeout_secs: cfg.pairing_timeout_secs,
            session_timeout_secs: cfg.session_timeout_secs,
            video_codec: match cfg.video.codec {
                VideoCodec::H264 => "h264".into(),
                VideoCodec::H265 => "h265".into(),
            },
            enable_h265: cfg.video.enable_h265,
            encrypt_video: cfg.video.encrypt_video,
            video_width: cfg.video.width,
            video_height: cfg.video.height,
            video_fps: cfg.video.fps,
            video_bitrate_kbps: cfg.video.bitrate_kbps,
            video_fec_percentage: cfg.video.fec_percentage,
            audio_enabled: cfg.audio.enabled,
            audio_fec_enabled: cfg.audio.fec_enabled,
            nintendo_button_layout: cfg.input.nintendo_button_layout,
            log_level: cfg.observability.log_level.clone(),
            web_console_port: cfg.web_console.port,
            web_console_bind_addr: cfg.web_console.bind_addr.to_string(),
            web_console_allowed_cidrs: cfg.web_console.allowed_cidrs.clone(),
            web_console_allowed_interfaces: cfg.web_console.allowed_interfaces.clone(),
            wake_post_tap: cfg.web_console.wake_post_tap.clone(),
            wake_claim_extra_tap: cfg.web_console.wake_claim_extra_tap,
        }
    }

    /// Validate and apply updates onto a base [`ServerConfig`].
    pub fn apply_to(&self, base: &ServerConfig) -> Result<ServerConfig, String> {
        let hostname = self.hostname.trim();
        if hostname.is_empty() || hostname.len() > 63 {
            return Err("hostname must be 1..=63 characters".into());
        }
        if !hostname
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            return Err("hostname may only contain ASCII letters, digits, '-', '_', '.'".into());
        }
        if !(1280..=1920).contains(&self.video_width) || !(720..=1080).contains(&self.video_height)
        {
            return Err("video resolution must be within 1280x720..=1920x1080".into());
        }
        if !matches!(self.video_fps, 30 | 60) {
            return Err("video_fps must be 30 or 60".into());
        }
        if !(1_000..=50_000).contains(&self.video_bitrate_kbps) {
            return Err("video_bitrate_kbps must be within 1000..=50000".into());
        }
        if self.video_fec_percentage > 50 {
            return Err("video_fec_percentage must be 0..=50".into());
        }
        if !(15..=300).contains(&self.pairing_timeout_secs) {
            return Err("pairing_timeout_secs must be 15..=300".into());
        }
        if !(5..=120).contains(&self.session_timeout_secs) {
            return Err("session_timeout_secs must be 5..=120".into());
        }
        if !matches!(
            self.log_level.as_str(),
            "error" | "warn" | "info" | "debug" | "trace"
        ) {
            return Err("log_level must be one of error, warn, info, debug, trace".into());
        }
        if self.web_console_port != 80
            && self.web_console_port != 443
            && self.web_console_port < 1024
        {
            return Err("web_console_port must be 80, 443, or >= 1024".into());
        }
        let web_bind: std::net::IpAddr = self
            .web_console_bind_addr
            .parse()
            .map_err(|_| "invalid web_console_bind_addr IP address".to_string())?;
        CidrAllowlist::from_strings(&self.web_console_allowed_cidrs)?;
        let (canonical_tap, _) = crate::esp32::parse_wake_post_tap(&self.wake_post_tap)?;

        let codec = match self.video_codec.to_ascii_lowercase().as_str() {
            "h264" => VideoCodec::H264,
            "h265" => VideoCodec::H265,
            _ => return Err("video_codec must be h264 or h265".into()),
        };

        let mut next = base.clone();
        next.hostname = hostname.to_string();
        next.port_offset = self.port_offset;
        next.upnp = self.upnp;
        next.mdns_enabled = self.mdns_enabled;
        next.pairing_timeout_secs = self.pairing_timeout_secs;
        next.session_timeout_secs = self.session_timeout_secs;
        next.video.codec = codec;
        next.video.enable_h265 = self.enable_h265;
        next.video.encrypt_video = self.encrypt_video;
        next.video.width = self.video_width;
        next.video.height = self.video_height;
        next.video.fps = self.video_fps;
        next.video.bitrate_kbps = self.video_bitrate_kbps;
        next.video.fec_percentage = self.video_fec_percentage;
        next.audio.enabled = self.audio_enabled;
        next.audio.fec_enabled = self.audio_fec_enabled;
        next.input.nintendo_button_layout = self.nintendo_button_layout;
        next.observability.log_level = self.log_level.clone();
        next.web_console.port = self.web_console_port;
        next.web_console.bind_addr = web_bind;
        next.web_console.allowed_cidrs = self.web_console_allowed_cidrs.clone();
        next.web_console.allowed_interfaces = self.web_console_allowed_interfaces.clone();
        next.web_console.wake_post_tap = canonical_tap.to_string();
        next.web_console.wake_claim_extra_tap = self.wake_claim_extra_tap;

        // Validate effective ports and check for any TCP/UDP conflict before writing
        next.resolve_effective_ports()?;
        Ok(next)
    }
}

/// Manages controlled system operations with idempotency lock and atomic config persistence.
pub struct SystemManager {
    server_state: Arc<ServerState>,
    config_path: Option<PathBuf>,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    scripts_dir: PathBuf,
    operation: Mutex<OperationStatus>,
}

impl SystemManager {
    pub fn new(
        server_state: Arc<ServerState>,
        config_path: Option<PathBuf>,
        scripts_dir: PathBuf,
    ) -> Arc<Self> {
        Arc::new(Self {
            server_state,
            config_path,
            scripts_dir,
            operation: Mutex::new(OperationStatus::default()),
        })
    }

    pub fn config_path(&self) -> Option<&Path> {
        self.config_path.as_deref()
    }

    pub async fn current_operation(&self) -> OperationStatus {
        self.operation.lock().await.clone()
    }

    pub fn read_usb_gadget_status(&self) -> UsbGadgetStatus {
        let dev_path = &self.server_state.config.input.device_path;
        let device_present = Path::new(dev_path).exists();
        let (udc_name, udc_state, udc_speed) = read_udc_sysfs();
        UsbGadgetStatus {
            configured_sink: self.server_state.config.input.sink.clone(),
            device_path: dev_path.clone(),
            device_present,
            udc_name,
            udc_state,
            udc_speed,
            nintendo_button_layout: self.server_state.config.input.nintendo_button_layout,
        }
    }

    /// Read current editable configuration (from disk if present, otherwise running config).
    pub fn read_editable_config(&self) -> EditableConfigDto {
        if let Some(path) = &self.config_path {
            if let Ok(disk_cfg) = ServerConfig::from_toml_file(path) {
                return EditableConfigDto::from_config(&disk_cfg);
            }
        }
        EditableConfigDto::from_config(&self.server_state.config)
    }

    /// Validate and atomically save configuration to `config_path`.
    pub fn save_editable_config(
        &self,
        dto: &EditableConfigDto,
    ) -> Result<EditableConfigDto, String> {
        let path = self.config_path.as_ref().ok_or_else(|| {
            "streamd was started without --config <file>; configuration persistence is read-only"
                .to_string()
        })?;
        let base =
            ServerConfig::from_toml_file(path).unwrap_or_else(|_| self.server_state.config.clone());
        let updated = dto.apply_to(&base)?;
        let serialized = updated.to_toml_string()?;
        // Double-check roundtrip parse before touching disk
        let reparsed: ServerConfig =
            toml::from_str(&serialized).map_err(|e| format!("TOML verification failed: {e}"))?;
        reparsed.resolve_effective_ports()?;

        let tmp = path.with_extension("toml.tmp");
        {
            let mut f = File::create(&tmp)
                .map_err(|e| format!("failed to create {}: {e}", tmp.display()))?;
            f.write_all(serialized.as_bytes())
                .map_err(|e| format!("failed to write {}: {e}", tmp.display()))?;
            f.sync_all()
                .map_err(|e| format!("failed to fsync {}: {e}", tmp.display()))?;
        }
        fs::rename(&tmp, path)
            .map_err(|e| format!("failed to atomically replace {}: {e}", path.display()))?;
        if let Some(parent) = path.parent() {
            if let Ok(dir) = File::open(parent) {
                let _ = dir.sync_all();
            }
        }
        info!(path = %path.display(), "saved validated streamd configuration atomically");
        Ok(EditableConfigDto::from_config(&reparsed))
    }

    /// Trigger controlled GameStream service restart (idempotent, never arbitrary shell).
    pub async fn restart_gamestream(&self) -> Result<OperationStatus, String> {
        let op_id = self
            .begin_operation(
                "restart_gamestream",
                "Stopping active GameStream session and scheduling service restart...",
            )
            .await?;
        let _ = self.server_state.sessions.lock().await.terminate();
        self.server_state.stop_active_pipeline().await;

        #[cfg(target_os = "linux")]
        {
            let start_script = self.scripts_dir.join("start.sh");
            let stop_script = self.scripts_dir.join("stop.sh");
            let cfg_arg = self
                .config_path
                .clone()
                .unwrap_or_else(|| self.scripts_dir.join("streamd.toml"));

            if start_script.is_file() && stop_script.is_file() {
                // Spawn detached helper using fixed paths (NO user input interpolated!)
                let cmd_str = format!(
                    "sleep 1; {:?} || true; sleep 0.5; {:?} {:?}",
                    stop_script, start_script, cfg_arg
                );
                let spawn_res = std::process::Command::new("/bin/sh")
                    .args(["-c", &cmd_str])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn();
                if let Err(e) = spawn_res {
                    let msg = format!("Failed to schedule service restart: {e}");
                    self.finish_operation(&op_id, OperationPhase::Failed, &msg, Some(msg.clone()))
                        .await;
                    return Err(msg);
                }
                let st = self
                    .finish_operation(
                        &op_id,
                        OperationPhase::Succeeded,
                        "Service restart scheduled; console will reconnect automatically",
                        None,
                    )
                    .await;
                return Ok(st);
            }
        }

        let st = self
            .finish_operation(
                &op_id,
                OperationPhase::Succeeded,
                "Active streaming session & pipeline reset cleanly (no board init scripts present for full process respawn)",
                None,
            )
            .await;
        Ok(st)
    }

    /// Trigger controlled device reboot (Linux only, requires explicit confirmation).
    pub async fn reboot_device(&self) -> Result<OperationStatus, String> {
        let op_id = self
            .begin_operation("reboot_device", "Scheduling controlled device reboot...")
            .await?;
        let _ = self.server_state.sessions.lock().await.terminate();
        self.server_state.stop_active_pipeline().await;

        #[cfg(target_os = "linux")]
        {
            tracing::warn!("Administrator requested controlled device reboot via Web Console");
            let spawn_res = std::process::Command::new("/bin/sh")
                .args(["-c", "sleep 2; sync; /sbin/reboot || reboot"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn();
            match spawn_res {
                Ok(_) => {
                    let st = self
                        .finish_operation(
                            &op_id,
                            OperationPhase::Succeeded,
                            "Device reboot scheduled (2s delay); browser will reconnect when board is back online",
                            None,
                        )
                        .await;
                    Ok(st)
                }
                Err(e) => {
                    let msg = format!("Failed to invoke reboot: {e}");
                    self.finish_operation(&op_id, OperationPhase::Failed, &msg, Some(msg.clone()))
                        .await;
                    Err(msg)
                }
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let msg = "Device reboot is only available on Linux target hardware".to_string();
            self.finish_operation(&op_id, OperationPhase::Failed, &msg, Some(msg.clone()))
                .await;
            Err(msg)
        }
    }

    pub async fn begin_operation(&self, action: &str, message: &str) -> Result<String, String> {
        let mut op = self.operation.lock().await;
        if op.phase == OperationPhase::Running {
            return Err(format!(
                "Another system operation ({}) is already running",
                op.action.as_deref().unwrap_or("unknown")
            ));
        }
        let id = uuid::Uuid::new_v4().to_string();
        *op = OperationStatus {
            operation_id: Some(id.clone()),
            action: Some(action.to_string()),
            phase: OperationPhase::Running,
            message: message.to_string(),
            started_at_unix: Some(now_unix_secs()),
            finished_at_unix: None,
            error: None,
        };
        Ok(id)
    }

    pub async fn finish_operation(
        &self,
        op_id: &str,
        phase: OperationPhase,
        message: &str,
        error: Option<String>,
    ) -> OperationStatus {
        let mut op = self.operation.lock().await;
        if op.operation_id.as_deref() == Some(op_id) {
            op.phase = phase;
            op.message = message.to_string();
            op.finished_at_unix = Some(now_unix_secs());
            op.error = error;
        }
        op.clone()
    }
}

fn read_udc_sysfs() -> (Option<String>, String, Option<String>) {
    #[cfg(target_os = "linux")]
    {
        if let Ok(entries) = fs::read_dir("/sys/class/udc") {
            if let Some(entry) = entries.flatten().next() {
                let name = entry.file_name().to_string_lossy().into_owned();
                let state = fs::read_to_string(entry.path().join("state"))
                    .map(|s| s.trim().to_string())
                    .unwrap_or_else(|_| "unknown".to_string());
                let speed = fs::read_to_string(entry.path().join("current_speed"))
                    .map(|s| s.trim().to_string())
                    .ok();
                return (Some(name), state, speed);
            }
        }
        (None, "none".to_string(), None)
    }
    #[cfg(not(target_os = "linux"))]
    {
        (None, "unavailable_on_host".to_string(), None)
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

    #[test]
    fn editable_config_validates_bounds_and_port_conflicts() {
        let base = ServerConfig::default();
        let mut dto = EditableConfigDto::from_config(&base);
        dto.video_bitrate_kbps = 15_000;
        dto.port_offset = 1000;
        let updated = dto.apply_to(&base).unwrap();
        assert_eq!(updated.port_offset, 1000);
        assert_eq!(updated.video.bitrate_kbps, 15_000);

        // Reject out-of-range bitrate
        dto.video_bitrate_kbps = 999_999;
        assert!(dto.apply_to(&base).is_err());

        // Reject invalid CIDR
        dto.video_bitrate_kbps = 15_000;
        dto.web_console_allowed_cidrs = vec!["not-a-cidr/99".into()];
        assert!(dto.apply_to(&base).is_err());
    }
}
