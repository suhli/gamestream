//! Top-level `GameStreamServer` orchestrator combining HTTP/mTLS, mDNS, RTSP,
//! session management, and modular video/audio/input backends.

pub mod config;
pub mod mdns_task;
pub mod metrics;
pub mod nvhttp;
pub mod pipeline;
pub mod rtsp_server;
pub mod session;
pub mod tls;

use std::fs;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use backend_test::{
    AudioTestMode, FileVideoSource, LogInputSink, SyntheticAudioSource, SyntheticVideoSource,
};
use gamestream_protocol::crypto::ServerIdentity;
use gamestream_protocol::mdns::MdnsServiceInfo;
use gamestream_protocol::pairing::{PairedClientStore, PairingEngine};
use input_core::InputSink;
use media_core::{AudioSource, PassthroughVideoEncoder, VideoConfig, VideoEncoder, VideoSource};
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::{watch, Mutex};
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;
use tracing::{info, warn};

pub use config::ServerConfig;
pub use metrics::{MetricsSnapshot, RuntimeMetrics};
pub use nvhttp::PinBroker;
pub use session::{ActiveSession, SessionManager, SessionPhase, SessionStatusSummary};

use crate::pipeline::{spawn_streaming_pipeline, RunningPipeline};

/// Actual bound ports (supports port `0` ephemeral binding in integration tests).
#[derive(Debug, Clone, Copy)]
pub struct BoundPorts {
    pub http: u16,
    pub https: u16,
    pub rtsp: u16,
    pub video: u16,
    pub control: u16,
    pub audio: u16,
    pub management: Option<u16>,
}

/// Pluggable factory producing media/input backends when a streaming session starts.
pub trait BackendFactory: Send + Sync {
    fn create_video_source(&self, config: &ServerConfig) -> Result<Box<dyn VideoSource>, String>;
    fn create_video_encoder(&self, config: &ServerConfig) -> Result<Box<dyn VideoEncoder>, String>;
    fn create_audio_source(
        &self,
        config: &ServerConfig,
    ) -> Result<Option<Box<dyn AudioSource>>, String>;
    fn input_sink(&self) -> Arc<dyn InputSink>;
}

/// Default test/development backend factory using `backend-test` (no hardware required).
pub struct TestBackendFactory {
    input_sink: Arc<dyn InputSink>,
    paced: bool,
    disconnect_every_n_frames: Option<u32>,
}

impl Default for TestBackendFactory {
    fn default() -> Self {
        Self::new(Arc::new(LogInputSink::new()))
    }
}

impl TestBackendFactory {
    pub fn new(input_sink: Arc<dyn InputSink>) -> Self {
        Self {
            input_sink,
            paced: true,
            disconnect_every_n_frames: None,
        }
    }

    pub fn with_pacing(mut self, paced: bool) -> Self {
        self.paced = paced;
        self
    }

    pub fn with_video_disconnect_fault(mut self, every_n_frames: u32) -> Self {
        self.disconnect_every_n_frames = Some(every_n_frames);
        self
    }
}

impl BackendFactory for TestBackendFactory {
    fn create_video_source(&self, config: &ServerConfig) -> Result<Box<dyn VideoSource>, String> {
        let vcfg = VideoConfig {
            width: config.video.width,
            height: config.video.height,
            fps: config.video.fps,
            bitrate_kbps: config.video.bitrate_kbps,
            codec: config.video.codec,
            intra_refresh: false,
        };
        match config.video.source.as_str() {
            "test-file" => {
                let path = config.video.file_path.as_ref().ok_or_else(|| {
                    "video.source = \"test-file\" requires video.file_path".to_string()
                })?;
                let src = FileVideoSource::from_file(path, vcfg)
                    .map_err(|e| e.to_string())?
                    .with_pacing(self.paced);
                Ok(Box::new(src))
            }
            _ => {
                let mut src = SyntheticVideoSource::new(vcfg).with_pacing(self.paced);
                if let Some(n) = self.disconnect_every_n_frames {
                    src = src.with_disconnect_fault(n);
                }
                Ok(Box::new(src))
            }
        }
    }

    fn create_video_encoder(
        &self,
        _config: &ServerConfig,
    ) -> Result<Box<dyn VideoEncoder>, String> {
        Ok(Box::new(PassthroughVideoEncoder::new()))
    }

    fn create_audio_source(
        &self,
        config: &ServerConfig,
    ) -> Result<Option<Box<dyn AudioSource>>, String> {
        if !config.audio.enabled {
            return Ok(None);
        }
        let mode = match config.audio.source.as_str() {
            "test-sine" => AudioTestMode::PcmSine { freq_hz: 440 },
            "unavailable" => AudioTestMode::Unavailable,
            _ => AudioTestMode::OpusPassthroughSilence,
        };
        Ok(Some(Box::new(
            SyntheticAudioSource::new(mode).with_pacing(false),
        )))
    }

    fn input_sink(&self) -> Arc<dyn InputSink> {
        self.input_sink.clone()
    }
}

/// Shared state accessed by HTTP/HTTPS, RTSP, Management, and Pipeline tasks.
pub struct ServerState {
    pub config: ServerConfig,
    pub server_uuid: String,
    pub advertise_ip: Ipv4Addr,
    pub identity: ServerIdentity,
    pub actual_ports: BoundPorts,
    pub paired_clients: Mutex<PairedClientStore>,
    pub pairing: Mutex<PairingEngine>,
    pub pin_broker: PinBroker,
    pub sessions: Arc<Mutex<SessionManager>>,
    pub metrics: Arc<RuntimeMetrics>,
    pub backend_factory: Arc<dyn BackendFactory>,
    video_sock: Arc<UdpSocket>,
    audio_sock: Arc<UdpSocket>,
    control_sock: Arc<UdpSocket>,
    running_pipeline: Mutex<Option<RunningPipeline>>,
}

impl ServerState {
    pub async fn start_pipeline(&self, session: ActiveSession) -> Result<(), String> {
        self.stop_active_pipeline().await;
        let video_src = self.backend_factory.create_video_source(&self.config)?;
        let video_enc = self.backend_factory.create_video_encoder(&self.config)?;
        let audio_src = self.backend_factory.create_audio_source(&self.config)?;
        let sink = self.backend_factory.input_sink();

        let running = spawn_streaming_pipeline(
            session,
            self.video_sock.clone(),
            self.audio_sock.clone(),
            self.control_sock.clone(),
            video_src,
            video_enc,
            audio_src,
            sink,
            self.metrics.clone(),
            self.sessions.clone(),
            Duration::from_secs(self.config.session_timeout_secs),
            self.config.video.max_queue_frames,
            self.config.audio.fec_enabled,
            self.config.test_faults,
        )?;
        *self.running_pipeline.lock().await = Some(running);
        Ok(())
    }

    pub async fn stop_active_pipeline(&self) {
        if let Some(p) = self.running_pipeline.lock().await.take() {
            p.stop().await;
        } else {
            // Even if pipeline wasn't running, enforce neutral input safety reset
            let _ = self.backend_factory.input_sink().reset_all();
        }
    }
}

/// Running GameStream server handle supporting PIN submission, inspection, and graceful shutdown.
pub struct ServerHandle {
    pub state: Arc<ServerState>,
    shutdown_tx: watch::Sender<bool>,
    tasks: Vec<JoinHandle<()>>,
}

impl ServerHandle {
    pub fn ports(&self) -> BoundPorts {
        self.state.actual_ports
    }

    pub async fn submit_pin(&self, pin: impl Into<String>) {
        self.state.pin_broker.submit_pin(pin.into()).await;
    }

    pub async fn terminate_session(&self) -> bool {
        let existed = self.state.sessions.lock().await.terminate().is_some();
        self.state.stop_active_pipeline().await;
        existed
    }

    pub async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        self.state.stop_active_pipeline().await;
        for t in self.tasks {
            let _ = t.await;
        }
    }
}

/// Start a complete GameStream server with the provided config and backend factory.
pub async fn start_server(
    config: ServerConfig,
    backend_factory: Arc<dyn BackendFactory>,
) -> Result<ServerHandle, String> {
    fs::create_dir_all(&config.data_dir).map_err(|e| {
        format!(
            "failed to create data_dir {}: {e}",
            config.data_dir.display()
        )
    })?;

    let server_uuid = load_or_create_uuid(&config.data_dir)?;
    let identity = ServerIdentity::load_or_generate(&config.data_dir, &config.hostname)
        .map_err(|e| format!("server identity init failed: {e}"))?;
    let paired_store =
        PairedClientStore::load_or_create(config.data_dir.join("paired_clients.json"))
            .map_err(|e| format!("paired client store init failed: {e}"))?;
    let tls_cfg = tls::build_server_tls_config(&identity)?;
    let tls_acceptor = TlsAcceptor::from(tls_cfg);

    let bind_ip = config.bind_addr;
    let http_listener = TcpListener::bind(SocketAddr::new(bind_ip, config.http_port))
        .await
        .map_err(|e| format!("bind HTTP port {}: {e}", config.http_port))?;
    let https_listener = TcpListener::bind(SocketAddr::new(bind_ip, config.https_port))
        .await
        .map_err(|e| format!("bind HTTPS port {}: {e}", config.https_port))?;
    let rtsp_listener = TcpListener::bind(SocketAddr::new(bind_ip, config.rtsp_port))
        .await
        .map_err(|e| format!("bind RTSP port {}: {e}", config.rtsp_port))?;

    let video_sock = Arc::new(
        UdpSocket::bind(SocketAddr::new(bind_ip, config.video_port))
            .await
            .map_err(|e| format!("bind video UDP port {}: {e}", config.video_port))?,
    );
    let control_sock = Arc::new(
        UdpSocket::bind(SocketAddr::new(bind_ip, config.control_port))
            .await
            .map_err(|e| format!("bind control UDP port {}: {e}", config.control_port))?,
    );
    let audio_sock = Arc::new(
        UdpSocket::bind(SocketAddr::new(bind_ip, config.audio_port))
            .await
            .map_err(|e| format!("bind audio UDP port {}: {e}", config.audio_port))?,
    );

    let mgmt_listener = match config.management_port {
        Some(port) => Some(
            TcpListener::bind(SocketAddr::new(bind_ip, port))
                .await
                .map_err(|e| format!("bind management HTTP port {port}: {e}"))?,
        ),
        None => None,
    };

    let actual_ports = BoundPorts {
        http: http_listener.local_addr().unwrap().port(),
        https: https_listener.local_addr().unwrap().port(),
        rtsp: rtsp_listener.local_addr().unwrap().port(),
        video: video_sock.local_addr().unwrap().port(),
        control: control_sock.local_addr().unwrap().port(),
        audio: audio_sock.local_addr().unwrap().port(),
        management: mgmt_listener
            .as_ref()
            .map(|l| l.local_addr().unwrap().port()),
    };

    let advertise_ip = config.resolved_advertise_ipv4();
    let pairing = PairingEngine::new(
        identity.clone(),
        Duration::from_secs(config.pairing_timeout_secs),
    );
    let sessions = Arc::new(Mutex::new(SessionManager::new(Duration::from_secs(
        config.session_timeout_secs,
    ))));
    let metrics = Arc::new(RuntimeMetrics::new());

    let state = Arc::new(ServerState {
        config: config.clone(),
        server_uuid,
        advertise_ip,
        identity,
        actual_ports,
        paired_clients: Mutex::new(paired_store),
        pairing: Mutex::new(pairing),
        pin_broker: PinBroker::new(),
        sessions,
        metrics,
        backend_factory,
        video_sock,
        audio_sock,
        control_sock,
        running_pipeline: Mutex::new(None),
    });

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut tasks = Vec::new();

    tasks.push(tokio::spawn(nvhttp::run_http_server(
        http_listener,
        state.clone(),
        shutdown_rx.clone(),
    )));
    tasks.push(tokio::spawn(nvhttp::run_https_server(
        https_listener,
        tls_acceptor,
        state.clone(),
        shutdown_rx.clone(),
    )));
    tasks.push(tokio::spawn(rtsp_server::run_rtsp_server(
        rtsp_listener,
        state.clone(),
        shutdown_rx.clone(),
    )));

    if let Some(mgmt) = mgmt_listener {
        tasks.push(tokio::spawn(nvhttp::run_management_server(
            mgmt,
            state.clone(),
            shutdown_rx.clone(),
        )));
    }

    if config.mdns_enabled {
        let mdns_info = MdnsServiceInfo {
            instance_name: config.hostname.clone(),
            host_label: config.hostname.to_ascii_lowercase(),
            ipv4: advertise_ip,
            http_port: actual_ports.http,
            ttl_secs: 120,
        };
        tasks.push(tokio::spawn(mdns_task::run_mdns_service(
            mdns_info,
            shutdown_rx.clone(),
        )));
    }

    // Optional periodic stats logging (OFF by default when stats_log_interval_secs == 0)
    if config.observability.stats_log_interval_secs > 0 {
        let st = state.clone();
        let mut rx = shutdown_rx.clone();
        let secs = config.observability.stats_log_interval_secs;
        tasks.push(tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(secs));
            loop {
                tokio::select! {
                    _ = rx.changed() => break,
                    _ = ticker.tick() => {
                        let snap = st.metrics.snapshot();
                        info!(
                            v_in = snap.video_frames_in,
                            v_out = snap.video_frames_out,
                            v_drop = snap.video_frames_dropped,
                            v_q = snap.video_queue_depth,
                            host_pkt_fec_us = snap.host_packetize_fec_stage_us,
                            host_send_us = snap.host_send_stage_us,
                            a_pkts = snap.audio_packets_sent,
                            pad_ev = snap.gamepad_events_total,
                            rss_kib = ?snap.process_rss_kib,
                            "runtime metrics"
                        );
                    }
                }
            }
        }));
    }

    info!(
        hostname = %state.config.hostname,
        advertise_ip = %state.advertise_ip,
        http = actual_ports.http,
        https = actual_ports.https,
        rtsp = actual_ports.rtsp,
        "GameStream server ready"
    );

    Ok(ServerHandle {
        state,
        shutdown_tx,
        tasks,
    })
}

fn load_or_create_uuid(data_dir: &Path) -> Result<String, String> {
    let path = data_dir.join("server_uuid.txt");
    if path.exists() {
        let s = fs::read_to_string(&path)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return Ok(trimmed.to_string());
        }
    }
    let id = uuid::Uuid::new_v4().to_string().to_uppercase();
    if let Err(e) = fs::write(&path, &id) {
        warn!(error = %e, "failed to persist server_uuid.txt");
    }
    Ok(id)
}
