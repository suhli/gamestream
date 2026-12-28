//! Shared HDMI signal status tracker & bounded multi-viewer Web Preview Hub.
//!
//! Architecture & resource priority guarantees:
//! - When a GameStream (Moonlight/VoidLink) session is active, preview viewers share the exact
//!   already-encoded hardware stream via `ServerState.preview_tap` (zero extra encoder, zero
//!   modification of active GameStream encoder parameters).
//! - When NO GameStream session is active, opening the Preview page starts an on-demand standalone
//!   preview capture (preferring H.264 for universal browser hardware decoding) that IMMEDIATELY
//!   yields hardware ownership if a GameStream client subsequently starts streaming!
//! - When zero browser viewers are connected, standalone preview is stopped and `preview_tap`
//!   subscriber count is 0 (zero idle CPU/memory overhead).
//! - Slow browser clients have independent bounded queues (`preview_max_queue_frames`, default 3)
//!   with drop-to-next-IDR backpressure so they never stall Moonlight/VoidLink or other viewers.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex as StdMutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use gamestream_server::{PreviewMediaPacket, ServerState};
use media_core::{AnnexBParser, FrameType, VideoCodec, VideoConfig, VideoError, VideoPayload};
use serde::Serialize;
use tokio::sync::{mpsc, watch, Mutex};
use tracing::{info, warn};

use crate::preview::fmp4::{
    build_opus_init_segment, build_opus_media_segment, VideoFmp4Muxer, AUDIO_TIMESCALE,
};

/// Binary WebSocket preview packet framing:
/// `[0] = packet_type`:
///   - `0x01`: Video fMP4 init segment (preceded by 2B mime len + UTF-8 mime)
///   - `0x02`: Video fMP4 media segment (preceded by 24B metadata header)
///   - `0x03`: Audio fMP4 init segment (preceded by 2B mime len + UTF-8 mime)
///   - `0x04`: Audio fMP4 media segment
pub const PKT_VIDEO_INIT: u8 = 0x01;
pub const PKT_VIDEO_SEG: u8 = 0x02;
pub const PKT_AUDIO_INIT: u8 = 0x03;
pub const PKT_AUDIO_SEG: u8 = 0x04;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HdmiSignalState {
    Active,
    NoSignal,
    CaptureError,
    Unknown,
}

#[derive(Debug, Clone, Serialize)]
pub struct HdmiStatusSnapshot {
    pub signal_state: HdmiSignalState,
    pub signal_note: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<u32>,
    pub audio_signal: String,
    pub capture_state: String,
    pub active_codec: Option<String>,
    pub source_mode: String, // "idle" | "shared_gamestream" | "standalone_preview"
    pub preview_viewers: usize,
    pub preview_max_viewers: usize,
    pub preview_dropped_frames: u64,
    pub last_change_unix: u64,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone)]
pub enum PreviewStreamFrame {
    VideoInit {
        mime: String,
        data: Vec<u8>,
        codec: VideoCodec,
        width: u32,
        height: u32,
    },
    VideoSeg {
        seq: u64,
        is_keyframe: bool,
        capture_us: u32,
        encode_us: u32,
        server_ts_ms: u64,
        data: Vec<u8>,
    },
    AudioInit {
        mime: String,
        data: Vec<u8>,
    },
    AudioSeg {
        data: Vec<u8>,
    },
    StatusNotice(String),
}

impl PreviewStreamFrame {
    /// Encode into compact binary payload for WebSocket binary frame delivery.
    pub fn encode_ws_binary(&self) -> Option<Vec<u8>> {
        match self {
            Self::VideoInit { mime, data, .. } => {
                let mb = mime.as_bytes();
                let mut out = Vec::with_capacity(3 + mb.len() + data.len());
                out.push(PKT_VIDEO_INIT);
                out.extend_from_slice(&(mb.len() as u16).to_be_bytes());
                out.extend_from_slice(mb);
                out.extend_from_slice(data);
                Some(out)
            }
            Self::VideoSeg {
                seq,
                is_keyframe,
                capture_us,
                encode_us,
                server_ts_ms,
                data,
            } => {
                let mut out = Vec::with_capacity(26 + data.len());
                out.push(PKT_VIDEO_SEG);
                out.push(if *is_keyframe { 1 } else { 0 });
                out.extend_from_slice(&seq.to_be_bytes());
                out.extend_from_slice(&server_ts_ms.to_be_bytes());
                out.extend_from_slice(&capture_us.to_be_bytes());
                out.extend_from_slice(&encode_us.to_be_bytes());
                out.extend_from_slice(data);
                Some(out)
            }
            Self::AudioInit { mime, data } => {
                let mb = mime.as_bytes();
                let mut out = Vec::with_capacity(3 + mb.len() + data.len());
                out.push(PKT_AUDIO_INIT);
                out.extend_from_slice(&(mb.len() as u16).to_be_bytes());
                out.extend_from_slice(mb);
                out.extend_from_slice(data);
                Some(out)
            }
            Self::AudioSeg { data } => {
                let mut out = Vec::with_capacity(1 + data.len());
                out.push(PKT_AUDIO_SEG);
                out.extend_from_slice(data);
                Some(out)
            }
            Self::StatusNotice(_) => None,
        }
    }
}

struct ViewerSlot {
    tx: mpsc::Sender<PreviewStreamFrame>,
    want_audio: bool,
    awaiting_idr: bool,
    sent_video_init: bool,
    sent_audio_init: bool,
    dropped: u64,
}

/// Zero-copy raw encoded media packet delivered to WebRTC preview viewers (bypasses fMP4 muxing).
#[derive(Debug, Clone)]
pub enum RawPreviewPacket {
    Video {
        codec: VideoCodec,
        width: u32,
        height: u32,
        fps: u32,
        is_keyframe: bool,
        capture_pts_us: u64,
        capture_us: u32,
        encode_us: u32,
        annex_b: Bytes,
    },
    Audio {
        opus: Bytes,
        sample_rate: u32,
        channels: u8,
        frame_duration_ms: u32,
    },
    StatusNotice(String),
}

struct WebRtcViewerSlot {
    tx: mpsc::Sender<RawPreviewPacket>,
    want_audio: bool,
    awaiting_idr: bool,
    dropped: u64,
}

struct StandaloneCapture {
    cancel: Arc<AtomicBool>,
    idr_flag: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl StandaloneCapture {
    fn stop_sync(&mut self) {
        self.cancel.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct HubState {
    next_viewer_id: u64,
    viewers: HashMap<u64, ViewerSlot>,
    webrtc_viewers: HashMap<u64, WebRtcViewerSlot>,
    source_mode: String,
    signal_state: HdmiSignalState,
    width: Option<u32>,
    height: Option<u32>,
    fps: Option<u32>,
    active_codec: Option<VideoCodec>,
    audio_signal: String,
    capture_state: String,
    last_change_unix: u64,
    last_error: Option<String>,
    dropped_frames: u64,
    muxer: Option<VideoFmp4Muxer>,
    audio_init: Option<(String, Vec<u8>)>,
    audio_seq: u32,
    audio_ts_48k: u64,
    audio_batch: Vec<Vec<u8>>,
}

/// Manages shared HDMI status reporting and on-demand low-latency Web preview distribution.
pub struct PreviewHub {
    server_state: Arc<ServerState>,
    max_clients: usize,
    max_queue_frames: usize,
    state: StdMutex<HubState>,
    standalone: StdMutex<Option<StandaloneCapture>>,
    capture_exited: Arc<(StdMutex<bool>, Condvar)>,
    pkt_tx: mpsc::Sender<PreviewMediaPacket>,
    pkt_rx: Mutex<Option<mpsc::Receiver<PreviewMediaPacket>>>,
    total_dropped: AtomicU64,
}

impl PreviewHub {
    pub fn new(
        server_state: Arc<ServerState>,
        max_clients: usize,
        max_queue_frames: usize,
    ) -> Arc<Self> {
        let (pkt_tx, pkt_rx) = mpsc::channel(4);
        let now = now_unix_secs();
        let hub = Arc::new(Self {
            server_state: server_state.clone(),
            max_clients: max_clients.clamp(1, 4),
            max_queue_frames: max_queue_frames.clamp(2, 8),
            state: StdMutex::new(HubState {
                next_viewer_id: 1,
                viewers: HashMap::new(),
                webrtc_viewers: HashMap::new(),
                source_mode: "idle".to_string(),
                signal_state: HdmiSignalState::Unknown,
                width: None,
                height: None,
                fps: None,
                active_codec: None,
                audio_signal: "unknown".to_string(),
                capture_state: "idle".to_string(),
                last_change_unix: now,
                last_error: None,
                dropped_frames: 0,
                muxer: None,
                audio_init: None,
                audio_seq: 1,
                audio_ts_48k: 0,
                audio_batch: Vec::with_capacity(4),
            }),
            standalone: StdMutex::new(None),
            capture_exited: Arc::new((StdMutex::new(true), Condvar::new())),
            pkt_tx: pkt_tx.clone(),
            pkt_rx: Mutex::new(Some(pkt_rx)),
            total_dropped: AtomicU64::new(0),
        });

        // Wire tap sender and preemption callback into ServerState
        server_state.preview_tap.set_sender(Some(pkt_tx));
        let hub_weak = Arc::downgrade(&hub);
        server_state
            .preview_tap
            .set_preempt_callback(Some(Arc::new(move || {
                if let Some(h) = hub_weak.upgrade() {
                    h.preempt_standalone_for_gamestream();
                }
            })));

        hub
    }

    /// Run the preview packet muxer/distributor loop until server shutdown.
    pub async fn run_distributor(self: Arc<Self>, mut shutdown: watch::Receiver<bool>) {
        let Some(mut rx) = self.pkt_rx.lock().await.take() else {
            return;
        };
        loop {
            tokio::select! {
                _ = shutdown.changed() => break,
                maybe_pkt = rx.recv() => {
                    let Some(pkt) = maybe_pkt else { break; };
                    self.handle_incoming_packet(pkt);
                }
            }
        }
        self.stop_standalone_capture();
        self.server_state.preview_tap.set_subscriber_count(0);
        self.server_state.preview_tap.set_sender(None);
        self.server_state.preview_tap.set_preempt_callback(None);
    }

    /// Subscribe a browser preview client. Starts standalone capture on demand if GameStream is idle.
    pub async fn subscribe(
        &self,
        want_audio: bool,
    ) -> Result<(u64, mpsc::Receiver<PreviewStreamFrame>), String> {
        let gamestream_active = self.server_state.has_active_pipeline().await;

        let (viewer_id, rx, need_standalone) = {
            let mut st = self.state.lock().unwrap();
            if st.viewers.len() + st.webrtc_viewers.len() >= self.max_clients {
                return Err(format!(
                    "Maximum concurrent HDMI preview viewers ({}) reached",
                    self.max_clients
                ));
            }
            let id = st.next_viewer_id;
            st.next_viewer_id += 1;
            let (tx, rx) = mpsc::channel(self.max_queue_frames);
            st.viewers.insert(
                id,
                ViewerSlot {
                    tx,
                    want_audio,
                    awaiting_idr: true,
                    sent_video_init: false,
                    sent_audio_init: false,
                    dropped: 0,
                },
            );
            let count = st.viewers.len() + st.webrtc_viewers.len();
            self.server_state.preview_tap.set_subscriber_count(count);

            let need_standalone =
                !gamestream_active && self.standalone.lock().map(|g| g.is_none()).unwrap_or(false);
            if gamestream_active {
                st.source_mode = "shared_gamestream".to_string();
                st.capture_state = "sharing_gamestream".to_string();
            }
            (id, rx, need_standalone)
        };

        if gamestream_active {
            // Request an IDR on the existing stream so the new viewer starts displaying immediately
            // WITHOUT altering any codec, resolution, or bitrate configuration!
            let _ = self.server_state.request_video_idr().await;
        } else if need_standalone {
            if let Err(e) = self.start_standalone_capture() {
                self.unsubscribe(viewer_id);
                return Err(e);
            }
        }

        Ok((viewer_id, rx))
    }

    /// Subscribe a low-latency WebRTC preview viewer receiving raw Annex-B video & Opus audio.
    pub async fn subscribe_webrtc(
        &self,
        want_audio: bool,
    ) -> Result<(u64, mpsc::Receiver<RawPreviewPacket>), String> {
        let gamestream_active = self.server_state.has_active_pipeline().await;

        let (viewer_id, rx, need_standalone) = {
            let mut st = self.state.lock().unwrap();
            if st.viewers.len() + st.webrtc_viewers.len() >= self.max_clients {
                return Err(format!(
                    "Maximum concurrent HDMI preview viewers ({}) reached",
                    self.max_clients
                ));
            }
            let id = st.next_viewer_id;
            st.next_viewer_id += 1;
            let (tx, rx) = mpsc::channel(3);
            st.webrtc_viewers.insert(
                id,
                WebRtcViewerSlot {
                    tx,
                    want_audio,
                    awaiting_idr: true,
                    dropped: 0,
                },
            );
            let count = st.viewers.len() + st.webrtc_viewers.len();
            self.server_state.preview_tap.set_subscriber_count(count);

            let need_standalone =
                !gamestream_active && self.standalone.lock().map(|g| g.is_none()).unwrap_or(false);
            if gamestream_active {
                st.source_mode = "shared_gamestream".to_string();
                st.capture_state = "sharing_gamestream".to_string();
            }
            (id, rx, need_standalone)
        };

        if gamestream_active {
            let _ = self.server_state.request_video_idr().await;
        } else if need_standalone {
            if let Err(e) = self.start_standalone_capture() {
                self.unsubscribe(viewer_id);
                return Err(e);
            }
        }

        Ok((viewer_id, rx))
    }

    /// Update a viewer's audio subscription preference dynamically (mute/unmute).
    pub fn set_viewer_audio(&self, viewer_id: u64, want_audio: bool) {
        if let Ok(mut st) = self.state.lock() {
            if let Some(slot) = st.viewers.get_mut(&viewer_id) {
                slot.want_audio = want_audio;
                if !want_audio {
                    slot.sent_audio_init = false;
                }
            }
            if let Some(slot) = st.webrtc_viewers.get_mut(&viewer_id) {
                slot.want_audio = want_audio;
            }
        }
    }

    /// Request an immediate hardware IDR keyframe (used by WebRTC RTCP PLI / initial ICE connect).
    pub async fn request_idr(&self) {
        if self.server_state.has_active_pipeline().await {
            let _ = self.server_state.request_video_idr().await;
            return;
        }
        if let Ok(guard) = self.standalone.lock() {
            if let Some(cap) = guard.as_ref() {
                cap.idr_flag.store(true, Ordering::Release);
            }
        }
    }

    /// Remove a browser viewer and release standalone capture when the last viewer leaves.
    pub fn unsubscribe(&self, viewer_id: u64) {
        let empty = self.remove_viewer_slot(viewer_id);
        if empty {
            if let Some(cap) = self.take_standalone_for_stop() {
                // Signal cancel immediately; join off the async executor thread so single-core
                // Tokio never stalls if called from a Drop guard.
                cap.cancel.store(true, Ordering::Release);
                if let Some(t) = cap.thread {
                    let _ = std::thread::Builder::new()
                        .name("web-preview-reap".into())
                        .spawn(move || {
                            let _ = t.join();
                        });
                }
                info!("scheduled standalone HDMI preview stop (drop fallback)");
            }
        }
    }

    /// Async version of `unsubscribe` that joins the standalone capture thread on `spawn_blocking`
    /// without stalling the single-core Tokio executor.
    pub async fn unsubscribe_async(&self, viewer_id: u64) {
        let empty = self.remove_viewer_slot(viewer_id);
        if empty {
            if let Some(mut cap) = self.take_standalone_for_stop() {
                cap.cancel.store(true, Ordering::Release);
                if let Some(t) = cap.thread.take() {
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = t.join();
                    })
                    .await;
                }
                info!("stopped standalone HDMI preview producer (no remaining viewers)");
            }
        }
    }

    fn remove_viewer_slot(&self, viewer_id: u64) -> bool {
        let mut st = self.state.lock().unwrap();
        st.viewers.remove(&viewer_id);
        st.webrtc_viewers.remove(&viewer_id);
        let remaining = st.viewers.len() + st.webrtc_viewers.len();
        self.server_state
            .preview_tap
            .set_subscriber_count(remaining);
        if remaining == 0 {
            st.source_mode = "idle".to_string();
            st.capture_state = "idle".to_string();
            st.muxer = None;
            st.audio_batch.clear();
        }
        remaining == 0
    }

    fn take_standalone_for_stop(&self) -> Option<StandaloneCapture> {
        self.standalone.lock().ok().and_then(|mut g| g.take())
    }

    /// Reinitialize standalone preview capture or request IDR on active GameStream session.
    pub async fn reinit_capture(&self) -> Result<String, String> {
        if self.server_state.has_active_pipeline().await {
            let _ = self.server_state.request_video_idr().await;
            return Ok(
                "Active GameStream session detected; requested IDR keyframe without interrupting stream"
                    .into(),
            );
        }
        let has_viewers = self
            .state
            .lock()
            .map(|s| !s.viewers.is_empty() || !s.webrtc_viewers.is_empty())
            .unwrap_or(false);
        self.stop_standalone_capture();
        if has_viewers {
            self.start_standalone_capture()?;
            Ok("Standalone HDMI preview capture reinitialized".into())
        } else {
            Ok("HDMI capture state reset (no active preview or GameStream session)".into())
        }
    }

    /// Return current HDMI signal & capture status (probes Linux debugfs passively when idle).
    pub async fn status(&self) -> HdmiStatusSnapshot {
        let gamestream_session = self.server_state.sessions.lock().await.active_details();
        let gamestream_active = self.server_state.has_active_pipeline().await;
        let debugfs_probe = probe_linux_hdmi_debugfs();

        let mut st = self.state.lock().unwrap();
        if gamestream_active {
            st.source_mode = "shared_gamestream".to_string();
            st.capture_state = "streaming".to_string();
            if let Some(s) = &gamestream_session {
                if let Some(n) = &s.negotiated {
                    st.width = Some(n.width);
                    st.height = Some(n.height);
                    st.fps = Some(n.fps);
                    st.active_codec = Some(if n.codec == "h265" {
                        VideoCodec::H265
                    } else {
                        VideoCodec::H264
                    });
                }
            }
            if st.signal_state != HdmiSignalState::Active {
                st.signal_state = HdmiSignalState::Active;
                st.last_change_unix = now_unix_secs();
            }
        } else if st.viewers.is_empty() && st.webrtc_viewers.is_empty() {
            st.source_mode = "idle".to_string();
            st.capture_state = "idle".to_string();
            if let Some(probe) = debugfs_probe {
                if probe.signal_state != st.signal_state {
                    st.signal_state = probe.signal_state;
                    st.last_change_unix = now_unix_secs();
                }
                st.width = probe.width;
                st.height = probe.height;
                st.fps = probe.fps;
                st.audio_signal = probe.audio_signal;
            }
        }

        let signal_note = match st.signal_state {
            HdmiSignalState::Active => "HDMI video input active".to_string(),
            HdmiSignalState::NoSignal => {
                "No HDMI signal detected (note: no signal does not necessarily mean Switch 2 is powered off)"
                    .to_string()
            }
            HdmiSignalState::CaptureError => st
                .last_error
                .clone()
                .unwrap_or_else(|| "HDMI capture error".to_string()),
            HdmiSignalState::Unknown => {
                "HDMI signal state unknown while capture is idle".to_string()
            }
        };

        HdmiStatusSnapshot {
            signal_state: st.signal_state,
            signal_note,
            width: st.width,
            height: st.height,
            fps: st.fps,
            audio_signal: st.audio_signal.clone(),
            capture_state: st.capture_state.clone(),
            active_codec: st.active_codec.map(|c| match c {
                VideoCodec::H264 => "h264".into(),
                VideoCodec::H265 => "h265".into(),
            }),
            source_mode: st.source_mode.clone(),
            preview_viewers: st.viewers.len() + st.webrtc_viewers.len(),
            preview_max_viewers: self.max_clients,
            preview_dropped_frames: st.dropped_frames
                + self.total_dropped.load(Ordering::Relaxed)
                + self.server_state.preview_tap.dropped_packets(),
            last_change_unix: st.last_change_unix,
            last_error: st.last_error.clone(),
        }
    }

    pub async fn is_hdmi_signal_active(&self) -> bool {
        self.status().await.signal_state == HdmiSignalState::Active
    }

    /// Synchronously preempt standalone preview so GameStream ALWAYS wins RV1106 V4L2/VENC.
    fn preempt_standalone_for_gamestream(&self) {
        let had_standalone = self.standalone.lock().map(|g| g.is_some()).unwrap_or(false);
        if had_standalone {
            info!("Preempting standalone Web HDMI preview so GameStream session has hardware priority");
            self.stop_standalone_capture();
            if let Ok(mut st) = self.state.lock() {
                st.source_mode = "shared_gamestream".to_string();
                st.capture_state = "switching_to_gamestream".to_string();
                st.muxer = None;
                for v in st.viewers.values_mut() {
                    v.awaiting_idr = true;
                    v.sent_video_init = false;
                    let _ = v.tx.try_send(PreviewStreamFrame::StatusNotice(
                        "GameStream session started; sharing live GameStream encoder stream".into(),
                    ));
                }
                for v in st.webrtc_viewers.values_mut() {
                    v.awaiting_idr = true;
                    let _ = v.tx.try_send(RawPreviewPacket::StatusNotice(
                        "GameStream session started; sharing live GameStream encoder stream".into(),
                    ));
                }
            }
        }
        // Also wait for any asynchronously-stopping standalone thread to finish closing /dev/video0
        self.wait_capture_exited(Duration::from_secs(2));
    }

    fn wait_capture_exited(&self, timeout: Duration) {
        let (lock, cv) = &*self.capture_exited;
        if let Ok(guard) = lock.lock() {
            if !*guard {
                let _ = cv.wait_timeout_while(guard, timeout, |done| !*done);
            }
        }
    }

    fn start_standalone_capture(&self) -> Result<(), String> {
        // Ensure any asynchronously-reaping previous standalone capture has released /dev/video0
        self.wait_capture_exited(Duration::from_secs(2));
        let mut slot = self.standalone.lock().unwrap();
        if slot.is_some() {
            return Ok(());
        }

        // Prefer H.264 30fps @ 2 Mbps for standalone Web preview:
        // keeps crisp 1080p clarity while cutting single-core RV1106 SRTP + Tailscale WireGuard
        // encryption load by ~65% compared to 1080p60 @ 4 Mbps (GameStream sessions remain unaffected).
        let mut preview_cfg = self.server_state.config.clone();
        preview_cfg.video.codec = VideoCodec::H264;
        preview_cfg.video.fps = preview_cfg.video.fps.clamp(1, 30);
        preview_cfg.video.bitrate_kbps = preview_cfg.video.bitrate_kbps.min(2_000);

        let cancel = Arc::new(AtomicBool::new(false));
        let idr_flag = Arc::new(AtomicBool::new(true));
        let mut video_src = self
            .server_state
            .backend_factory
            .create_video_source_cancellable(&preview_cfg, cancel.clone())?;
        let mut video_enc = self
            .server_state
            .backend_factory
            .create_video_encoder(&preview_cfg)?;

        let vcfg = VideoConfig {
            width: preview_cfg.video.width,
            height: preview_cfg.video.height,
            fps: preview_cfg.video.fps,
            bitrate_kbps: preview_cfg.video.bitrate_kbps,
            codec: VideoCodec::H264,
            intra_refresh: false,
        };

        let tx = self.pkt_tx.clone();
        let cancel_bg = cancel.clone();
        let idr_bg = idr_flag.clone();
        let exited_flag = self.capture_exited.clone();
        if let Ok(mut g) = exited_flag.0.lock() {
            *g = false;
        }
        let thread = std::thread::Builder::new()
            .name("web-hdmi-preview".into())
            .spawn(move || {
                struct ExitSignal(Arc<(StdMutex<bool>, Condvar)>);
                impl Drop for ExitSignal {
                    fn drop(&mut self) {
                        if let Ok(mut g) = (self.0).0.lock() {
                            *g = true;
                            (self.0).1.notify_all();
                        }
                    }
                }
                let _exit_signal = ExitSignal(exited_flag);
                if let Err(e) = video_src.configure(&vcfg) {
                    warn!(error = %e, "standalone HDMI preview video_source configure failed");
                    return;
                }
                if let Err(e) = video_enc.configure(&vcfg) {
                    warn!(error = %e, "standalone HDMI preview video_encoder configure failed");
                    return;
                }
                let mut parser = AnnexBParser::new(vcfg.codec);
                let mut last_idr = std::time::Instant::now();
                video_src.request_idr();
                while !cancel_bg.load(Ordering::Acquire) {
                    if idr_bg.swap(false, Ordering::AcqRel)
                        || last_idr.elapsed() >= Duration::from_secs(2)
                    {
                        last_idr = std::time::Instant::now();
                        video_src.request_idr();
                        video_enc.request_idr();
                    }
                    match video_src.next_frame() {
                        Ok(frame) => {
                            let encoded = match frame.payload {
                                VideoPayload::Encoded { .. } => frame,
                                VideoPayload::RawNv12 { .. } => match video_enc.encode(frame) {
                                    Ok(f) => f,
                                    Err(_) => continue,
                                },
                            };
                            let Some(raw_bytes) = encoded.encoded_bytes() else {
                                continue;
                            };
                            let Some(au) = parser.normalize_frame(raw_bytes) else {
                                continue;
                            };
                            let pkt = PreviewMediaPacket::Video {
                                frame_seq: encoded.frame_index as u64,
                                codec: au.codec,
                                width: vcfg.width,
                                height: vcfg.height,
                                fps: vcfg.fps,
                                is_keyframe: au.frame_type == FrameType::Idr,
                                capture_pts_us: encoded.capture_pts_us,
                                capture_duration_us: encoded.capture_duration_us,
                                encode_duration_us: encoded.encode_duration_us,
                                annex_b: au.annex_b,
                            };
                            let _ = tx.try_send(pkt);
                        }
                        Err(VideoError::Io(_)) => continue,
                        Err(VideoError::HardwareUnavailable(msg)) => {
                            warn!(error = %msg, "standalone HDMI preview hardware unavailable");
                            break;
                        }
                        Err(VideoError::Disconnected) => {
                            if cancel_bg.load(Ordering::Acquire) {
                                break;
                            }
                            if video_src.recover().is_err() {
                                std::thread::sleep(Duration::from_millis(250));
                            }
                        }
                        Err(_) => {
                            std::thread::sleep(Duration::from_millis(50));
                        }
                    }
                }
                drop(video_src);
                drop(video_enc);
            })
            .map_err(|e| format!("failed to spawn standalone preview thread: {e}"))?;

        *slot = Some(StandaloneCapture {
            cancel,
            idr_flag,
            thread: Some(thread),
        });
        if let Ok(mut st) = self.state.lock() {
            st.source_mode = "standalone_preview".to_string();
            st.capture_state = "capturing".to_string();
            st.active_codec = Some(VideoCodec::H264);
            st.width = Some(vcfg.width);
            st.height = Some(vcfg.height);
            st.fps = Some(vcfg.fps);
            st.last_error = None;
        }
        info!(
            width = vcfg.width,
            height = vcfg.height,
            fps = vcfg.fps,
            bitrate_kbps = vcfg.bitrate_kbps,
            "started standalone HDMI preview producer"
        );
        Ok(())
    }

    fn stop_standalone_capture(&self) {
        let cap = self.standalone.lock().ok().and_then(|mut g| g.take());
        if let Some(mut c) = cap {
            c.stop_sync();
            info!("stopped standalone HDMI preview producer");
        }
    }

    fn handle_incoming_packet(&self, pkt: PreviewMediaPacket) {
        let mut st = self.state.lock().unwrap();
        if st.viewers.is_empty() && st.webrtc_viewers.is_empty() {
            return;
        }

        match pkt {
            PreviewMediaPacket::Video {
                frame_seq,
                codec,
                width,
                height,
                fps,
                is_keyframe,
                capture_pts_us,
                capture_duration_us,
                encode_duration_us,
                annex_b,
            } => {
                let codec_changed = st.active_codec != Some(codec)
                    || st.width != Some(width)
                    || st.height != Some(height);
                if st.signal_state != HdmiSignalState::Active {
                    st.signal_state = HdmiSignalState::Active;
                    st.last_change_unix = now_unix_secs();
                }
                st.active_codec = Some(codec);
                st.width = Some(width);
                st.height = Some(height);
                st.fps = Some(fps);

                // 1. Fan out zero-copy raw Annex-B directly to WebRTC viewers
                if !st.webrtc_viewers.is_empty() {
                    if codec_changed {
                        for v in st.webrtc_viewers.values_mut() {
                            v.awaiting_idr = true;
                        }
                    }
                    let mut need_standalone_idr = false;
                    for viewer in st.webrtc_viewers.values_mut() {
                        if viewer.awaiting_idr {
                            if !is_keyframe {
                                continue;
                            }
                            viewer.awaiting_idr = false;
                        }
                        let raw_msg = RawPreviewPacket::Video {
                            codec,
                            width,
                            height,
                            fps,
                            is_keyframe,
                            capture_pts_us,
                            capture_us: capture_duration_us,
                            encode_us: encode_duration_us,
                            annex_b: annex_b.clone(),
                        };
                        if viewer.tx.try_send(raw_msg).is_err() {
                            viewer.dropped += 1;
                            viewer.awaiting_idr = true;
                            need_standalone_idr = true;
                            self.total_dropped.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    if need_standalone_idr {
                        if let Ok(guard) = self.standalone.lock() {
                            if let Some(cap) = guard.as_ref() {
                                cap.idr_flag.store(true, Ordering::Release);
                            }
                        }
                    }
                }

                // 2. Skip fMP4 muxing completely when only WebRTC viewers are connected!
                if st.viewers.is_empty() {
                    return;
                }

                if codec_changed || st.muxer.is_none() {
                    st.muxer = Some(VideoFmp4Muxer::new(codec, width, height, fps));
                    for v in st.viewers.values_mut() {
                        v.sent_video_init = false;
                        v.awaiting_idr = true;
                    }
                }

                let (new_init, maybe_seg) = st
                    .muxer
                    .as_mut()
                    .unwrap()
                    .mux_access_unit(&annex_b, is_keyframe);
                let init_seg =
                    new_init.or_else(|| st.muxer.as_ref().and_then(|m| m.init_segment().cloned()));

                let Some(seg_bytes) = maybe_seg else {
                    return;
                };
                let now_ms = now_unix_ms();

                for viewer in st.viewers.values_mut() {
                    if !viewer.sent_video_init {
                        if let Some(init) = &init_seg {
                            if viewer
                                .tx
                                .try_send(PreviewStreamFrame::VideoInit {
                                    mime: init.mime.clone(),
                                    data: init.data.clone(),
                                    codec: init.codec,
                                    width: init.width,
                                    height: init.height,
                                })
                                .is_ok()
                            {
                                viewer.sent_video_init = true;
                            } else {
                                viewer.dropped += 1;
                                self.total_dropped.fetch_add(1, Ordering::Relaxed);
                                continue;
                            }
                        } else {
                            continue;
                        }
                    }

                    if viewer.awaiting_idr {
                        if !is_keyframe {
                            continue;
                        }
                        viewer.awaiting_idr = false;
                    }

                    let msg = PreviewStreamFrame::VideoSeg {
                        seq: frame_seq,
                        is_keyframe,
                        capture_us: capture_duration_us,
                        encode_us: encode_duration_us,
                        server_ts_ms: now_ms,
                        data: seg_bytes.clone(),
                    };
                    if viewer.tx.try_send(msg).is_err() {
                        // Slow browser backpressure: drop frame and wait for next IDR
                        viewer.dropped += 1;
                        viewer.awaiting_idr = true;
                        self.total_dropped.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            PreviewMediaPacket::Audio {
                opus,
                sample_rate,
                channels,
                frame_duration_ms,
            } => {
                st.audio_signal = "active".to_string();

                // 1. Direct zero-transcode Opus delivery to WebRTC viewers
                if !st.webrtc_viewers.is_empty() {
                    for viewer in st.webrtc_viewers.values_mut() {
                        if !viewer.want_audio {
                            continue;
                        }
                        let _ = viewer.tx.try_send(RawPreviewPacket::Audio {
                            opus: opus.clone(),
                            sample_rate,
                            channels,
                            frame_duration_ms,
                        });
                    }
                }

                let any_audio = st.viewers.values().any(|v| v.want_audio);
                if !any_audio {
                    return;
                }
                if st.audio_init.is_none() {
                    let (data, mime) = build_opus_init_segment(sample_rate, channels);
                    st.audio_init = Some((mime, data));
                }
                st.audio_batch.push(opus.to_vec());
                if st.audio_batch.len() < 4 {
                    return;
                }
                let samples_per_frame =
                    (frame_duration_ms.max(5) * (AUDIO_TIMESCALE / 1000)).max(240);
                let frame_count = st.audio_batch.len() as u32;
                let seg = {
                    let refs: Vec<&[u8]> = st.audio_batch.iter().map(|b| b.as_slice()).collect();
                    build_opus_media_segment(
                        st.audio_seq,
                        st.audio_ts_48k,
                        &refs,
                        samples_per_frame,
                    )
                };
                st.audio_seq = st.audio_seq.wrapping_add(1).max(1);
                st.audio_ts_48k = st
                    .audio_ts_48k
                    .wrapping_add((samples_per_frame * frame_count) as u64);
                st.audio_batch.clear();

                let audio_init = st.audio_init.clone();
                for viewer in st.viewers.values_mut() {
                    if !viewer.want_audio {
                        continue;
                    }
                    if !viewer.sent_audio_init {
                        if let Some((mime, data)) = &audio_init {
                            if viewer
                                .tx
                                .try_send(PreviewStreamFrame::AudioInit {
                                    mime: mime.clone(),
                                    data: data.clone(),
                                })
                                .is_ok()
                            {
                                viewer.sent_audio_init = true;
                            } else {
                                continue;
                            }
                        }
                    }
                    let _ = viewer
                        .tx
                        .try_send(PreviewStreamFrame::AudioSeg { data: seg.clone() });
                }
            }
        }
    }
}

struct DebugfsHdmiProbe {
    signal_state: HdmiSignalState,
    width: Option<u32>,
    height: Option<u32>,
    fps: Option<u32>,
    audio_signal: String,
}

fn probe_linux_hdmi_debugfs() -> Option<DebugfsHdmiProbe> {
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string("/sys/kernel/debug/4-0050/hdmirx/status").ok()?;
        let low = text.to_ascii_lowercase();
        let locked =
            low.contains("locked") && !low.contains("unlocked") && !low.contains("no signal");
        if !locked {
            return Some(DebugfsHdmiProbe {
                signal_state: HdmiSignalState::NoSignal,
                width: None,
                height: None,
                fps: None,
                audio_signal: "none".to_string(),
            });
        }
        // Best-effort parse of `1920x1080` and fps if present in debugfs
        let mut width = None;
        let mut height = None;
        for token in text.split_whitespace() {
            if let Some((w, h)) = token.split_once('x') {
                if let (Ok(wv), Ok(hv)) = (
                    w.parse::<u32>(),
                    h.trim_end_matches(|c: char| !c.is_ascii_digit())
                        .parse::<u32>(),
                ) {
                    if (640..=4096).contains(&wv) && (480..=2160).contains(&hv) {
                        width = Some(wv);
                        height = Some(hv);
                        break;
                    }
                }
            }
        }
        let audio_signal =
            if low.contains("audio") && (low.contains("48000") || low.contains("pcm")) {
                "active".to_string()
            } else {
                "unknown".to_string()
            };
        Some(DebugfsHdmiProbe {
            signal_state: HdmiSignalState::Active,
            width,
            height,
            fps: None,
            audio_signal,
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
