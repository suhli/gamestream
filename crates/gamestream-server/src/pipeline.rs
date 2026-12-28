//! Real-time streaming pipelines: Video UDP (RTP/FEC/GCM), Audio UDP (RTP/FEC/CBC),
//! and Control UDP (ENet + Control V2 + InputSink with guaranteed disconnect reset).

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use backend_test::NetworkFaultProfile;
use bytes::Bytes;
use gamestream_protocol::audio_rtp::AudioPacketizer;
use gamestream_protocol::control::{ControlCodec, ControlMessage};
use gamestream_protocol::encryption_flags;
use gamestream_protocol::enet::{EnetEvent, EnetServer};
use gamestream_protocol::video_rtp::VideoPacketizer;
use input_core::{InputEvent, InputSink};
use media_core::audio::OPUS_SILENCE_FRAME_5MS_STEREO;
use media_core::{
    AnnexBParser, AudioConfig, AudioError, AudioPayload, AudioSource, BoundedFrameQueue, FrameType,
    OpusEncoder, PassthroughOrSilenceOpusEncoder, PushOutcome, VideoCodec, VideoConfig,
    VideoEncoder, VideoError, VideoPayload, VideoSource,
};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot, watch, Mutex, Notify};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::metrics::RuntimeMetrics;
use crate::session::{ActiveSession, SessionManager};

/// Already-encoded media packet tapped from an active GameStream pipeline for Web HDMI Preview.
///
/// Uses `Bytes` reference-counted slices so tapping incurs ZERO frame buffer copy.
#[derive(Debug, Clone)]
pub enum PreviewMediaPacket {
    Video {
        frame_seq: u64,
        codec: VideoCodec,
        width: u32,
        height: u32,
        fps: u32,
        is_keyframe: bool,
        capture_pts_us: u64,
        capture_duration_us: u32,
        encode_duration_us: u32,
        annex_b: Bytes,
    },
    Audio {
        opus: Bytes,
        sample_rate: u32,
        channels: u8,
        frame_duration_ms: u32,
    },
}

/// Zero-overhead non-blocking tap attached to [`ServerState`] for optional Web HDMI Preview.
///
/// When no Web preview viewer is subscribed (`subscriber_count == 0`), hot paths execute a single
/// `Ordering::Relaxed` atomic load and skip all work. When viewers are active, publishing uses
/// `try_send` so a slow preview consumer can NEVER block or degrade GameStream RTP delivery.
pub struct PreviewTap {
    subscriber_count: AtomicUsize,
    dropped_packets: AtomicU64,
    tx: StdMutex<Option<mpsc::Sender<PreviewMediaPacket>>>,
    preempt_cb: StdMutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl Default for PreviewTap {
    fn default() -> Self {
        Self::new()
    }
}

impl PreviewTap {
    pub fn new() -> Self {
        Self {
            subscriber_count: AtomicUsize::new(0),
            dropped_packets: AtomicU64::new(0),
            tx: StdMutex::new(None),
            preempt_cb: StdMutex::new(None),
        }
    }

    #[inline]
    pub fn has_subscribers(&self) -> bool {
        self.subscriber_count.load(Ordering::Relaxed) > 0
    }

    pub fn set_subscriber_count(&self, count: usize) {
        self.subscriber_count.store(count, Ordering::Relaxed);
    }

    pub fn set_sender(&self, sender: Option<mpsc::Sender<PreviewMediaPacket>>) {
        if let Ok(mut guard) = self.tx.lock() {
            *guard = sender;
        }
    }

    /// Register a callback invoked synchronously before a GameStream pipeline opens hardware,
    /// allowing standalone Web preview capture to yield hardware immediately.
    pub fn set_preempt_callback(&self, cb: Option<Arc<dyn Fn() + Send + Sync>>) {
        if let Ok(mut guard) = self.preempt_cb.lock() {
            *guard = cb;
        }
    }

    pub fn notify_gamestream_starting(&self) {
        let cb = self.preempt_cb.lock().ok().and_then(|g| g.clone());
        if let Some(f) = cb {
            f();
        }
    }

    pub fn dropped_packets(&self) -> u64 {
        self.dropped_packets.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn try_publish(&self, pkt: PreviewMediaPacket) {
        if !self.has_subscribers() {
            return;
        }
        if let Ok(guard) = self.tx.try_lock() {
            if let Some(tx) = guard.as_ref() {
                if tx.try_send(pkt).is_err() {
                    self.dropped_packets.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }
}

/// Handle to a running streaming session's video/audio/control tasks.
pub struct RunningPipeline {
    pub generation: u64,
    pub session_id: String,
    stop_tx: watch::Sender<bool>,
    cancel_flag: Arc<AtomicBool>,
    video_thread: Option<std::thread::JoinHandle<()>>,
    audio_thread: Option<std::thread::JoinHandle<()>>,
    handles: Vec<JoinHandle<()>>,
    input_sink: Arc<dyn InputSink>,
    idr_requested: Arc<AtomicBool>,
    pending_bitrate_kbps: Arc<AtomicU32>,
}

impl Drop for RunningPipeline {
    fn drop(&mut self) {
        self.cancel_flag.store(true, Ordering::Release);
        let _ = self.stop_tx.send(true);
        let _ = self.input_sink.reset_all();
    }
}

impl RunningPipeline {
    /// Request an immediate IDR keyframe from the active video source/encoder.
    pub fn request_idr(&self) {
        self.idr_requested.store(true, Ordering::Release);
    }

    /// Dynamically adjust target video bitrate (kbps) on the active video source/encoder.
    pub fn set_bitrate_kbps(&self, bitrate_kbps: u32) -> bool {
        if (100..=200_000).contains(&bitrate_kbps) {
            self.pending_bitrate_kbps
                .store(bitrate_kbps, Ordering::Release);
            true
        } else {
            false
        }
    }

    /// Stop all pipeline tasks and guarantee `InputSink::reset_all()` is executed.
    /// Joins the dedicated video OS thread on a blocking worker so the Tokio executor never stalls.
    pub async fn stop(mut self) {
        self.cancel_flag.store(true, Ordering::Release);
        let _ = self.stop_tx.send(true);
        for handle in self.handles.drain(..) {
            let _ = handle.await;
        }
        if let Some(vt) = self.video_thread.take() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = vt.join();
            })
            .await;
        }
        if let Some(at) = self.audio_thread.take() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = at.join();
            })
            .await;
        }
        if let Err(e) = self.input_sink.reset_all() {
            warn!(error = %e, "InputSink::reset_all failed during pipeline stop");
        }
    }
}

/// Prepared video producer running on a single dedicated long-lived OS thread.
///
/// Running `configure`, `next_frame`, `recover`, AND `Drop` on the SAME dedicated OS thread
/// guarantees two critical invariants on Linux:
/// 1. `PR_SET_PDEATHSIG` tracks the creating OS thread; keeping the creator alive for the whole
///    pipeline lifetime prevents Tokio blocking-pool thread retirement from killing `stream-capture`.
/// 2. Blocking `stream-capture` shutdown on drop never stalls the single-core Tokio executor.
pub struct PreparedVideoProducer {
    go_tx: Option<oneshot::Sender<bool>>,
    thread: Option<std::thread::JoinHandle<()>>,
    stop_tx: watch::Sender<bool>,
    stop_rx: watch::Receiver<bool>,
    cancel_flag: Arc<AtomicBool>,
    idr_requested: Arc<AtomicBool>,
    pending_bitrate_kbps: Arc<AtomicU32>,
    video_queue: Arc<StdMutex<BoundedFrameQueue>>,
    video_notify: Arc<Notify>,
    generation: u64,
}

impl PreparedVideoProducer {
    /// Abort a prepared producer cleanly off the Tokio executor (e.g. if session was superseded).
    pub async fn abort(mut self) {
        self.cancel_flag.store(true, Ordering::Release);
        let _ = self.stop_tx.send(true);
        if let Some(tx) = self.go_tx.take() {
            let _ = tx.send(false);
        }
        if let Some(t) = self.thread.take() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = t.join();
            })
            .await;
        }
    }
}

/// Configure `video_source` & `video_encoder` on a single dedicated OS thread, returning a
/// [`PreparedVideoProducer`] ready to be activated once session ownership is confirmed.
#[allow(clippy::too_many_arguments)]
pub async fn prepare_video_producer(
    generation: u64,
    session_id: String,
    vcfg: VideoConfig,
    mut video_source: Box<dyn VideoSource>,
    mut video_encoder: Box<dyn VideoEncoder>,
    cancel_flag: Arc<AtomicBool>,
    metrics: Arc<RuntimeMetrics>,
    sessions: Arc<Mutex<SessionManager>>,
    running_pipeline_slot: Arc<Mutex<Option<RunningPipeline>>>,
    max_video_queue: usize,
) -> Result<PreparedVideoProducer, String> {
    let (stop_tx, stop_rx) = watch::channel(false);
    let idr_requested = Arc::new(AtomicBool::new(true));
    let pending_bitrate_kbps = Arc::new(AtomicU32::new(0));
    let video_queue = Arc::new(StdMutex::new(BoundedFrameQueue::new(
        max_video_queue.max(1),
    )));
    let video_notify = Arc::new(Notify::new());

    let (cfg_tx, cfg_rx) = oneshot::channel::<Result<(), String>>();
    let (go_tx, go_rx) = oneshot::channel::<bool>();

    let prod_stop = stop_rx.clone();
    let prod_stop_all = stop_tx.clone();
    let prod_cancel = cancel_flag.clone();
    let prod_idr = idr_requested.clone();
    let prod_bitrate = pending_bitrate_kbps.clone();
    let prod_queue = video_queue.clone();
    let prod_notify = video_notify.clone();
    let prod_metrics = metrics;
    let prod_sessions = sessions;
    let prod_pipeline_slot = running_pipeline_slot;
    let prod_session_id = session_id;
    let rt_handle = tokio::runtime::Handle::current();

    let thread = std::thread::Builder::new()
        .name(format!("gs-vid-{generation}"))
        .spawn(move || {
            let cfg_res = (|| {
                video_source
                    .configure(&vcfg)
                    .map_err(|e| format!("video source configure: {e}"))?;
                video_encoder
                    .configure(&vcfg)
                    .map_err(|e| format!("video encoder configure: {e}"))?;
                Ok::<(), String>(())
            })();

            if let Err(err) = cfg_res {
                drop(video_source);
                drop(video_encoder);
                let _ = cfg_tx.send(Err(err));
                return;
            }
            if cfg_tx.send(Ok(())).is_err() {
                drop(video_source);
                drop(video_encoder);
                return;
            }

            // Wait for caller to confirm session is still active before entering capture loop
            if !matches!(go_rx.blocking_recv(), Ok(true)) {
                drop(video_source);
                drop(video_encoder);
                return;
            }

            let mut fatal_exit = false;
            while !*prod_stop.borrow() && !prod_cancel.load(Ordering::Acquire) {
                let new_br = prod_bitrate.swap(0, Ordering::AcqRel);
                if new_br > 0 {
                    if let Err(e) = video_source.set_bitrate_kbps(new_br) {
                        warn!(bitrate_kbps = new_br, error = %e, "video source bitrate update failed");
                    }
                    if let Err(e) = video_encoder.set_bitrate_kbps(new_br) {
                        warn!(bitrate_kbps = new_br, error = %e, "video encoder bitrate update failed");
                    }
                }

                if prod_idr.swap(false, Ordering::AcqRel) {
                    video_source.request_idr();
                    video_encoder.request_idr();
                }

                let raw_frame = match video_source.next_frame() {
                    Ok(f) => f,
                    Err(VideoError::HardwareUnavailable(msg)) => {
                        warn!(error = %msg, "fatal hardware video source failure; tearing down session without test fallback");
                        prod_metrics.record_session_error();
                        fatal_exit = true;
                        break;
                    }
                    Err(VideoError::Disconnected) => {
                        if *prod_stop.borrow() || prod_cancel.load(Ordering::Acquire) {
                            break;
                        }
                        warn!("video source disconnected; attempting recovery");
                        prod_metrics.record_session_error();
                        match video_source.recover() {
                            Ok(()) => {
                                prod_idr.store(true, Ordering::Release);
                            }
                            Err(VideoError::HardwareUnavailable(msg)) => {
                                warn!(error = %msg, "video source recovery exhausted; tearing down session");
                                prod_metrics.record_session_error();
                                fatal_exit = true;
                                break;
                            }
                            Err(VideoError::Disconnected)
                                if *prod_stop.borrow() || prod_cancel.load(Ordering::Acquire) =>
                            {
                                break;
                            }
                            Err(e) => {
                                warn!(error = %e, "video source recovery attempt failed");
                                std::thread::sleep(Duration::from_millis(50));
                            }
                        }
                        continue;
                    }
                    Err(VideoError::Io(msg)) => {
                        debug!(detail = %msg, "video source wait timeout / transient I/O");
                        continue;
                    }
                    Err(e) => {
                        warn!(error = %e, "video source error");
                        prod_metrics.record_session_error();
                        std::thread::sleep(Duration::from_millis(20));
                        continue;
                    }
                };

                let encoded = match raw_frame.payload {
                    VideoPayload::Encoded { .. } => raw_frame,
                    VideoPayload::RawNv12 { .. } => match video_encoder.encode(raw_frame) {
                        Ok(f) => f,
                        Err(e) => {
                            warn!(error = %e, "video encoder error; attempting recovery");
                            let _ = video_encoder.recover();
                            prod_idr.store(true, Ordering::Release);
                            continue;
                        }
                    },
                };

                let cap_us = encoded.capture_duration_us;
                let enc_us = encoded.encode_duration_us;
                let mut q = prod_queue.lock().unwrap();
                let outcome = q.push(encoded);
                let depth = q.len() as u32;
                drop(q);

                prod_metrics.record_video_in(cap_us, enc_us, depth);
                if let PushOutcome::DroppedStale { dropped, need_idr } = outcome {
                    prod_metrics.record_video_drop(dropped as u64, depth);
                    if need_idr {
                        prod_idr.store(true, Ordering::Release);
                    }
                }
                prod_notify.notify_one();
            }

            // Release video_source/encoder on the same OS thread that created them
            drop(video_source);
            drop(video_encoder);
            if fatal_exit {
                prod_cancel.store(true, Ordering::Release);
                let _ = prod_stop_all.send(true);
                rt_handle.spawn(async move {
                    let mut sm = prod_sessions.lock().await;
                    sm.terminate_if_session(&prod_session_id);
                    drop(sm);
                    let mut slot = prod_pipeline_slot.lock().await;
                    if slot.as_ref().is_some_and(|p| p.generation == generation) {
                        slot.take();
                    }
                });
            }
        })
        .map_err(|e| format!("failed to spawn dedicated video producer thread: {e}"))?;

    match cfg_rx.await {
        Ok(Ok(())) => Ok(PreparedVideoProducer {
            go_tx: Some(go_tx),
            thread: Some(thread),
            stop_tx,
            stop_rx,
            cancel_flag,
            idr_requested,
            pending_bitrate_kbps,
            video_queue,
            video_notify,
            generation,
        }),
        Ok(Err(e)) => {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = thread.join();
            })
            .await;
            Err(e)
        }
        Err(_) => {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = thread.join();
            })
            .await;
            Err("video producer thread terminated unexpectedly during configure".into())
        }
    }
}

/// Activate a prepared video producer alongside audio and control UDP tasks sharing a single
/// monotonic A/V session clock.
#[allow(clippy::too_many_arguments)]
pub fn activate_streaming_pipeline(
    session: ActiveSession,
    mut prepared: PreparedVideoProducer,
    video_sock: Arc<UdpSocket>,
    audio_sock: Arc<UdpSocket>,
    control_sock: Arc<UdpSocket>,
    mut audio_source: Option<Box<dyn AudioSource>>,
    input_sink: Arc<dyn InputSink>,
    metrics: Arc<RuntimeMetrics>,
    sessions: Arc<Mutex<SessionManager>>,
    running_pipeline_slot: Arc<Mutex<Option<RunningPipeline>>>,
    session_timeout: Duration,
    audio_fec_enabled: bool,
    fault_profile: NetworkFaultProfile,
    preview_tap: Arc<PreviewTap>,
) -> Result<RunningPipeline, String> {
    let negotiated = session.negotiated.clone().unwrap_or_default();
    let acfg = AudioConfig {
        frame_duration_ms: negotiated.audio_packet_duration_ms,
        ..Default::default()
    };

    let generation = prepared.generation;
    let stop_tx = prepared.stop_tx.clone();
    let stop_rx = prepared.stop_rx.clone();
    let cancel_flag = prepared.cancel_flag.clone();
    let idr_requested = prepared.idr_requested.clone();
    let pending_bitrate_kbps = prepared.pending_bitrate_kbps.clone();
    let video_queue = prepared.video_queue.clone();
    let video_notify = prepared.video_notify.clone();
    let session_clock = Instant::now();

    if let Some(tx) = prepared.go_tx.take() {
        let _ = tx.send(true);
    }
    let video_thread = prepared.thread.take();

    // 2. Video UDP sender + ping listener task
    let video_sender = {
        let mut stop = stop_rx.clone();
        let queue = video_queue.clone();
        let notify = video_notify.clone();
        let metrics = metrics.clone();
        let idr = idr_requested.clone();
        let ping_payload = session.video_ping_payload;
        let enc_key = if (negotiated.encryption_flags & encryption_flags::VIDEO) != 0 {
            Some(session.rikey)
        } else {
            None
        };
        let codec = negotiated.codec;
        let width = negotiated.width;
        let height = negotiated.height;
        let fps = negotiated.fps.max(1);
        let packet_size = negotiated.packet_size;
        let fec_enabled = negotiated.fec_enabled;
        let fec_pct = negotiated.fec_percentage;
        let min_fec = negotiated.min_required_fec_packets as usize;
        let v_tap = preview_tap.clone();

        tokio::spawn(async move {
            let mut parser = AnnexBParser::new(codec);
            let mut packetizer =
                VideoPacketizer::new(packet_size, fec_enabled, fec_pct, min_fec, enc_key);
            let mut fault_sim = if fault_profile.is_disabled() {
                None
            } else {
                Some(fault_profile.into_simulator())
            };
            let mut client_addr: Option<SocketAddr> = None;
            let mut ping_buf = [0u8; 64];
            let mut pts_anchor: Option<(u64, u64)> = None;
            let mut last_capture_pts_us: u64 = 0;
            let mut last_emitted_ts_us: u64 = 0;

            loop {
                tokio::select! {
                    _ = stop.changed() => break,
                    recv = video_sock.recv_from(&mut ping_buf) => {
                        if let Ok((n, peer)) = recv {
                            // Accept Moonlight ping ("PING" or 16-byte X-SS-Ping-Payload)
                            let is_ping = (n >= 4 && &ping_buf[..4] == b"PING")
                                || (n >= 16 && ping_buf[..16] == ping_payload);
                            if is_ping && client_addr != Some(peer) {
                                info!(%peer, "video UDP peer registered");
                                client_addr = Some(peer);
                                idr.store(true, Ordering::Release);
                            }
                        }
                    }
                    _ = notify.notified() => {
                        loop {
                            let (frame_opt, depth) = {
                                let mut q = queue.lock().unwrap();
                                (q.pop(), q.len() as u32)
                            };
                            let Some(frame) = frame_opt else { break; };
                            let Some(peer) = client_addr else { continue; };
                            let Some(raw_bytes) = frame.encoded_bytes() else { continue; };

                            let t_pkt = Instant::now();
                            let au = match parser.normalize_frame(raw_bytes) {
                                Some(au) => au,
                                None => continue,
                            };

                            if v_tap.has_subscribers() {
                                v_tap.try_publish(PreviewMediaPacket::Video {
                                    frame_seq: frame.frame_index as u64,
                                    codec: au.codec,
                                    width,
                                    height,
                                    fps,
                                    is_keyframe: au.frame_type == FrameType::Idr,
                                    capture_pts_us: frame.capture_pts_us,
                                    capture_duration_us: frame.capture_duration_us,
                                    encode_duration_us: frame.encode_duration_us,
                                    annex_b: au.annex_b.clone(),
                                });
                            }

                            // 90kHz RTP timestamp anchored to hardware capture PTS when available
                            // (eliminates encode/queue jitter from client Host Frametime), synced
                            // to the shared monotonic session clock at the first frame.
                            let now_session_us = session_clock.elapsed().as_micros() as u64;
                            let ts_us = if frame.capture_pts_us > 0
                                && frame.capture_pts_us >= last_capture_pts_us
                            {
                                last_capture_pts_us = frame.capture_pts_us;
                                let (base_pts, base_session) =
                                    *pts_anchor.get_or_insert((frame.capture_pts_us, now_session_us));
                                base_session.saturating_add(frame.capture_pts_us - base_pts)
                            } else {
                                now_session_us
                            }
                            .max(last_emitted_ts_us);
                            last_emitted_ts_us = ts_us;
                            let rtp_ts = ((ts_us * 90) / 1000) as u32;
                            let host_latency_us = frame.capture_duration_us + frame.encode_duration_us;

                            let packets = match packetizer.packetize_frame(
                                &au.annex_b,
                                au.frame_type,
                                rtp_ts,
                                host_latency_us,
                            ) {
                                Ok(p) => p,
                                Err(e) => {
                                    warn!(error = %e, "video packetization failed; requesting IDR recovery");
                                    idr.store(true, Ordering::Release);
                                    continue;
                                }
                            };
                            let pkt_fec_us = t_pkt.elapsed().as_micros() as u32;

                            // Burst pacing for large frames (especially IDRs >32 packets / ~45 KB):
                            // spread into 2..=4 bursts spaced by ~2ms so Wi-Fi AP TX queues don't
                            // overflow while keeping small P-frames at zero pacing latency.
                            let t_send = Instant::now();
                            let frame_budget_us = 1_000_000u64 / fps as u64;
                            let (burst_size, burst_step) = if packets.len() > 32 {
                                let num_bursts = (packets.len() / 32).clamp(2, 4);
                                let step_us = (frame_budget_us / 2 / num_bursts as u64)
                                    .clamp(2_000, 3_000);
                                (packets.len().div_ceil(num_bursts), Duration::from_micros(step_us))
                            } else {
                                (packets.len().max(1), Duration::ZERO)
                            };

                            let mut total_bytes = 0u64;
                            let mut sent_pkts = 0u64;
                            for (pkt_i, pkt) in packets.iter().enumerate() {
                                if let Some(sim) = fault_sim.as_mut() {
                                    match sim.next_action() {
                                        None => continue, // simulated packet drop
                                        Some(delay) if !delay.is_zero() => {
                                            tokio::time::sleep(delay).await;
                                        }
                                        _ => {}
                                    }
                                }
                                if video_sock.send_to(pkt, peer).await.is_ok() {
                                    total_bytes += pkt.len() as u64;
                                    sent_pkts += 1;
                                }
                                if !burst_step.is_zero()
                                    && (pkt_i + 1) % burst_size == 0
                                    && pkt_i + 1 < packets.len()
                                {
                                    tokio::time::sleep(burst_step).await;
                                }
                            }
                            let send_us = t_send.elapsed().as_micros() as u32;
                            metrics.record_video_out(total_bytes, sent_pkts, pkt_fec_us, send_us, depth);
                        }
                    }
                }
            }
        })
    };

    // 3. Audio UDP sender + ping listener task.
    // For live blocking hardware audio sources (e.g. `rv1106-hdmi-audio`), capture runs on a
    // dedicated OS thread synchronized to the 48kHz hardware clock so it never blocks Tokio
    // and avoids 5ms timer drift clicks.
    let use_live_audio_thread = audio_source
        .as_ref()
        .is_some_and(|s| s.name() == "rv1106-hdmi-audio");

    let mut audio_thread: Option<std::thread::JoinHandle<()>> = None;
    let audio_task = if use_live_audio_thread {
        let mut hw_audio = audio_source.take().unwrap();
        let audio_queue: Arc<StdMutex<VecDeque<Bytes>>> =
            Arc::new(StdMutex::new(VecDeque::with_capacity(4)));
        let audio_notify = Arc::new(Notify::new());
        let aud_stop = stop_rx.clone();
        let aud_cancel = cancel_flag.clone();
        let aud_queue_prod = audio_queue.clone();
        let aud_notify_prod = audio_notify.clone();
        let aud_metrics = metrics.clone();

        let thread_res = std::thread::Builder::new()
            .name(format!("gs-aud-{generation}"))
            .spawn(move || {
                if let Err(e) = hw_audio.configure(&acfg) {
                    warn!(error = %e, "RV1106 HDMI audio configure failed; audio task will emit silence");
                    return;
                }
                while !*aud_stop.borrow() && !aud_cancel.load(Ordering::Acquire) {
                    match hw_audio.next_frame() {
                        Ok(frame) => {
                            let opus = match frame.payload {
                                AudioPayload::Opus(b) => b,
                                AudioPayload::PcmI16(_) => {
                                    Bytes::from_static(&OPUS_SILENCE_FRAME_5MS_STEREO)
                                }
                            };
                            let mut q = aud_queue_prod.lock().unwrap();
                            // Cap queue depth to 4 frames (20ms) so audio never lags behind video
                            while q.len() >= 4 {
                                q.pop_front();
                                aud_metrics.record_audio_drop(1);
                            }
                            q.push_back(opus);
                            drop(q);
                            aud_notify_prod.notify_one();
                        }
                        Err(AudioError::Io(_)) => continue,
                        Err(AudioError::Unavailable) => {
                            if *aud_stop.borrow() || aud_cancel.load(Ordering::Acquire) {
                                break;
                            }
                            warn!("RV1106 HDMI audio unavailable; retrying configure in 500ms");
                            std::thread::sleep(Duration::from_millis(500));
                            if *aud_stop.borrow() || aud_cancel.load(Ordering::Acquire) {
                                break;
                            }
                            let _ = hw_audio.configure(&acfg);
                        }
                        Err(e) => {
                            debug!(error = %e, "RV1106 HDMI audio error");
                            aud_metrics.record_audio_drop(1);
                            std::thread::sleep(Duration::from_millis(20));
                        }
                    }
                }
                drop(hw_audio);
            });
        match thread_res {
            Ok(t) => audio_thread = Some(t),
            Err(e) => {
                warn!(error = %e, "failed to spawn audio capture thread; falling back to silence")
            }
        }

        let mut stop = stop_rx.clone();
        let metrics = metrics.clone();
        let ping_payload = session.audio_ping_payload;
        let audio_enc = if (negotiated.encryption_flags & encryption_flags::AUDIO) != 0 {
            Some((session.rikey, session.rikeyid))
        } else {
            None
        };
        let frame_ms = negotiated.audio_packet_duration_ms.max(5);
        let a_tap = preview_tap.clone();

        tokio::spawn(async move {
            let mut packetizer = AudioPacketizer::new(audio_enc, audio_fec_enabled);
            let mut client_addr: Option<SocketAddr> = None;
            let mut ping_buf = [0u8; 64];
            let mut last_sent = Instant::now();
            let samples_per_pkt = frame_ms * 48;
            let mut rtp_ts_48k: Option<u32> = None;
            let mut fallback = tokio::time::interval(Duration::from_millis(frame_ms as u64 * 4));
            fallback.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            loop {
                tokio::select! {
                    _ = stop.changed() => break,
                    recv = audio_sock.recv_from(&mut ping_buf) => {
                        if let Ok((n, peer)) = recv {
                            let is_ping = (n >= 4 && &ping_buf[..4] == b"PING")
                                || (n >= 16 && ping_buf[..16] == ping_payload);
                            if is_ping && client_addr != Some(peer) {
                                info!(%peer, "audio UDP peer registered");
                                client_addr = Some(peer);
                            }
                        }
                    }
                    _ = audio_notify.notified() => {
                        loop {
                            let (pkt_opt, qdepth) = {
                                let mut q = audio_queue.lock().unwrap();
                                (q.pop_front(), q.len() as u32)
                            };
                            let Some(opus) = pkt_opt else { break; };
                            if a_tap.has_subscribers() {
                                a_tap.try_publish(PreviewMediaPacket::Audio {
                                    opus: opus.clone(),
                                    sample_rate: 48_000,
                                    channels: 2,
                                    frame_duration_ms: frame_ms,
                                });
                            }
                            let Some(peer) = client_addr else { continue; };
                            let ts = match rtp_ts_48k {
                                Some(prev) => prev.wrapping_add(samples_per_pkt),
                                None => ((session_clock.elapsed().as_micros() as u64 * 48) / 1000) as u32,
                            };
                            rtp_ts_48k = Some(ts);
                            match packetizer.packetize_opus(&opus, ts) {
                                Ok(pkts) => {
                                    let mut sent = 0u64;
                                    for pkt in pkts {
                                        if audio_sock.send_to(&pkt, peer).await.is_ok() {
                                            sent += 1;
                                        }
                                    }
                                    last_sent = Instant::now();
                                    metrics.record_audio_out(sent, qdepth);
                                }
                                Err(e) => warn!(error = %e, "audio packetization error"),
                            }
                        }
                    }
                    _ = fallback.tick() => {
                        // Keep audio stream alive with silence if HDMI audio is temporarily absent
                        let Some(peer) = client_addr else { continue; };
                        if last_sent.elapsed() >= Duration::from_millis(25) {
                            let ts = match rtp_ts_48k {
                                Some(prev) => prev.wrapping_add(samples_per_pkt),
                                None => ((session_clock.elapsed().as_micros() as u64 * 48) / 1000) as u32,
                            };
                            rtp_ts_48k = Some(ts);
                            if let Ok(pkts) = packetizer.packetize_opus(&OPUS_SILENCE_FRAME_5MS_STEREO, ts) {
                                let mut sent = 0u64;
                                for pkt in pkts {
                                    if audio_sock.send_to(&pkt, peer).await.is_ok() {
                                        sent += 1;
                                    }
                                }
                                last_sent = Instant::now();
                                metrics.record_audio_out(sent, 0);
                            }
                        }
                    }
                }
            }
        })
    } else {
        let mut stop = stop_rx.clone();
        let metrics = metrics.clone();
        let ping_payload = session.audio_ping_payload;
        let audio_enc = if (negotiated.encryption_flags & encryption_flags::AUDIO) != 0 {
            Some((session.rikey, session.rikeyid))
        } else {
            None
        };
        let frame_ms = negotiated.audio_packet_duration_ms.max(5);
        let a_tap = preview_tap.clone();

        tokio::spawn(async move {
            let mut packetizer = AudioPacketizer::new(audio_enc, audio_fec_enabled);
            let mut encoder = PassthroughOrSilenceOpusEncoder::new();
            let _ = encoder.configure(&acfg);
            let mut client_addr: Option<SocketAddr> = None;
            let mut ping_buf = [0u8; 64];
            let mut ticker = tokio::time::interval(Duration::from_millis(frame_ms as u64));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            loop {
                tokio::select! {
                    _ = stop.changed() => break,
                    recv = audio_sock.recv_from(&mut ping_buf) => {
                        if let Ok((n, peer)) = recv {
                            let is_ping = (n >= 4 && &ping_buf[..4] == b"PING")
                                || (n >= 16 && ping_buf[..16] == ping_payload);
                            if is_ping && client_addr != Some(peer) {
                                info!(%peer, "audio UDP peer registered");
                                client_addr = Some(peer);
                            }
                        }
                    }
                    _ = ticker.tick() => {
                        let Some(peer) = client_addr else { continue; };
                        // Acquire pre-encoded Opus or PCM frame; degrade gracefully to silence if unavailable
                        let opus_bytes = match audio_source.as_mut() {
                            Some(src) => match src.next_frame() {
                                Ok(frame) => match frame.payload {
                                    AudioPayload::Opus(b) => b.to_vec(),
                                    AudioPayload::PcmI16(pcm) => encoder
                                        .encode_pcm(&pcm, frame.samples_per_channel as usize)
                                        .map(|b| b.to_vec())
                                        .unwrap_or_else(|_| OPUS_SILENCE_FRAME_5MS_STEREO.to_vec()),
                                },
                                Err(AudioError::Unavailable) => {
                                    OPUS_SILENCE_FRAME_5MS_STEREO.to_vec()
                                }
                                Err(e) => {
                                    debug!(error = %e, "audio source error; sending silence");
                                    metrics.record_audio_drop(1);
                                    OPUS_SILENCE_FRAME_5MS_STEREO.to_vec()
                                }
                            },
                            None => OPUS_SILENCE_FRAME_5MS_STEREO.to_vec(),
                        };

                        if a_tap.has_subscribers() {
                            a_tap.try_publish(PreviewMediaPacket::Audio {
                                opus: Bytes::copy_from_slice(&opus_bytes),
                                sample_rate: 48_000,
                                channels: 2,
                                frame_duration_ms: frame_ms,
                            });
                        }

                        // 48kHz RTP timestamp derived from the SAME monotonic session clock as video
                        let rtp_ts_48k =
                            ((session_clock.elapsed().as_micros() as u64 * 48) / 1000) as u32;
                        match packetizer.packetize_opus(&opus_bytes, rtp_ts_48k) {
                            Ok(pkts) => {
                                let mut sent = 0u64;
                                for pkt in pkts {
                                    if audio_sock.send_to(&pkt, peer).await.is_ok() {
                                        sent += 1;
                                    }
                                }
                                metrics.record_audio_out(sent, 0);
                            }
                            Err(e) => warn!(error = %e, "audio packetization error"),
                        }
                    }
                }
            }
        })
    };

    // 4. Control UDP task (ENet server + Control V2 + InputSink + disconnect reset)
    let control_task = {
        let mut stop = stop_rx.clone();
        let stop_all = stop_tx.clone();
        let input_sink = input_sink.clone();
        let metrics = metrics.clone();
        let idr = idr_requested.clone();
        let sessions = sessions.clone();
        let pipeline_slot = running_pipeline_slot.clone();
        let ctrl_session_id = session.session_id.clone();
        let ctrl_cancel = cancel_flag.clone();
        let ctrl_key = if (negotiated.encryption_flags & encryption_flags::CONTROL_V2) != 0 {
            Some(session.rikey)
        } else {
            None
        };

        tokio::spawn(async move {
            let mut enet = EnetServer::new(session_timeout);
            let mut codec = ControlCodec::new(ctrl_key);
            let mut recv_buf = [0u8; 4096];
            let mut watchdog = tokio::time::interval(Duration::from_secs(1));
            let mut ever_connected = false;
            let first_peer_deadline = Instant::now() + session_timeout;

            loop {
                tokio::select! {
                    _ = stop.changed() => break,
                    _ = watchdog.tick() => {
                        let timed_out = enet.check_timeout()
                            || (!ever_connected && Instant::now() >= first_peer_deadline);
                        if timed_out {
                            warn!("control ENet peer timed out (or never connected after PLAY); resetting gamepad and terminating session");
                            codec.reset_gamepads();
                            let _ = input_sink.reset_all();
                            metrics.record_session_error();
                            let mut sm = sessions.lock().await;
                            sm.terminate_if_session(&ctrl_session_id);
                            drop(sm);
                            ctrl_cancel.store(true, Ordering::Release);
                            let _ = stop_all.send(true);
                            // H3 & H4: detach slot cleanup and guard by generation so control_task
                            // never awaits pipeline_slot while stop() is joining control_task.
                            let slot_ref = pipeline_slot.clone();
                            tokio::spawn(async move {
                                let mut slot = slot_ref.lock().await;
                                if slot.as_ref().is_some_and(|p| p.generation == generation) {
                                    slot.take();
                                }
                            });
                            break;
                        }
                        // Poll reserved rumble feedback from InputSink and forward if connected
                        if enet.is_connected() {
                            if let Some(rumble) = input_sink.poll_rumble() {
                                if let Ok(payload) = codec.encode_rumble(&rumble) {
                                    if let Some((peer, pkt)) = enet.build_reliable_packet(0, &payload) {
                                        let _ = control_sock.send_to(&pkt, peer).await;
                                    }
                                }
                            }
                        }
                    }
                    recv = control_sock.recv_from(&mut recv_buf) => {
                        let Ok((len, peer)) = recv else { continue; };
                        let (replies, events) = match enet.handle_datagram(peer, &recv_buf[..len]) {
                            Ok(r) => r,
                            Err(e) => {
                                warn!(%peer, error = %e, "ignoring malformed ENet datagram");
                                continue;
                            }
                        };
                        for (dst, pkt) in replies {
                            let _ = control_sock.send_to(&pkt, dst).await;
                        }

                        for ev in events {
                            match ev {
                                EnetEvent::Connected { addr, connect_data, .. } => {
                                    ever_connected = true;
                                    info!(%addr, connect_data, "control ENet peer connected");
                                    sessions.lock().await.touch();
                                }
                                EnetEvent::Disconnected { reason } => {
                                    info!(reason, "control ENet peer disconnected; resetting gamepad");
                                    codec.reset_gamepads();
                                    let _ = input_sink.reset_all();
                                    let mut sm = sessions.lock().await;
                                    sm.terminate_if_session(&ctrl_session_id);
                                    drop(sm);
                                    ctrl_cancel.store(true, Ordering::Release);
                                    let _ = stop_all.send(true);
                                    let slot_ref = pipeline_slot.clone();
                                    tokio::spawn(async move {
                                        let mut slot = slot_ref.lock().await;
                                        if slot.as_ref().is_some_and(|p| p.generation == generation) {
                                            slot.take();
                                        }
                                    });
                                    return;
                                }
                                EnetEvent::Packet { payload, .. } => {
                                    sessions.lock().await.touch();
                                    let msgs = match codec.decode_client_packet(&payload) {
                                        Ok(m) => m,
                                        Err(e) => {
                                            warn!(error = %e, "control packet decode failed");
                                            continue;
                                        }
                                    };
                                    for msg in msgs {
                                        match msg {
                                            ControlMessage::StartA | ControlMessage::StartB => {
                                                idr.store(true, Ordering::Release);
                                            }
                                            ControlMessage::PeriodicPing => {}
                                            ControlMessage::IdrFrameRequest => {
                                                metrics.record_idr_request();
                                                idr.store(true, Ordering::Release);
                                            }
                                            ControlMessage::InvalidateRefFrames { .. } => {
                                                metrics.record_idr_request();
                                                idr.store(true, Ordering::Release);
                                            }
                                            ControlMessage::LossStats { packets_lost, .. } => {
                                                // LossStats is periodic telemetry (includes FEC-recovered
                                                // packets); do NOT force an IDR here — Moonlight sends
                                                // explicit IdrFrameRequest / InvalidateRefFrames on
                                                // unrecoverable frame loss.
                                                metrics.record_client_loss(packets_lost as u64);
                                            }
                                            ControlMessage::Input(input_ev) => {
                                                match input_ev {
                                                    InputEvent::GamepadConnected { controller_index } => {
                                                        let _ = input_sink.on_gamepad_connected(controller_index);
                                                    }
                                                    InputEvent::GamepadDisconnected { controller_index } => {
                                                        let _ = input_sink.on_gamepad_disconnected(controller_index);
                                                    }
                                                    InputEvent::GamepadState(pad) => {
                                                        metrics.record_gamepad_event();
                                                        let _ = input_sink.update_gamepad(&pad);
                                                    }
                                                    InputEvent::Keyboard(kb) => {
                                                        let _ = input_sink.on_keyboard(kb);
                                                    }
                                                    InputEvent::Mouse(m) => {
                                                        let _ = input_sink.on_mouse(m);
                                                    }
                                                }
                                            }
                                            ControlMessage::Unknown { .. } => {}
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // Guarantee neutral state on every exit path
            codec.reset_gamepads();
            let _ = input_sink.reset_all();
        })
    };

    Ok(RunningPipeline {
        generation,
        session_id: session.session_id,
        stop_tx,
        cancel_flag,
        video_thread,
        audio_thread,
        handles: vec![video_sender, audio_task, control_task],
        input_sink,
        idr_requested,
        pending_bitrate_kbps,
    })
}
