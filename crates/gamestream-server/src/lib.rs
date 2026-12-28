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
pub mod upnp;

use std::fs;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

#[cfg(feature = "backend-rv1106")]
use backend_rv1106::{Rv1106AudioSource, Rv1106VideoSource};
use backend_test::{
    AudioTestMode, FileVideoSource, LogInputSink, SyntheticAudioSource, SyntheticVideoSource,
};
use gamestream_protocol::crypto::ServerIdentity;
use gamestream_protocol::mdns::MdnsServiceInfo;
use gamestream_protocol::pairing::{PairedClientStore, PairingEngine};
use gamestream_protocol::rtsp::HostRtspCapabilities;
use gamestream_protocol::{DisplayMode, SUPPORTED_DISPLAY_MODES};
use input_core::InputSink;
use media_core::{AudioSource, PassthroughVideoEncoder, VideoConfig, VideoEncoder, VideoSource};
use tokio::net::{TcpListener, UdpSocket};
use tokio::sync::{watch, Mutex};
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;
use tracing::{info, warn};

pub use config::{EffectivePorts, ServerConfig, WebConsoleSettings};
pub use metrics::{MetricsSnapshot, RuntimeMetrics};
pub use nvhttp::{PendingPinRequestInfo, PinBroker};
pub use pipeline::{PreviewMediaPacket, PreviewTap};
pub use session::{
    ActiveSession, ActiveSessionDetails, NegotiatedSessionSummary, SessionManager, SessionPhase,
    SessionStatusSummary,
};
pub use upnp::{UpnpOptions, UpnpStatusHandle, UpnpStatusSnapshot, WanIpKind};

use crate::pipeline::{activate_streaming_pipeline, prepare_video_producer, RunningPipeline};

/// Actual bound ports (supports port `0` ephemeral binding in integration tests).
#[derive(Debug, Clone, Copy)]
pub struct BoundPorts {
    pub http: u16,
    pub https: u16,
    pub rtsp: u16,
    pub rtsp_udp: Option<u16>,
    pub video: u16,
    pub control: u16,
    pub audio: u16,
    pub management: Option<u16>,
}

/// Pluggable factory producing media/input backends when a streaming session starts.
pub trait BackendFactory: Send + Sync {
    fn create_video_source(&self, config: &ServerConfig) -> Result<Box<dyn VideoSource>, String>;
    /// Create a video source wired to a shared cancellation flag (used to abort startup/recovery).
    fn create_video_source_cancellable(
        &self,
        config: &ServerConfig,
        _cancel: Arc<AtomicBool>,
    ) -> Result<Box<dyn VideoSource>, String> {
        self.create_video_source(config)
    }
    fn create_video_encoder(&self, config: &ServerConfig) -> Result<Box<dyn VideoEncoder>, String>;
    fn create_audio_source(
        &self,
        config: &ServerConfig,
    ) -> Result<Option<Box<dyn AudioSource>>, String>;
    fn input_sink(&self) -> Arc<dyn InputSink>;
}

/// Production backend factory supporting `"rv1106"`, `"test-file"`, and `"test-synthetic"`.
///
/// Crucially, when `video.source = "rv1106"`, hardware initialization failures return an explicit
/// error and NEVER silently fall back to synthetic/test video.
pub struct StreamBackendFactory {
    input_sink: Arc<dyn InputSink>,
    paced: bool,
}

impl Default for StreamBackendFactory {
    fn default() -> Self {
        Self::new(Arc::new(LogInputSink::new()))
    }
}

impl StreamBackendFactory {
    pub fn new(input_sink: Arc<dyn InputSink>) -> Self {
        Self {
            input_sink,
            paced: true,
        }
    }

    pub fn with_pacing(mut self, paced: bool) -> Self {
        self.paced = paced;
        self
    }
}

impl BackendFactory for StreamBackendFactory {
    fn create_video_source(&self, config: &ServerConfig) -> Result<Box<dyn VideoSource>, String> {
        self.create_video_source_cancellable(config, Arc::new(AtomicBool::new(false)))
    }

    fn create_video_source_cancellable(
        &self,
        config: &ServerConfig,
        cancel: Arc<AtomicBool>,
    ) -> Result<Box<dyn VideoSource>, String> {
        let vcfg = VideoConfig {
            width: config.video.width,
            height: config.video.height,
            fps: config.video.fps,
            bitrate_kbps: config.video.bitrate_kbps,
            codec: config.video.codec,
            intra_refresh: false,
        };
        match config.video.source.as_str() {
            "rv1106" => {
                #[cfg(feature = "backend-rv1106")]
                {
                    #[cfg(unix)]
                    let src = Rv1106VideoSource::new(config.rv1106.clone())
                        .map_err(|e| format!("RV1106 video source unavailable: {e}"))?
                        .with_cancel_flag(cancel);
                    #[cfg(not(unix))]
                    let src = {
                        let _ = cancel;
                        Rv1106VideoSource::new(config.rv1106.clone())
                            .map_err(|e| format!("RV1106 video source unavailable: {e}"))?
                    };
                    Ok(Box::new(src))
                }
                #[cfg(not(feature = "backend-rv1106"))]
                {
                    let _ = cancel;
                    Err("video.source = \"rv1106\" requested, but server was built without the `backend-rv1106` feature".into())
                }
            }
            "test-file" => {
                let path = config.video.file_path.as_ref().ok_or_else(|| {
                    "video.source = \"test-file\" requires video.file_path".to_string()
                })?;
                let src = FileVideoSource::from_file(path, vcfg)
                    .map_err(|e| e.to_string())?
                    .with_pacing(self.paced);
                Ok(Box::new(src))
            }
            "test-synthetic" => {
                let src = SyntheticVideoSource::new(vcfg).with_pacing(self.paced);
                Ok(Box::new(src))
            }
            other => Err(format!(
                "unsupported video.source `{other}` (expected \"rv1106\", \"test-file\", or \"test-synthetic\")"
            )),
        }
    }

    fn create_video_encoder(&self, config: &ServerConfig) -> Result<Box<dyn VideoEncoder>, String> {
        match config.video.encoder.as_str() {
            "passthrough" | "rv1106" => Ok(Box::new(PassthroughVideoEncoder::new())),
            other => Err(format!(
                "unsupported video.encoder `{other}` (expected \"passthrough\" or \"rv1106\")"
            )),
        }
    }

    fn create_audio_source(
        &self,
        config: &ServerConfig,
    ) -> Result<Option<Box<dyn AudioSource>>, String> {
        if !config.audio.enabled {
            return Ok(None);
        }
        if config.audio.source == "rv1106" {
            #[cfg(feature = "backend-rv1106")]
            {
                match Rv1106AudioSource::new(config.rv1106.clone()) {
                    Ok(src) => return Ok(Some(Box::new(src))),
                    Err(e) => {
                        warn!(error = %e, "RV1106 HDMI audio source unavailable; falling back to silence");
                        return Ok(Some(Box::new(
                            SyntheticAudioSource::new(AudioTestMode::OpusPassthroughSilence)
                                .with_pacing(false),
                        )));
                    }
                }
            }
            #[cfg(not(feature = "backend-rv1106"))]
            {
                return Ok(Some(Box::new(
                    SyntheticAudioSource::new(AudioTestMode::OpusPassthroughSilence)
                        .with_pacing(false),
                )));
            }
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
    pub upnp_status: UpnpStatusHandle,
    pub backend_factory: Arc<dyn BackendFactory>,
    pub preview_tap: Arc<PreviewTap>,
    video_sock: Arc<UdpSocket>,
    audio_sock: Arc<UdpSocket>,
    control_sock: Arc<UdpSocket>,
    running_pipeline: Arc<Mutex<Option<RunningPipeline>>>,
    pipeline_op_lock: Mutex<()>,
    next_pipeline_gen: AtomicU64,
    active_cancel: StdMutex<Option<Arc<AtomicBool>>>,
    encrypt_video: AtomicBool,
    shutting_down: AtomicBool,
}

impl ServerState {
    pub fn encrypt_video(&self) -> bool {
        self.encrypt_video.load(Ordering::Acquire)
    }

    pub fn set_encrypt_video(&self, enabled: bool) {
        self.encrypt_video.store(enabled, Ordering::Release);
        info!(
            encrypt_video = enabled,
            "updated runtime video encryption policy (takes effect on next session)"
        );
    }

    /// Single source of truth for advertised H.265 and resolution/FPS capabilities across
    /// `/serverinfo` XML and RTSP `DESCRIBE`/`ANNOUNCE`.
    pub fn effective_rtsp_capabilities(&self) -> HostRtspCapabilities {
        #[cfg(feature = "backend-rv1106")]
        let hevc_ok = if self.config.video.source == "rv1106" {
            self.config.video.enable_h265 || self.config.rv1106.enable_h265
        } else {
            self.config.video.enable_h265
        };
        #[cfg(not(feature = "backend-rv1106"))]
        let hevc_ok = self.config.video.enable_h265;

        let max_width = self.config.video.width.clamp(1280, 1920);
        let max_height = self.config.video.height.clamp(720, 1080);
        let max_fps = self.config.video.fps.clamp(30, 60);

        let encryption_supported = if self.encrypt_video() {
            gamestream_protocol::encryption_flags::ALL_SUPPORTED
        } else {
            gamestream_protocol::encryption_flags::CONTROL_V2
                | gamestream_protocol::encryption_flags::AUDIO
        };

        HostRtspCapabilities {
            max_width,
            max_height,
            max_fps,
            max_bitrate_kbps: self
                .config
                .video
                .bitrate_kbps
                .clamp(100, 200_000)
                .max(20_000),
            hevc_supported: hevc_ok,
            audio_enabled: self.config.audio.enabled,
            fec_percentage: self.config.video.fec_percentage,
            encryption_supported,
            ..Default::default()
        }
    }

    /// Supported display modes filtered to the host's configured maximum resolution and FPS.
    pub fn effective_display_modes(&self) -> Vec<DisplayMode> {
        let caps = self.effective_rtsp_capabilities();
        let filtered: Vec<DisplayMode> = SUPPORTED_DISPLAY_MODES
            .iter()
            .copied()
            .filter(|m| {
                m.width <= caps.max_width
                    && m.height <= caps.max_height
                    && m.refresh_rate <= caps.max_fps
            })
            .collect();
        if filtered.is_empty() {
            vec![DisplayMode {
                width: caps.max_width,
                height: caps.max_height,
                refresh_rate: caps.max_fps,
            }]
        } else {
            filtered
        }
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutting_down.load(Ordering::Acquire)
    }

    /// Signal any in-progress startup, capture, or recovery immediately (without awaiting locks).
    fn signal_active_cancel(&self) {
        if let Ok(guard) = self.active_cancel.lock() {
            if let Some(flag) = guard.as_ref() {
                flag.store(true, Ordering::Release);
            }
        }
    }

    async fn is_session_current(&self, session_id: &str) -> bool {
        self.sessions
            .lock()
            .await
            .active()
            .is_some_and(|s| s.session_id == session_id)
    }

    pub async fn start_pipeline(&self, session: ActiveSession) -> Result<(), String> {
        // H4: Check shutdown and session currency BEFORE cancelling or stopping any active pipeline
        // so a stale PLAY request can never disturb a replacement session.
        if self.is_shutting_down() {
            return Err("server is shutting down".into());
        }
        if !self.is_session_current(&session.session_id).await {
            return Err("session was cancelled or superseded before pipeline startup".into());
        }

        // Cancel any prior active/configuring pipeline if this session is legitimately taking over
        let _op_guard = self.pipeline_op_lock.lock().await;
        if self.is_shutting_down() {
            return Err("server is shutting down".into());
        }
        if !self.is_session_current(&session.session_id).await {
            return Err("session was cancelled or superseded before pipeline startup".into());
        }

        self.signal_active_cancel();
        self.stop_active_pipeline_unlocked().await;
        // Preempt any standalone Web HDMI preview so GameStream ALWAYS wins hardware ownership.
        self.preview_tap.notify_gamestream_starting();

        let cancel_flag = Arc::new(AtomicBool::new(false));
        if let Ok(mut guard) = self.active_cancel.lock() {
            *guard = Some(cancel_flag.clone());
        }

        let video_src = self
            .backend_factory
            .create_video_source_cancellable(&self.config, cancel_flag.clone())?;
        let video_enc = self.backend_factory.create_video_encoder(&self.config)?;
        let mut audio_src = self.backend_factory.create_audio_source(&self.config)?;
        let sink = self.backend_factory.input_sink();

        let negotiated = session.negotiated.clone().unwrap_or_default();
        let vcfg = VideoConfig {
            width: negotiated.width,
            height: negotiated.height,
            fps: negotiated.fps,
            bitrate_kbps: negotiated.bitrate_kbps,
            codec: negotiated.codec,
            intra_refresh: false,
        };
        let acfg = media_core::AudioConfig {
            frame_duration_ms: negotiated.audio_packet_duration_ms,
            ..Default::default()
        };

        if let Some(asrc) = audio_src.as_mut() {
            if let Err(e) = asrc.configure(&acfg) {
                warn!(error = %e, "audio source configure failed; falling back to silence");
                audio_src = None;
            }
        }

        let generation = self.next_pipeline_gen.fetch_add(1, Ordering::Relaxed) + 1;

        // M7 & H5: Configure AND run capture on ONE dedicated long-lived OS thread wired to `cancel_flag`.
        let prepared = prepare_video_producer(
            generation,
            session.session_id.clone(),
            vcfg,
            video_src,
            video_enc,
            cancel_flag,
            self.metrics.clone(),
            self.sessions.clone(),
            self.running_pipeline.clone(),
            self.config.video.max_queue_frames,
        )
        .await?;

        // Re-verify server liveness and session currency AFTER configure completes
        if self.is_shutting_down() || !self.is_session_current(&session.session_id).await {
            prepared.abort().await;
            return Err("session was cancelled or superseded during pipeline startup".into());
        }

        let running = activate_streaming_pipeline(
            session,
            prepared,
            self.video_sock.clone(),
            self.audio_sock.clone(),
            self.control_sock.clone(),
            audio_src,
            sink,
            self.metrics.clone(),
            self.sessions.clone(),
            self.running_pipeline.clone(),
            Duration::from_secs(self.config.session_timeout_secs),
            self.config.audio.fec_enabled,
            self.config.test_faults,
            self.preview_tap.clone(),
        )?;
        *self.running_pipeline.lock().await = Some(running);
        Ok(())
    }

    pub async fn stop_active_pipeline(&self) {
        // H5: Signal cancellation BEFORE waiting for `pipeline_op_lock` so an in-progress
        // configure/backoff unblocks immediately instead of stalling shutdown.
        self.signal_active_cancel();
        let _op_guard = self.pipeline_op_lock.lock().await;
        self.stop_active_pipeline_unlocked().await;
    }

    async fn stop_active_pipeline_unlocked(&self) {
        // H3: Take the pipeline and DROP the MutexGuard BEFORE awaiting `p.stop()` so tasks
        // exiting concurrently can never deadlock against `self.running_pipeline`.
        let pipeline = {
            let mut guard = self.running_pipeline.lock().await;
            guard.take()
        };
        if let Some(p) = pipeline {
            p.stop().await;
        } else {
            let _ = self.backend_factory.input_sink().reset_all();
        }
    }

    /// Returns true if a GameStream streaming pipeline is currently active.
    pub async fn has_active_pipeline(&self) -> bool {
        self.running_pipeline.lock().await.is_some()
    }

    /// Forward an IDR request to the active streaming pipeline, if any.
    pub async fn request_video_idr(&self) -> bool {
        let guard = self.running_pipeline.lock().await;
        if let Some(p) = guard.as_ref() {
            p.request_idr();
            true
        } else {
            false
        }
    }

    /// Dynamically adjust target video bitrate (kbps) on the active streaming pipeline, if any.
    pub async fn set_video_bitrate_kbps(&self, bitrate_kbps: u32) -> bool {
        let guard = self.running_pipeline.lock().await;
        if let Some(p) = guard.as_ref() {
            p.set_bitrate_kbps(bitrate_kbps)
        } else {
            false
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
        self.state.shutting_down.store(true, Ordering::Release);
        self.state.signal_active_cancel();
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
    start_server_with_upnp_options(config, backend_factory, UpnpOptions::default()).await
}

/// Start a complete GameStream server with custom UPnP runtime options (used by Mock IGD tests).
pub async fn start_server_with_upnp_options(
    config: ServerConfig,
    backend_factory: Arc<dyn BackendFactory>,
    upnp_options: UpnpOptions,
) -> Result<ServerHandle, String> {
    // Resolve and validate port_offset exactly ONCE here (never mutates raw config ports).
    let effective_ports = config.resolve_effective_ports()?;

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
    let http_listener = TcpListener::bind(SocketAddr::new(bind_ip, effective_ports.http))
        .await
        .map_err(|e| format!("bind HTTP port {}: {e}", effective_ports.http))?;
    let https_listener = TcpListener::bind(SocketAddr::new(bind_ip, effective_ports.https))
        .await
        .map_err(|e| format!("bind HTTPS port {}: {e}", effective_ports.https))?;
    let rtsp_listener = TcpListener::bind(SocketAddr::new(bind_ip, effective_ports.rtsp))
        .await
        .map_err(|e| format!("bind RTSP TCP port {}: {e}", effective_ports.rtsp))?;
    let rtsp_bound_port = rtsp_listener.local_addr().unwrap().port();
    let rtsp_udp_sock = match UdpSocket::bind(SocketAddr::new(bind_ip, rtsp_bound_port)).await {
        Ok(sock) => Some(Arc::new(sock)),
        Err(e) if effective_ports.rtsp == 0 => {
            warn!(
                port = rtsp_bound_port,
                error = %e,
                "ephemeral RTSP UDP port unavailable; continuing with TCP RTSP only"
            );
            None
        }
        Err(e) => {
            return Err(format!("bind RTSP UDP port {}: {e}", rtsp_bound_port));
        }
    };

    let video_sock = Arc::new(
        UdpSocket::bind(SocketAddr::new(bind_ip, effective_ports.video))
            .await
            .map_err(|e| format!("bind video UDP port {}: {e}", effective_ports.video))?,
    );
    let control_sock = Arc::new(
        UdpSocket::bind(SocketAddr::new(bind_ip, effective_ports.control))
            .await
            .map_err(|e| format!("bind control UDP port {}: {e}", effective_ports.control))?,
    );
    let audio_sock = Arc::new(
        UdpSocket::bind(SocketAddr::new(bind_ip, effective_ports.audio))
            .await
            .map_err(|e| format!("bind audio UDP port {}: {e}", effective_ports.audio))?,
    );

    let mgmt_listener = match config.management_port {
        Some(port) => Some(
            TcpListener::bind(SocketAddr::new(config.management_bind_addr, port))
                .await
                .map_err(|e| {
                    format!(
                        "bind management HTTP API {}:{port}: {e}",
                        config.management_bind_addr
                    )
                })?,
        ),
        None => None,
    };

    let actual_ports = BoundPorts {
        http: http_listener.local_addr().unwrap().port(),
        https: https_listener.local_addr().unwrap().port(),
        rtsp: rtsp_listener.local_addr().unwrap().port(),
        rtsp_udp: rtsp_udp_sock
            .as_ref()
            .and_then(|s| s.local_addr().ok())
            .map(|a| a.port()),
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
    let upnp_status = UpnpStatusHandle::new(config.upnp);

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
        upnp_status: upnp_status.clone(),
        backend_factory,
        preview_tap: Arc::new(PreviewTap::new()),
        video_sock,
        audio_sock,
        control_sock,
        running_pipeline: Arc::new(Mutex::new(None)),
        pipeline_op_lock: Mutex::new(()),
        next_pipeline_gen: AtomicU64::new(0),
        active_cancel: StdMutex::new(None),
        encrypt_video: AtomicBool::new(config.video.encrypt_video),
        shutting_down: AtomicBool::new(false),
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
    if let Some(rtsp_udp_sock) = rtsp_udp_sock {
        tasks.push(tokio::spawn(rtsp_server::run_rtsp_enet_server(
            rtsp_udp_sock,
            state.clone(),
            shutdown_rx.clone(),
        )));
    }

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

    if config.upnp {
        if !config.video.encrypt_video {
            warn!(
                "UPnP WAN mapping is enabled while `video.encrypt_video = false`: \
                 pairing/HTTPS (mTLS), Control V2, and Audio remain encrypted, \
                 but video RTP payloads are transmitted in plaintext. \
                 For public internet streaming, consider setting `video.encrypt_video = true` \
                 (note: AES-GCM video encryption adds CPU load on single-core Cortex-A7)."
            );
        }
        tasks.push(tokio::spawn(upnp::run_upnp_service(
            actual_ports,
            config.hostname.clone(),
            upnp_options,
            upnp_status,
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
        port_offset = state.config.port_offset,
        upnp = state.config.upnp,
        https_tcp = actual_ports.https,
        http_tcp = actual_ports.http,
        rtsp_tcp = actual_ports.rtsp,
        rtsp_udp = ?actual_ports.rtsp_udp,
        video_udp = actual_ports.video,
        control_udp = actual_ports.control,
        audio_udp = actual_ports.audio,
        management_tcp = ?actual_ports.management,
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
