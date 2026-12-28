//! `streamd` — Lightweight embedded GameStream streaming daemon.
//!
//! Supports TOML configuration, CLI overrides, interactive PIN/control commands via stdin,
//! optional management HTTP API, single-core Cortex-A7 Tokio runtime tuning, and graceful shutdown.

use std::io::BufRead;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use backend_test::LogInputSink;
#[cfg(feature = "backend-usb-gadget")]
use backend_usb_gadget::{BootATapCount, UsbGadgetConfig, UsbGadgetInputSink, UsbGamepadProfile};
use clap::Parser;
use gamestream_server::{start_server, ServerConfig, StreamBackendFactory};
use input_core::{GamepadState, InputError, InputSink};
use media_core::VideoCodec;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

/// Silent no-op input sink for headless testing (`input.sink = "noop"`).
struct NoopInputSink;

impl InputSink for NoopInputSink {
    fn name(&self) -> &'static str {
        "noop"
    }

    fn on_gamepad_connected(&self, _controller_index: u8) -> Result<(), InputError> {
        Ok(())
    }

    fn on_gamepad_disconnected(&self, _controller_index: u8) -> Result<(), InputError> {
        Ok(())
    }

    fn update_gamepad(&self, _state: &GamepadState) -> Result<(), InputError> {
        Ok(())
    }

    fn reset_all(&self) -> Result<(), InputError> {
        Ok(())
    }
}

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

    /// Global non-negative port offset applied to all GameStream ports (default: 0).
    #[arg(long)]
    port_offset: Option<u16>,

    /// Enable automatic UPnP IGD port mapping for GameStream WAN access.
    #[arg(long)]
    upnp: bool,

    /// Optional management HTTP API port (disabled by default).
    #[arg(long)]
    mgmt_port: Option<u16>,

    /// Enable the embedded Web Management Console.
    #[arg(long)]
    web_console: bool,

    /// Override Web Management Console listening port (default: 8080; implies --web-console).
    #[arg(long)]
    web_port: Option<u16>,

    /// Directory for certificates, server UUID, and paired clients JSON.
    #[arg(long)]
    data_dir: Option<PathBuf>,

    /// Override video source (`rv1106`, `test-file`, or `test-synthetic`).
    #[arg(long)]
    video_source: Option<String>,

    /// Override input sink (`log`, `noop`, or `usb-gadget`).
    #[arg(long)]
    input_sink: Option<String>,

    /// Override Linux USB HID gadget device path (e.g. `/run/gamestream/hidg-gamepad`).
    #[arg(long)]
    hid_device: Option<String>,

    /// Override path to the native RV1106 `stream-capture` binary.
    #[arg(long)]
    capture_binary: Option<PathBuf>,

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

fn main() -> Result<()> {
    let cli = Cli::parse();

    if cli.print_default_config {
        let toml = ServerConfig::default()
            .to_toml_string()
            .map_err(|e| anyhow!(e))?;
        println!("{toml}");
        return Ok(());
    }

    // Tune Tokio runtime for single-core ARMv7 Cortex-A7 (256MB DDR3L) vs multi-core hosts:
    // on 1-CPU targets, current_thread avoids work-stealing thread overhead and cuts RSS.
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let runtime = if cpus <= 1 {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(4)
            .build()
            .context("building single-core Tokio current_thread runtime")?
    } else {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(cpus.min(4))
            .max_blocking_threads(8)
            .enable_all()
            .build()
            .context("building multi-thread Tokio runtime")?
    };

    runtime.block_on(async_main(cli, cpus))
}

async fn async_main(cli: Cli, cpus: usize) -> Result<()> {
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
    if let Some(off) = cli.port_offset {
        cfg.port_offset = off;
    }
    if cli.upnp {
        cfg.upnp = true;
    }
    if let Some(p) = cli.mgmt_port {
        cfg.management_port = Some(p);
    }
    if cli.web_console {
        cfg.web_console.enabled = true;
    }
    if let Some(p) = cli.web_port {
        cfg.web_console.enabled = true;
        cfg.web_console.port = p;
    }
    if let Some(d) = cli.data_dir {
        cfg.data_dir = d;
    }
    if let Some(src) = cli.video_source {
        cfg.video.source = src;
    }
    if let Some(sink) = cli.input_sink {
        cfg.input.sink = sink;
    }
    if let Some(dev) = cli.hid_device {
        cfg.input.device_path = dev;
    }
    if let Some(bin) = cli.capture_binary {
        #[cfg(feature = "backend-rv1106")]
        {
            cfg.rv1106.capture_binary = bin.to_string_lossy().into_owned();
        }
        #[cfg(not(feature = "backend-rv1106"))]
        {
            let _ = bin;
            return Err(anyhow!(
                "--capture-binary requires building streamd with the `backend-rv1106` feature"
            ));
        }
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
                #[cfg(feature = "backend-rv1106")]
                {
                    cfg.rv1106.enable_h265 = true;
                }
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

    #[cfg(feature = "web-console")]
    let log_buffer = {
        let buf = web_console::logs::LogBuffer::new(cfg.web_console.log_buffer_capacity);
        init_logging_with_buffer(&cfg.observability.log_level, buf.clone());
        buf
    };
    #[cfg(not(feature = "web-console"))]
    init_logging(&cfg.observability.log_level);

    info!(
        cpus,
        runtime = if cpus <= 1 {
            "current_thread"
        } else {
            "multi_thread"
        },
        video_source = %cfg.video.source,
        audio_source = %cfg.audio.source,
        input_sink = %cfg.input.sink,
        port_offset = cfg.port_offset,
        upnp = cfg.upnp,
        "starting streamd"
    );

    if cfg.video.source == "rv1106" {
        #[cfg(feature = "backend-rv1106")]
        info!(
            capture_binary = %cfg.rv1106.capture_binary,
            video_device = %cfg.rv1106.video_device,
            subdev_device = %cfg.rv1106.subdev_device,
            capture_buffers = cfg.rv1106.capture_buffers,
            encoder_buffers = cfg.rv1106.encoder_buffers,
            gop = cfg.rv1106.gop,
            low_latency = cfg.rv1106.low_latency,
            allow_hw_scale = cfg.rv1106.allow_hw_scale,
            "RV1106 dual-process hardware backend selected"
        );
    }
    let input_sink: Arc<dyn InputSink> = match cfg.input.sink.as_str() {
        "log" => Arc::new(LogInputSink::new()),
        "noop" => Arc::new(NoopInputSink),
        "usb-gadget" => {
            #[cfg(feature = "backend-usb-gadget")]
            {
                let usb_cfg = UsbGadgetConfig {
                    profile: UsbGamepadProfile::SwitchHid,
                    device_path: cfg.input.device_path.clone(),
                    nintendo_button_layout: cfg.input.nintendo_button_layout,
                };
                let boot_a_taps = parse_boot_a_taps(std::env::var(BOOT_A_TAPS_ENV).ok().as_deref());
                let sink = match boot_a_taps {
                    Some(taps) => {
                        info!(
                            taps = taps.count(),
                            device = %cfg.input.device_path,
                            "arming one-shot post-BLE-wake A tap sequence on usb-gadget sink"
                        );
                        UsbGadgetInputSink::new_with_post_wake_a_taps(usb_cfg, taps)
                    }
                    None => UsbGadgetInputSink::new(usb_cfg),
                }
                .map_err(|e| {
                    anyhow!(
                        "failed to initialize usb-gadget input sink on `{}`: {e}",
                        cfg.input.device_path
                    )
                })?;
                Arc::new(sink)
            }
            #[cfg(not(feature = "backend-usb-gadget"))]
            {
                return Err(anyhow!(
                    "input.sink = \"usb-gadget\" requested, but streamd was built without the `backend-usb-gadget` feature"
                ));
            }
        }
        other => {
            return Err(anyhow!(
                "unsupported input.sink `{other}` (expected \"log\", \"noop\", or \"usb-gadget\")"
            ));
        }
    };

    // Register SIGTERM handler before start_server() (which may take ~1s on first-run RSA keygen)
    // so early SIGTERM shuts down cleanly instead of terminating with the default signal action.
    #[cfg(unix)]
    let sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();

    let config_path_opt = cli.config.clone();
    let web_enabled = cfg.web_console.enabled;
    let factory = Arc::new(StreamBackendFactory::new(input_sink));
    let handle = start_server(cfg, factory).await.map_err(|e| anyhow!(e))?;

    #[cfg(feature = "web-console")]
    let web_handle = if web_enabled {
        let opts = web_console::WebConsoleOptions {
            config_path: config_path_opt,
            log_buffer: Some(log_buffer),
            ..Default::default()
        };
        match web_console::start_web_console(handle.state.clone(), opts).await {
            Ok(wh) => Some(wh),
            Err(e) => {
                warn!(
                    error = %e,
                    "Web Management Console failed to start; continuing core GameStream server unaffected"
                );
                None
            }
        }
    } else {
        None
    };
    #[cfg(not(feature = "web-console"))]
    {
        let _ = config_path_opt;
        if web_enabled {
            warn!("web_console.enabled = true in config, but streamd was built without the `web-console` feature");
        }
    }

    info!(
        "Interactive commands on stdin: `pin <4-digits>`, `status`, `clients`, `unpair <uid>`, `cancel`, `idr`, `bitrate <kbps>`, `metrics`, `quit`"
    );

    // M2: Read stdin on a detached OS thread (NOT Tokio's blocking pool) so an open idle stdin
    // pipe or foreground terminal never blocks Tokio runtime shutdown when SIGTERM/SIGINT arrives.
    let (stdin_tx, mut stdin_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let _ = std::thread::Builder::new()
        .name("streamd-stdin".into())
        .spawn(move || {
            let stdin = std::io::stdin();
            for line in stdin.lock().lines() {
                match line {
                    Ok(l) => {
                        if stdin_tx.send(l).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });

    let state = handle.state.clone();
    let (quit_tx, mut quit_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        while let Some(line) = stdin_rx.recv().await {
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
                Some("idr") => {
                    let queued = state.request_video_idr().await;
                    info!(queued, "IDR request dispatched");
                }
                Some("bitrate") => {
                    if let Some(Ok(br)) = parts.next().map(|s| s.parse::<u32>()) {
                        if (100..=200_000).contains(&br) {
                            let queued = state.set_video_bitrate_kbps(br).await;
                            info!(bitrate_kbps = br, queued, "bitrate update dispatched");
                        } else {
                            warn!(
                                bitrate_kbps = br,
                                "invalid bitrate (expected 100..=200000 kbps)"
                            );
                        }
                    } else {
                        warn!("usage: bitrate <100..=200000>");
                    }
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
                    warn!(cmd = other, "unknown command (try: pin, status, clients, unpair, cancel, idr, bitrate, metrics, quit)");
                }
                None => {}
            }
        }
    });

    #[cfg(unix)]
    wait_for_shutdown_signal(&mut quit_rx, sigterm).await;
    #[cfg(not(unix))]
    wait_for_shutdown_signal(&mut quit_rx).await;

    #[cfg(feature = "web-console")]
    if let Some(wh) = web_handle {
        wh.shutdown().await;
    }
    handle.shutdown().await;
    info!("streamd stopped cleanly");
    Ok(())
}

#[cfg(unix)]
async fn wait_for_shutdown_signal(
    quit_rx: &mut tokio::sync::oneshot::Receiver<()>,
    sigterm: Option<tokio::signal::unix::Signal>,
) {
    // Wait for explicit `Ok(())` from stdin `quit`/`exit`. If stdin is `/dev/null` or closes
    // (daemon background mode), the oneshot sender is dropped (`Err(_)`), which MUST NOT shut
    // down streamd — keep running until SIGINT / SIGTERM.
    let mut stdin_active = true;

    if let Some(mut sigterm) = sigterm {
        loop {
            if stdin_active {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {
                        info!("received SIGINT, shutting down gracefully...");
                        return;
                    }
                    _ = sigterm.recv() => {
                        info!("received SIGTERM, shutting down gracefully...");
                        return;
                    }
                    res = &mut *quit_rx => {
                        if res.is_ok() {
                            info!("received quit command, shutting down gracefully...");
                            return;
                        }
                        stdin_active = false;
                    }
                }
            } else {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {
                        info!("received SIGINT, shutting down gracefully...");
                        return;
                    }
                    _ = sigterm.recv() => {
                        info!("received SIGTERM, shutting down gracefully...");
                        return;
                    }
                }
            }
        }
    }

    wait_for_ctrl_c_or_quit(quit_rx).await;
}

#[cfg(not(unix))]
async fn wait_for_shutdown_signal(quit_rx: &mut tokio::sync::oneshot::Receiver<()>) {
    wait_for_ctrl_c_or_quit(quit_rx).await;
}

async fn wait_for_ctrl_c_or_quit(quit_rx: &mut tokio::sync::oneshot::Receiver<()>) {
    let mut stdin_active = true;
    loop {
        if stdin_active {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    info!("received Ctrl-C, shutting down gracefully...");
                    return;
                }
                res = &mut *quit_rx => {
                    if res.is_ok() {
                        info!("received quit command, shutting down gracefully...");
                        return;
                    }
                    stdin_active = false;
                }
            }
        } else {
            let _ = tokio::signal::ctrl_c().await;
            info!("received Ctrl-C, shutting down gracefully...");
            return;
        }
    }
}

#[cfg(not(feature = "web-console"))]
fn init_logging(level: &str) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(level));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .compact()
        .init();
}

#[cfg(feature = "web-console")]
fn init_logging_with_buffer(level: &str, buffer: Arc<web_console::logs::LogBuffer>) {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(level));
    let fmt_layer = tracing_subscriber::fmt::layer()
        .with_target(false)
        .compact();
    let collector = web_console::LogCollectorLayer::new(buffer);
    tracing_subscriber::registry()
        .with(filter)
        .with(fmt_layer)
        .with(collector)
        .init();
}

#[cfg(feature = "backend-usb-gadget")]
const BOOT_A_TAPS_ENV: &str = "GAMESTREAM_BOOT_A_TAPS";

#[cfg(feature = "backend-usb-gadget")]
fn parse_boot_a_taps(raw: Option<&str>) -> Option<BootATapCount> {
    match raw {
        None | Some("") | Some("0") => None,
        Some("1") => Some(BootATapCount::Once),
        Some("2") => Some(BootATapCount::OnceWithClaim),
        Some("3") => Some(BootATapCount::Triple),
        Some("4") => Some(BootATapCount::TripleWithClaim),
        Some(other) => {
            warn!(
                env = BOOT_A_TAPS_ENV,
                value = other,
                "ignoring unsupported boot A tap count (expected 1, 2, 3, or 4 to arm sequence)"
            );
            None
        }
    }
}

#[cfg(all(test, feature = "backend-usb-gadget"))]
mod tests {
    use super::*;

    #[test]
    fn parse_boot_a_taps_accepts_only_explicit_one_through_four() {
        assert_eq!(parse_boot_a_taps(None), None);
        assert_eq!(parse_boot_a_taps(Some("")), None);
        assert_eq!(parse_boot_a_taps(Some("0")), None);
        assert_eq!(parse_boot_a_taps(Some("1")), Some(BootATapCount::Once));
        assert_eq!(
            parse_boot_a_taps(Some("2")),
            Some(BootATapCount::OnceWithClaim)
        );
        assert_eq!(parse_boot_a_taps(Some("3")), Some(BootATapCount::Triple));
        assert_eq!(
            parse_boot_a_taps(Some("4")),
            Some(BootATapCount::TripleWithClaim)
        );
        for invalid in ["5", "-1", " 1", "1 ", "once", "triple", "unlock", "none"] {
            assert_eq!(
                parse_boot_a_taps(Some(invalid)),
                None,
                "invalid env value `{invalid}` must fail closed"
            );
        }
    }
}
