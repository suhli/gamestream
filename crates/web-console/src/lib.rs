//! Embedded lightweight Web Management Console server for `streamd`.
//!
//! Runs on a dedicated management port separate from GameStream ports (and NEVER mapped via UPnP),
//! with independent admin authentication, CIDR allowlisting, optional HTTPS, lazy 1 Hz metrics,
//! bounded structured logging, ESP32 BLE wake control, Tailscale management, and low-latency
//! fMP4/MSE HDMI live preview.

pub mod api;
pub mod assets;
pub mod auth;
pub mod esp32;
pub mod http;
pub mod input;
pub mod logs;
pub mod metrics;
pub mod network;
pub mod preview;
pub mod system;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gamestream_server::ServerState;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;
use tracing::{debug, info, warn};

use crate::api::ConsoleContext;
use crate::auth::AuthManager;
use crate::esp32::Esp32Manager;
use crate::http::{read_http_request, CidrAllowlist, HttpResponse};
use crate::input::WebInputController;
use crate::logs::LogBuffer;
use crate::metrics::{HardwareSensorProvider, MetricsCollector};
use crate::network::{NetworkProvider, TailscaleProvider};
use crate::preview::{PreviewHub, WebRtcPreviewManager};
use crate::system::SystemManager;

pub use logs::{LogCollectorLayer, LogEntry};

/// Optional dependency overrides for embedding or testing the Web Console.
#[derive(Default)]
pub struct WebConsoleOptions {
    pub config_path: Option<PathBuf>,
    pub log_buffer: Option<Arc<LogBuffer>>,
    pub network_provider: Option<Arc<dyn NetworkProvider>>,
    pub hardware_sensors: Option<Arc<dyn HardwareSensorProvider>>,
}

/// Running Web Management Console handle with bound address and graceful shutdown.
pub struct WebConsoleHandle {
    pub local_addr: SocketAddr,
    pub tls_enabled: bool,
    pub context: Arc<ConsoleContext>,
    shutdown_tx: watch::Sender<bool>,
    tasks: Vec<JoinHandle<()>>,
}

impl WebConsoleHandle {
    pub async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        for t in self.tasks {
            let _ = t.await;
        }
    }
}

/// Start the embedded Web Management Console attached to an existing [`ServerState`].
pub async fn start_web_console(
    server_state: Arc<ServerState>,
    options: WebConsoleOptions,
) -> Result<WebConsoleHandle, String> {
    let cfg = &server_state.config.web_console;
    let allowlist = CidrAllowlist::from_strings(&cfg.allowed_cidrs)?;

    let listener = TcpListener::bind(SocketAddr::new(cfg.bind_addr, cfg.port))
        .await
        .map_err(|e| format!("bind web console {}:{}: {e}", cfg.bind_addr, cfg.port))?;
    let local_addr = listener
        .local_addr()
        .map_err(|e| format!("web console local_addr: {e}"))?;

    let tls_acceptor = if cfg.tls_enabled {
        let tls_cfg = build_web_tls_config(&server_state)?;
        Some(TlsAcceptor::from(tls_cfg))
    } else {
        None
    };

    let auth = Arc::new(AuthManager::load_or_create(
        &server_state.config.data_dir,
        Duration::from_secs(cfg.session_ttl_secs),
    )?);
    let logs = options
        .log_buffer
        .unwrap_or_else(|| LogBuffer::new(cfg.log_buffer_capacity));
    let metrics = MetricsCollector::new(
        server_state.clone(),
        cfg.metrics_history_capacity,
        options.hardware_sensors,
    );
    let esp32 = Esp32Manager::with_options(
        cfg.waker_conf_path.clone(),
        cfg.scripts_dir.clone(),
        crate::esp32::ESP32_DISCOVERY_UDP_PORT,
        &cfg.wake_post_tap,
        cfg.wake_claim_extra_tap,
    );
    let preview = PreviewHub::new(
        server_state.clone(),
        cfg.preview_max_clients,
        cfg.preview_max_queue_frames,
    );
    let input = WebInputController::new(server_state.clone());
    let system = SystemManager::new(
        server_state.clone(),
        options.config_path,
        cfg.scripts_dir.clone(),
    );
    let network_provider: Arc<dyn NetworkProvider> =
        options.network_provider.unwrap_or_else(|| {
            Arc::new(TailscaleProvider::new(
                cfg.tailscale_socket.clone(),
                cfg.tailscale_state.clone(),
            ))
        });
    let webrtc = WebRtcPreviewManager::new(
        server_state.clone(),
        preview.clone(),
        input.clone(),
        network_provider.clone(),
    );

    let started_at_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let context = Arc::new(ConsoleContext {
        server_state: server_state.clone(),
        auth,
        logs,
        metrics: metrics.clone(),
        esp32,
        preview: preview.clone(),
        webrtc,
        input,
        system,
        network_provider,
        started_at_unix,
        tls_enabled: cfg.tls_enabled,
    });

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut tasks = Vec::new();

    // Lazy 1 Hz metrics background task (idle when zero SSE/dashboard watchers)
    let metrics_interval = Duration::from_millis(cfg.metrics_interval_ms.clamp(500, 5_000));
    tasks.push(tokio::spawn(
        metrics.run_background_loop(metrics_interval, shutdown_rx.clone()),
    ));

    // Shared HDMI preview packet distributor
    tasks.push(tokio::spawn(preview.run_distributor(shutdown_rx.clone())));

    // HTTP/HTTPS listener loop
    let accept_ctx = context.clone();
    let accept_shutdown = shutdown_rx.clone();
    tasks.push(tokio::spawn(run_accept_loop(
        listener,
        tls_acceptor,
        allowlist,
        accept_ctx,
        accept_shutdown,
    )));

    let scheme = if cfg.tls_enabled { "https" } else { "http" };
    info!(
        url = %format!("{scheme}://{local_addr}"),
        tls = cfg.tls_enabled,
        initialized = context.auth.is_initialized(),
        embedded_ui = assets::has_embedded_bundle(),
        "Web Management Console listening (separate from GameStream ports; never UPnP-mapped)"
    );

    Ok(WebConsoleHandle {
        local_addr,
        tls_enabled: cfg.tls_enabled,
        context,
        shutdown_tx,
        tasks,
    })
}

async fn run_accept_loop(
    listener: TcpListener,
    tls_acceptor: Option<TlsAcceptor>,
    allowlist: CidrAllowlist,
    ctx: Arc<ConsoleContext>,
    mut shutdown: watch::Receiver<bool>,
) {
    // Cap concurrent management TCP connections to bound memory on 256MB RAM boards
    let conn_sem = Arc::new(tokio::sync::Semaphore::new(32));

    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            accept_res = listener.accept() => {
                let (mut stream, peer) = match accept_res {
                    Ok(pair) => pair,
                    Err(e) => {
                        warn!(error = %e, "Web Console accept error");
                        continue;
                    }
                };
                if !allowlist.is_allowed(peer.ip()) {
                    warn!(%peer, "Web Console rejected connection outside allowed_cidrs");
                    let resp = HttpResponse::error_json(403, "forbidden_network", "Client IP is not in allowed_cidrs");
                    let _ = stream.write_all(&resp.to_bytes()).await;
                    let _ = stream.shutdown().await;
                    continue;
                }
                let Ok(permit) = conn_sem.clone().try_acquire_owned() else {
                    let resp = HttpResponse::error_json(503, "too_many_connections", "Web Console connection limit reached");
                    let _ = stream.write_all(&resp.to_bytes()).await;
                    let _ = stream.shutdown().await;
                    continue;
                };
                let local_addr = stream.local_addr().unwrap_or(peer);
                let c = ctx.clone();
                let acc = tls_acceptor.clone();
                let sd = shutdown.clone();

                tokio::spawn(async move {
                    let _permit = permit;
                    match acc {
                        Some(tls) => match tls.accept(stream).await {
                            Ok(mut tls_stream) => {
                                match read_http_request(&mut tls_stream, peer, local_addr, true).await {
                                    Ok(req) => {
                                        if let Err(e) = api::handle_http_request(tls_stream, req, c, sd).await {
                                            debug!(%peer, error = %e, "HTTPS console connection ended");
                                        }
                                    }
                                    Err(e) => debug!(%peer, error = %e, "HTTPS request read error"),
                                }
                            }
                            Err(e) => debug!(%peer, error = %e, "Web Console TLS handshake failed"),
                        },
                        None => match read_http_request(&mut stream, peer, local_addr, false).await {
                            Ok(req) => {
                                if let Err(e) = api::handle_http_request(stream, req, c, sd).await {
                                    debug!(%peer, error = %e, "HTTP console connection ended");
                                }
                            }
                            Err(e) => debug!(%peer, error = %e, "HTTP request read error"),
                        },
                    }
                });
            }
        }
    }
}

fn build_web_tls_config(server_state: &ServerState) -> Result<Arc<rustls::ServerConfig>, String> {
    let cert = rustls::pki_types::CertificateDer::from(server_state.identity.cert_der.clone());
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(rustls::pki_types::PrivatePkcs8KeyDer::from(
        server_state.identity.key_pkcs8_der.clone(),
    ));
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS versions: {e}"))?
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .map_err(|e| format!("TLS cert config: {e}"))?;
    Ok(Arc::new(cfg))
}
