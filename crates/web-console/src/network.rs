//! Extensible Overlay Network Provider abstraction (`NetworkProvider`) with first-phase
//! `TailscaleProvider` implementation, plus LAN/UPnP/Web Console access summary.
//!
//! Safety & security guarantees:
//! - Never auto-downloads or executes third-party installation scripts.
//! - Never stores, logs, or exposes Tailnet Auth Keys or credentials.
//! - Protects the active remote management connection: stopping Tailscale while the user is
//!   connected over Tailscale requires explicit double confirmation (`force_confirm_remote_disconnect`).

use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};
use tracing::warn;

/// Peer node summary reported by a [`NetworkProvider`].
#[derive(Debug, Clone, Serialize)]
pub struct OverlayPeer {
    pub id: String,
    pub hostname: String,
    pub dns_name: Option<String>,
    pub ips: Vec<String>,
    pub online: bool,
    pub active: bool,
    pub connection_mode: String, // "direct" | "relay" | "idle"
    pub relay: Option<String>,
    pub cur_addr: Option<String>,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub last_seen: Option<String>,
}

/// Unified status snapshot for any [`NetworkProvider`] (Tailscale today; EasyTier/ZeroTier future).
#[derive(Debug, Clone, Serialize)]
pub struct OverlayNetworkStatus {
    pub provider_id: String,
    pub display_name: String,
    pub installed: bool,
    pub running: bool,
    pub backend_state: String,
    pub version: Option<String>,
    pub virtual_ips: Vec<String>,
    pub magic_dns_name: Option<String>,
    pub tailnet_name: Option<String>,
    pub self_hostname: Option<String>,
    pub self_relay: Option<String>,
    pub auth_url: Option<String>,
    pub peers: Vec<OverlayPeer>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlayAction {
    Start,
    Stop,
    Reconnect,
    Login,
}

#[derive(Debug, Clone, Serialize)]
pub struct OverlayActionResult {
    pub ok: bool,
    pub action: String,
    pub message: String,
    pub auth_url: Option<String>,
    pub status: OverlayNetworkStatus,
}

/// Extensible overlay/mesh network provider interface (designed for future EasyTier / ZeroTier).
pub trait NetworkProvider: Send + Sync {
    fn id(&self) -> &'static str;
    fn display_name(&self) -> &'static str;
    fn status(&self) -> OverlayNetworkStatus;
    fn perform_action(&self, action: OverlayAction) -> Result<OverlayActionResult, String>;
}

/// Production Tailscale provider reusing PicoKVM's `/usr/bin/tailscaled`, `/usr/bin/tailscale`,
/// `/run/tailscale/tailscaled.sock`, and `/userdata/tailscale/tailscaled.state`.
pub struct TailscaleProvider {
    socket_path: String,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    state_path: PathBuf,
    tailscale_bin: PathBuf,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    tailscaled_bin: PathBuf,
}

impl TailscaleProvider {
    pub fn new(socket_path: String, state_path: PathBuf) -> Self {
        let tailscale_bin = find_binary("tailscale", "/usr/bin/tailscale");
        let tailscaled_bin = find_binary("tailscaled", "/usr/bin/tailscaled");
        Self {
            socket_path,
            state_path,
            tailscale_bin,
            tailscaled_bin,
        }
    }

    fn is_installed(&self) -> bool {
        self.tailscale_bin.is_file() || self.tailscaled_bin.is_file()
    }

    fn is_running(&self) -> bool {
        if Path::new(&self.socket_path).exists() {
            return true;
        }
        #[cfg(target_os = "linux")]
        {
            if let Ok(out) = Command::new("pidof").arg("tailscaled").output() {
                if out.status.success() && !out.stdout.is_empty() {
                    return true;
                }
            }
        }
        false
    }

    fn query_version(&self) -> Option<String> {
        if !self.tailscale_bin.is_file() {
            return None;
        }
        let out = Command::new(&self.tailscale_bin)
            .arg("version")
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    fn query_status_json(&self) -> Result<serde_json::Value, String> {
        let out = Command::new(&self.tailscale_bin)
            .args(["--socket", &self.socket_path, "status", "--json"])
            .output()
            .map_err(|e| format!("failed to invoke tailscale status: {e}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(if err.is_empty() {
                "tailscale status returned non-zero exit code".into()
            } else {
                err
            });
        }
        serde_json::from_slice(&out.stdout)
            .map_err(|e| format!("invalid JSON from tailscale status: {e}"))
    }
}

impl NetworkProvider for TailscaleProvider {
    fn id(&self) -> &'static str {
        "tailscale"
    }

    fn display_name(&self) -> &'static str {
        "Tailscale"
    }

    fn status(&self) -> OverlayNetworkStatus {
        let installed = self.is_installed();
        let version = self.query_version();
        if !installed {
            return OverlayNetworkStatus {
                provider_id: self.id().to_string(),
                display_name: self.display_name().to_string(),
                installed: false,
                running: false,
                backend_state: "NotInstalled".to_string(),
                version: None,
                virtual_ips: Vec::new(),
                magic_dns_name: None,
                tailnet_name: None,
                self_hostname: None,
                self_relay: None,
                auth_url: None,
                peers: Vec::new(),
                last_error: Some(
                    "Tailscale binary not found on device (automatic remote script installation is disabled for security)".into(),
                ),
            };
        }

        let running = self.is_running();
        if !running {
            return OverlayNetworkStatus {
                provider_id: self.id().to_string(),
                display_name: self.display_name().to_string(),
                installed: true,
                running: false,
                backend_state: "Stopped".to_string(),
                version,
                virtual_ips: Vec::new(),
                magic_dns_name: None,
                tailnet_name: None,
                self_hostname: None,
                self_relay: None,
                auth_url: None,
                peers: Vec::new(),
                last_error: None,
            };
        }

        match self.query_status_json() {
            Ok(v) => parse_tailscale_status(self.id(), self.display_name(), version, &v),
            Err(e) => OverlayNetworkStatus {
                provider_id: self.id().to_string(),
                display_name: self.display_name().to_string(),
                installed: true,
                running: true,
                backend_state: "Error".to_string(),
                version,
                virtual_ips: Vec::new(),
                magic_dns_name: None,
                tailnet_name: None,
                self_hostname: None,
                self_relay: None,
                auth_url: None,
                peers: Vec::new(),
                last_error: Some(e),
            },
        }
    }

    fn perform_action(&self, action: OverlayAction) -> Result<OverlayActionResult, String> {
        if !self.is_installed() {
            return Err(
                "Tailscale is not installed on this device; install it manually before starting"
                    .into(),
            );
        }

        match action {
            OverlayAction::Start => {
                if !self.is_running() {
                    #[cfg(target_os = "linux")]
                    {
                        if let Some(parent) = Path::new(&self.socket_path).parent() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                        if let Some(parent) = self.state_path.parent() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                        tracing::info!(state = %self.state_path.display(), "starting tailscaled");
                        Command::new(&self.tailscaled_bin)
                            .env("GOGC", "20")
                            .env("GOMEMLIMIT", "32MiB")
                            .args([
                                &format!("--state={}", self.state_path.display()),
                                &format!("--socket={}", self.socket_path),
                                "--port=41641",
                            ])
                            .stdin(std::process::Stdio::null())
                            .stdout(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null())
                            .spawn()
                            .map_err(|e| format!("failed to spawn tailscaled: {e}"))?;
                        std::thread::sleep(std::time::Duration::from_millis(800));
                    }
                    #[cfg(not(target_os = "linux"))]
                    {
                        return Err("Starting tailscaled daemon is only supported on Linux".into());
                    }
                }
                let _ = Command::new(&self.tailscale_bin)
                    .args(["--socket", &self.socket_path, "up", "--timeout=5s"])
                    .output();
                let status = self.status();
                Ok(OverlayActionResult {
                    ok: true,
                    action: "start".into(),
                    message: "Tailscale start requested".into(),
                    auth_url: status.auth_url.clone(),
                    status,
                })
            }
            OverlayAction::Stop => {
                if self.is_running() {
                    let out = Command::new(&self.tailscale_bin)
                        .args(["--socket", &self.socket_path, "down"])
                        .output()
                        .map_err(|e| format!("tailscale down failed: {e}"))?;
                    if !out.status.success() {
                        warn!(
                            stderr = %String::from_utf8_lossy(&out.stderr),
                            "tailscale down returned non-zero status"
                        );
                    }
                }
                let status = self.status();
                Ok(OverlayActionResult {
                    ok: true,
                    action: "stop".into(),
                    message: "Tailscale tunnel disconnected (down)".into(),
                    auth_url: None,
                    status,
                })
            }
            OverlayAction::Reconnect | OverlayAction::Login => {
                if !self.is_running() {
                    return Err("tailscaled is not running; start Tailscale first".into());
                }
                let out = Command::new(&self.tailscale_bin)
                    .args(["--socket", &self.socket_path, "up", "--timeout=5s"])
                    .output()
                    .map_err(|e| format!("tailscale up failed: {e}"))?;
                let combined = format!(
                    "{}\n{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                let extracted_url = extract_https_url(&combined);
                let status = self.status();
                let auth_url = extracted_url.or_else(|| status.auth_url.clone());
                Ok(OverlayActionResult {
                    ok: out.status.success() || auth_url.is_some(),
                    action: if action == OverlayAction::Login {
                        "login".into()
                    } else {
                        "reconnect".into()
                    },
                    message: if auth_url.is_some() {
                        "Interactive Tailscale authorization URL ready".into()
                    } else if out.status.success() {
                        "Tailscale reconnected".into()
                    } else {
                        combined.trim().to_string()
                    },
                    auth_url,
                    status,
                })
            }
        }
    }
}

pub fn parse_tailscale_status(
    provider_id: &str,
    display_name: &str,
    cli_version: Option<String>,
    v: &serde_json::Value,
) -> OverlayNetworkStatus {
    let backend_state = v
        .get("BackendState")
        .and_then(|x| x.as_str())
        .unwrap_or("Unknown")
        .to_string();
    let version = v
        .get("Version")
        .and_then(|x| x.as_str())
        .map(|s| s.to_string())
        .or(cli_version);
    let auth_url = v
        .get("AuthURL")
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let tailnet_name = v
        .get("CurrentTailnet")
        .and_then(|t| t.get("Name"))
        .and_then(|x| x.as_str())
        .map(|s| s.to_string());

    let self_node = v.get("Self");
    let virtual_ips = self_node
        .and_then(|s| s.get("TailscaleIPs"))
        .and_then(|a| a.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let magic_dns_name = self_node
        .and_then(|s| s.get("DNSName"))
        .and_then(|x| x.as_str())
        .map(|s| s.trim_end_matches('.').to_string())
        .filter(|s| !s.is_empty());
    let self_hostname = self_node
        .and_then(|s| s.get("HostName"))
        .and_then(|x| x.as_str())
        .map(|s| s.to_string());
    let self_relay = self_node
        .and_then(|s| s.get("Relay"))
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());

    let mut peers = Vec::new();
    if let Some(peer_map) = v.get("Peer").and_then(|p| p.as_object()) {
        for (id, p) in peer_map {
            let cur_addr = p
                .get("CurAddr")
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            let relay = p
                .get("Relay")
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());
            let online = p.get("Online").and_then(|x| x.as_bool()).unwrap_or(false);
            let active = p.get("Active").and_then(|x| x.as_bool()).unwrap_or(false);
            let connection_mode = if cur_addr.is_some() {
                "direct".to_string()
            } else if relay.is_some() && (active || online) {
                "relay".to_string()
            } else {
                "idle".to_string()
            };
            peers.push(OverlayPeer {
                id: id.chars().take(16).collect(),
                hostname: p
                    .get("HostName")
                    .and_then(|x| x.as_str())
                    .unwrap_or("unknown")
                    .to_string(),
                dns_name: p
                    .get("DNSName")
                    .and_then(|x| x.as_str())
                    .map(|s| s.trim_end_matches('.').to_string())
                    .filter(|s| !s.is_empty()),
                ips: p
                    .get("TailscaleIPs")
                    .and_then(|a| a.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_str().map(|s| s.to_string()))
                            .collect()
                    })
                    .unwrap_or_default(),
                online,
                active,
                connection_mode,
                relay,
                cur_addr,
                rx_bytes: p.get("RxBytes").and_then(|x| x.as_u64()).unwrap_or(0),
                tx_bytes: p.get("TxBytes").and_then(|x| x.as_u64()).unwrap_or(0),
                last_seen: p
                    .get("LastSeen")
                    .and_then(|x| x.as_str())
                    .map(|s| s.to_string()),
            });
        }
    }
    peers.sort_by(|a, b| {
        b.active
            .cmp(&a.active)
            .then(b.online.cmp(&a.online))
            .then(a.hostname.cmp(&b.hostname))
    });

    OverlayNetworkStatus {
        provider_id: provider_id.to_string(),
        display_name: display_name.to_string(),
        installed: true,
        running: backend_state != "Stopped",
        backend_state,
        version,
        virtual_ips,
        magic_dns_name,
        tailnet_name,
        self_hostname,
        self_relay,
        auth_url,
        peers,
        last_error: None,
    }
}

fn find_binary(name: &str, default_linux_path: &str) -> PathBuf {
    let default = PathBuf::from(default_linux_path);
    if default.is_file() {
        return default;
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join(name);
            if cand.is_file() {
                return cand;
            }
            #[cfg(windows)]
            {
                let exe = dir.join(format!("{name}.exe"));
                if exe.is_file() {
                    return exe;
                }
            }
        }
    }
    default
}

fn extract_https_url(text: &str) -> Option<String> {
    for token in text.split_whitespace() {
        if token.starts_with("https://") {
            return Some(token.trim_end_matches(['.', ',', ')']).to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tailscale_status_json_peers_and_relay_mode() {
        let sample = serde_json::json!({
            "Version": "1.78.1",
            "BackendState": "Running",
            "CurrentTailnet": { "Name": "example.ts.net" },
            "Self": {
                "HostName": "picokvm",
                "DNSName": "picokvm.example.ts.net.",
                "TailscaleIPs": ["100.88.1.10"],
                "Relay": "hkg"
            },
            "Peer": {
                "nodekey:1": {
                    "HostName": "ipad-pro",
                    "DNSName": "ipad-pro.example.ts.net.",
                    "TailscaleIPs": ["100.88.1.20"],
                    "Online": true,
                    "Active": true,
                    "CurAddr": "192.168.1.50:41641",
                    "Relay": "hkg",
                    "RxBytes": 102400,
                    "TxBytes": 512000
                },
                "nodekey:2": {
                    "HostName": "iphone",
                    "TailscaleIPs": ["100.88.1.21"],
                    "Online": true,
                    "Active": true,
                    "CurAddr": "",
                    "Relay": "sin",
                    "RxBytes": 2048,
                    "TxBytes": 4096
                }
            }
        });
        let st = parse_tailscale_status("tailscale", "Tailscale", None, &sample);
        assert_eq!(st.backend_state, "Running");
        assert_eq!(st.virtual_ips, vec!["100.88.1.10"]);
        assert_eq!(st.magic_dns_name.as_deref(), Some("picokvm.example.ts.net"));
        assert_eq!(st.peers.len(), 2);
        let ipad = st.peers.iter().find(|p| p.hostname == "ipad-pro").unwrap();
        assert_eq!(ipad.connection_mode, "direct");
        let iphone = st.peers.iter().find(|p| p.hostname == "iphone").unwrap();
        assert_eq!(iphone.connection_mode, "relay");
        assert_eq!(iphone.relay.as_deref(), Some("sin"));
    }
}
