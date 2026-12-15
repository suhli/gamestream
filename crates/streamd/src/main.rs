//! `streamd` — Lightweight embedded GameStream streaming daemon.
//!
//! Supports TOML configuration, CLI overrides, interactive PIN entry via stdin,
//! optional management HTTP API, and graceful shutdown.

use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use clap::Parser;
use gamestream_server::{start_server, ServerConfig, TestBackendFactory};
use media_core::VideoCodec;
use tokio::io::{AsyncBufReadExt, BufReader};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "streamd",
    version,
    about = "Lightweight embedded GameStream server compatible with Moonlight clients"
)]
struct Cli {
    /// Path to TOML configuration file.
    #[arg(short, long)]
    config: Option<PathBuf>,

    /// Print the default TOML configuration and exit.
    #[arg(long)]
    print_default_config: bool,

    /// Override advertised host name.
    #[arg(long)]
    hostname: Option<String>,

    /// Override advertised IPv4 address (auto-detected if omitted).
    #[arg(long)]
    advertise_ip: Option<Ipv4Addr>,

    /// Override HTTP discovery/pairing port (default: 47989).
    #[arg(long)]
    http_port: Option<u16>,

    /// Override HTTPS mTLS port (default: 47984).
    #[arg(long)]
    https_port: Option<u16>,

    /// Override RTSP port (default: 48010).
    #[arg(long)]
    rtsp_port: Option<u16>,

    /// Optional management HTTP API port (disabled by default).
    #[arg(long)]
    mgmt_port: Option<u16>,

    /// Directory for certificates, server UUID, and paired clients JSON.
    #[arg(long)]
    data_dir: Option<PathBuf>,

    /// Pre-encoded Annex-B `.h264` or `.h265` file to loop (switches source to `test-file`).
    #[arg(long)]
    video_file: Option<PathBuf>,

    /// Video codec (`h264` or `h265`).
    #[arg(long)]
    codec: Option<String>,

    /// Video bitrate in kbps.
    #[arg(long)]
    bitrate_kbps: Option<u32>,

    /// Disable mDNS `_nvstream._tcp.local.` broadcasting (manual IP connect only).
    #[arg(long)]
    no_mdns: bool,

    /// Optional static PIN (primarily for automated testing or headless setups).
    #[arg(long)]
    static_pin: Option<String>,

    /// Log filter level (`error`, `warn`, `info`, `debug`, `trace`).
    #[arg(long)]
    log_level: Option<String>,

    /// Enable periodic runtime stats logging every N seconds (`0` = disabled).
    #[arg(long)]
    stats_interval_secs: Option<u64>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    if cli.print_default_config {
        let toml = ServerConfig::default()
            .to_toml_string()
            .map_err(|e| anyhow!(e))?;
        println!("{toml}");
        return Ok(());
    }

    let mut cfg = match &cli.config {
        Some(path) => ServerConfig::from_toml_file(path)
            .map_err(|e| anyhow!(e))
            .with_context(|| format!("loading config {}", path.display()))?,
        None => ServerConfig::default(),
    };

    if let Some(h) = cli.hostname {
        cfg.hostname = h;
    }
    if let Some(ip) = cli.advertise_ip {
        cfg.advertise_ip = Some(ip);
    }
    if let Some(p) = cli.http_port {
        cfg.http_port = p;
    }
    if let Some(p) = cli.https_port {
        cfg.https_port = p;
    }
    if let Some(p) = cli.rtsp_port {
        cfg.rtsp_port = p;
    }
    if let Some(p) = cli.mgmt_port {
        cfg.management_port = Some(p);
    }
    if let Some(d) = cli.data_dir {
        cfg.data_dir = d;
    }
    if let Some(file) = cli.video_file {
        cfg.video.source = "test-file".to_string();
        cfg.video.file_path = Some(file);
    }
    if let Some(codec) = cli.codec {
        match codec.to_ascii_lowercase().as_str() {
            "h264" | "avc" => {
                cfg.video.codec = VideoCodec::H264;
            }
            "h265" | "hevc" => {
                cfg.video.codec = VideoCodec::H265;
                cfg.video.enable_h265 = true;
            }
            other => return Err(anyhow!("unsupported codec `{other}` (use h264 or h265)")),
        }
    }
    if let Some(br) = cli.bitrate_kbps {
        cfg.video.bitrate_kbps = br;
    }
    if cli.no_mdns {
        cfg.mdns_enabled = false;
    }
    if let Some(pin) = cli.static_pin {
        cfg.static_pin = Some(pin);
    }
    if let Some(level) = cli.log_level {
        cfg.observability.log_level = level;
    }
    if let Some(secs) = cli.stats_interval_secs {
        cfg.observability.stats_log_interval_secs = secs;
    }

    init_logging(&cfg.observability.log_level);

    // Explicitly warn if hardware backends are selected before hardware SDK bring-up
    if cfg.video.source == "rv1106" || cfg.input.sink == "usb-gadget" {
        warn!("RV1106 / USB Gadget hardware backends are boundary stubs awaiting physical PicoKVM SDK bring-up");
    }

    let factory = Arc::new(TestBackendFactory::default());
    let handle = start_server(cfg, factory).await.map_err(|e| anyhow!(e))?;

    info!(
        "Interactive commands on stdin: `pin <4-digits>`, `status`, `clients`, `unpair <uid>`, `cancel`, `metrics`, `quit`"
    );

    // Spawn interactive stdin command loop alongside Ctrl-C shutdown
    let state = handle.state.clone();
    let (quit_tx, mut quit_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        let stdin = tokio::io::stdin();
        let mut lines = BufReader::new(stdin).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let mut parts = trimmed.split_whitespace();
            match parts.next() {
                Some("pin") => {
                    if let Some(pin) = parts.next() {
                        state.pin_broker.submit_pin(pin.to_string()).await;
                        info!("submitted pairing PIN");
                    } else {
                        warn!("usage: pin <4-digits>");
                    }
                }
                Some("status") => {
                    let s = state.sessions.lock().await.status();
                    println!("{}", serde_json::to_string_pretty(&s).unwrap_or_default());
                }
                Some("clients") => {
                    let c = state.paired_clients.lock().await.list();
                    for client in c {
                        println!(
                            "unique_id={} name={} fp={}",
                            client.unique_id, client.name, client.cert_fingerprint
                        );
                    }
                }
                Some("unpair") => {
                    if let Some(uid) = parts.next() {
                        let removed = state
                            .paired_clients
                            .lock()
                            .await
                            .remove_by_unique_id(uid)
                            .unwrap_or(false);
                        if state
                            .sessions
                            .lock()
                            .await
                            .terminate_if_client(uid)
                            .is_some()
                        {
                            state.stop_active_pipeline().await;
                        }
                        info!(unique_id = uid, removed, "unpair processed");
                    } else {
                        warn!("usage: unpair <unique_id>");
                    }
                }
                Some("cancel") => {
                    let existed = state.sessions.lock().await.terminate().is_some();
                    state.stop_active_pipeline().await;
                    info!(existed, "session terminated by operator");
                }
                Some("metrics") => {
                    let snap = state.metrics.snapshot();
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&snap).unwrap_or_default()
                    );
                }
                Some("quit" | "exit") => {
                    let _ = quit_tx.send(());
                    break;
                }
                Some(other) => {
                    warn!(cmd = other, "unknown command (try: pin, status, clients, unpair, cancel, metrics, quit)");
                }
                None => {}
            }
        }
    });

    tokio::select! {
        _ = tokio::signal::ctrl_c() => {
            info!("received Ctrl-C, shutting down gracefully...");
        }
        _ = &mut quit_rx => {
            info!("received quit command, shutting down gracefully...");
        }
    }

    handle.shutdown().await;
    info!("streamd stopped cleanly");
    Ok(())
}

fn init_logging(level: &str) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(level));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .compact()
        .init();
}
