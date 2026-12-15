//! Real-time streaming pipelines: Video UDP (RTP/FEC/GCM), Audio UDP (RTP/FEC/CBC),
//! and Control UDP (ENet + Control V2 + InputSink with guaranteed disconnect reset).

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use backend_test::NetworkFaultProfile;
use gamestream_protocol::audio_rtp::AudioPacketizer;
use gamestream_protocol::control::{ControlCodec, ControlMessage};
use gamestream_protocol::encryption_flags;
use gamestream_protocol::enet::{EnetEvent, EnetServer};
use gamestream_protocol::video_rtp::VideoPacketizer;
use input_core::{InputEvent, InputSink};
use media_core::audio::OPUS_SILENCE_FRAME_5MS_STEREO;
use media_core::{
    AnnexBParser, AudioConfig, AudioError, AudioPayload, AudioSource, BoundedFrameQueue,
    OpusEncoder, PassthroughOrSilenceOpusEncoder, PushOutcome, VideoConfig, VideoEncoder,
    VideoError, VideoPayload, VideoSource,
};
use tokio::net::UdpSocket;
use tokio::sync::{watch, Mutex, Notify};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use crate::metrics::RuntimeMetrics;
use crate::session::{ActiveSession, SessionManager};

/// Handle to a running streaming session's video/audio/control tasks.
pub struct RunningPipeline {
    stop_tx: watch::Sender<bool>,
    handles: Vec<JoinHandle<()>>,
    input_sink: Arc<dyn InputSink>,
}

impl Drop for RunningPipeline {
    fn drop(&mut self) {
        let _ = self.stop_tx.send(true);
        let _ = self.input_sink.reset_all();
    }
}

impl RunningPipeline {
    /// Stop all pipeline tasks and guarantee `InputSink::reset_all()` is executed.
    pub async fn stop(mut self) {
        let _ = self.stop_tx.send(true);
        for handle in self.handles.drain(..) {
            let _ = handle.await;
        }
        if let Err(e) = self.input_sink.reset_all() {
            warn!(error = %e, "InputSink::reset_all failed during pipeline stop");
        }
    }
}

/// Spawn video, audio, and control UDP tasks sharing a single monotonic A/V session clock.
#[allow(clippy::too_many_arguments)]
pub fn spawn_streaming_pipeline(
    session: ActiveSession,
    video_sock: Arc<UdpSocket>,
    audio_sock: Arc<UdpSocket>,
    control_sock: Arc<UdpSocket>,
    mut video_source: Box<dyn VideoSource>,
    mut video_encoder: Box<dyn VideoEncoder>,
    mut audio_source: Option<Box<dyn AudioSource>>,
    input_sink: Arc<dyn InputSink>,
    metrics: Arc<RuntimeMetrics>,
    sessions: Arc<Mutex<SessionManager>>,
    session_timeout: Duration,
    max_video_queue: usize,
    audio_fec_enabled: bool,
    fault_profile: NetworkFaultProfile,
) -> Result<RunningPipeline, String> {
    let negotiated = session.negotiated.clone().unwrap_or_default();

    let vcfg = VideoConfig {
        width: negotiated.width,
        height: negotiated.height,
        fps: negotiated.fps,
        bitrate_kbps: negotiated.bitrate_kbps,
        codec: negotiated.codec,
        intra_refresh: false,
    };
    video_source
        .configure(&vcfg)
        .map_err(|e| format!("video source configure: {e}"))?;
    video_encoder
        .configure(&vcfg)
        .map_err(|e| format!("video encoder configure: {e}"))?;

    let acfg = AudioConfig {
        frame_duration_ms: negotiated.audio_packet_duration_ms,
        ..Default::default()
    };
    if let Some(asrc) = audio_source.as_mut() {
        if let Err(e) = asrc.configure(&acfg) {
            warn!(error = %e, "audio source configure failed; falling back to silence");
            audio_source = None;
        }
    }

    let (stop_tx, stop_rx) = watch::channel(false);
    let session_clock = Instant::now();
    let idr_requested = Arc::new(AtomicBool::new(true));

    // Shared bounded video queue between capture/encode producer and UDP sender/pacer
    let video_queue = Arc::new(StdMutex::new(BoundedFrameQueue::new(
        max_video_queue.max(1),
    )));
    let video_notify = Arc::new(Notify::new());

    // 1. Video producer blocking task (reads VideoSource -> VideoEncoder -> BoundedFrameQueue)
    let prod_stop = stop_rx.clone();
    let prod_idr = idr_requested.clone();
    let prod_queue = video_queue.clone();
    let prod_notify = video_notify.clone();
    let prod_metrics = metrics.clone();
    let video_producer = tokio::task::spawn_blocking(move || {
        while !*prod_stop.borrow() {
            if prod_idr.swap(false, Ordering::AcqRel) {
                video_source.request_idr();
                video_encoder.request_idr();
            }

            let raw_frame = match video_source.next_frame() {
                Ok(f) => f,
                Err(VideoError::Disconnected) => {
                    warn!("video source disconnected; attempting recovery");
                    prod_metrics.record_session_error();
                    std::thread::sleep(Duration::from_millis(20));
                    if let Err(e) = video_source.recover() {
                        warn!(error = %e, "video source recovery failed");
                        std::thread::sleep(Duration::from_millis(50));
                    } else {
                        prod_idr.store(true, Ordering::Release);
                    }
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
    });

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
        let fps = negotiated.fps.max(1);
        let packet_size = negotiated.packet_size;
        let fec_enabled = negotiated.fec_enabled;
        let fec_pct = negotiated.fec_percentage;
        let min_fec = negotiated.min_required_fec_packets as usize;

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

                            // 90kHz RTP timestamp derived from shared monotonic session clock
                            let rtp_ts = ((session_clock.elapsed().as_micros() as u64 * 90) / 1000) as u32;
                            let host_latency_us = frame.capture_duration_us + frame.encode_duration_us;

                            let packets = match packetizer.packetize_frame(
                                &au.annex_b,
                                au.frame_type,
                                rtp_ts,
                                host_latency_us,
                            ) {
                                Ok(p) => p,
                                Err(e) => {
                                    warn!(error = %e, "video packetization failed");
                                    continue;
                                }
                            };
                            let pkt_fec_us = t_pkt.elapsed().as_micros() as u32;

                            // Burst pacing: avoid sub-millisecond OS sleeps (coarse timer ticks on
                            // embedded Linux CONFIG_HZ=100/250 or Windows 15.6ms would stall frames).
                            let t_send = Instant::now();
                            let frame_budget_us = 1_000_000u64 / fps as u64;
                            let burst_size = 8usize;
                            let num_bursts = packets.len().div_ceil(burst_size);
                            let burst_step = if num_bursts > 1 {
                                let us = frame_budget_us / 2 / num_bursts as u64;
                                if us >= 2_000 {
                                    Duration::from_micros(us)
                                } else {
                                    Duration::ZERO
                                }
                            } else {
                                Duration::ZERO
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
                                if !burst_step.is_zero() && (pkt_i + 1) % burst_size == 0 {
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

    // 3. Audio UDP sender + ping listener task
    let audio_task = {
        let mut stop = stop_rx.clone();
        let metrics = metrics.clone();
        let ping_payload = session.audio_ping_payload;
        let audio_enc = if (negotiated.encryption_flags & encryption_flags::AUDIO) != 0 {
            Some((session.rikey, session.rikeyid))
        } else {
            None
        };
        let frame_ms = negotiated.audio_packet_duration_ms.max(5);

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

            loop {
                tokio::select! {
                    _ = stop.changed() => break,
                    _ = watchdog.tick() => {
                        if enet.check_timeout() {
                            warn!("control ENet peer timed out; resetting gamepad and terminating session");
                            codec.reset_gamepads();
                            let _ = input_sink.reset_all();
                            metrics.record_session_error();
                            sessions.lock().await.terminate();
                            let _ = stop_all.send(true);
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
                                debug!(%peer, error = %e, "ignoring malformed ENet datagram");
                                continue;
                            }
                        };
                        for (dst, pkt) in replies {
                            let _ = control_sock.send_to(&pkt, dst).await;
                        }

                        for ev in events {
                            match ev {
                                EnetEvent::Connected { addr, connect_data, .. } => {
                                    info!(%addr, connect_data, "control ENet peer connected");
                                    sessions.lock().await.touch();
                                }
                                EnetEvent::Disconnected { reason } => {
                                    info!(reason, "control ENet peer disconnected; resetting gamepad");
                                    codec.reset_gamepads();
                                    let _ = input_sink.reset_all();
                                    sessions.lock().await.terminate();
                                    let _ = stop_all.send(true);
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
                                                metrics.record_client_loss(packets_lost as u64);
                                                if packets_lost > 0 {
                                                    idr.store(true, Ordering::Release);
                                                }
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
        stop_tx,
        handles: vec![video_producer, video_sender, audio_task, control_task],
        input_sink,
    })
}
