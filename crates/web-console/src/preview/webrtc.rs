//! Low-latency Sans-IO WebRTC HDMI live preview server backed by `str0m` (pure-Rust DTLS/SRTP).
//!
//! Design goals for single-core ARMv7 RV1106 (256MB RAM):
//! - Zero idle CPU/RAM: UDP sockets and `str0m::Rtc` instances exist ONLY while a viewer is active.
//! - ICE-lite with dual-homed host candidates (LAN IP + Tailscale IP) so browsers connect directly
//!   on LAN or over Tailscale UDP without any external STUN/TURN server.
//! - Direct H.264 Annex-B -> RFC 6184 RTP (STAP-A + FU-A) + Opus RTP with 0ms `playout-delay`
//!   RTP header extension so mobile Safari / Android Chrome / Desktop bypass MSE buffering.
//! - RTCP PLI / FIR (`Event::KeyframeRequest`) immediately triggers a hardware IDR frame.
//! - Optional `control` DataChannel carries Switch gamepad input (`input`/`input_tap`/`input_reset`),
//!   audio mute toggle, and explicit `stop` commands.
//! - Guaranteed cleanup on ICE disconnect, handshake timeout (15s), explicit DELETE/POST stop,
//!   or server shutdown.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

use gamestream_server::ServerState;
use media_core::VideoCodec;
use serde::Serialize;
use str0m::change::SdpOffer;
use str0m::channel::ChannelId;
use str0m::format::{Codec, FormatParams};
use str0m::media::{Frequency, MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::rtp::{Extension, ExtensionMap};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcConfig};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot, watch, Mutex};
use tracing::{debug, info, warn};

use crate::input::{WebGamepadInput, WebInputController};
use crate::network::NetworkProvider;
use crate::preview::hub::{PreviewHub, RawPreviewPacket};

static INIT_CRYPTO: Once = Once::new();
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

fn ensure_str0m_crypto() {
    INIT_CRYPTO.call_once(|| {
        str0m::crypto::from_feature_flags().install_process_default();
    });
}

/// Response returned from `POST /api/v1/hdmi/preview/webrtc/offer`.
#[derive(Debug, Clone, Serialize)]
pub struct WebRtcOfferAnswer {
    pub session_id: String,
    pub sdp: String,
    #[serde(rename = "type")]
    pub sdp_type: &'static str,
    pub codec: &'static str,
    pub candidates: Vec<String>,
}

/// Manages active WebRTC preview sessions for clean explicit stop & shutdown.
pub struct WebRtcPreviewManager {
    server_state: Arc<ServerState>,
    preview: Arc<PreviewHub>,
    input: Arc<WebInputController>,
    network_provider: Arc<dyn NetworkProvider>,
    sessions: Arc<Mutex<HashMap<String, oneshot::Sender<()>>>>,
}

impl WebRtcPreviewManager {
    pub fn new(
        server_state: Arc<ServerState>,
        preview: Arc<PreviewHub>,
        input: Arc<WebInputController>,
        network_provider: Arc<dyn NetworkProvider>,
    ) -> Arc<Self> {
        Arc::new(Self {
            server_state,
            preview,
            input,
            network_provider,
            sessions: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Negotiate an SDP Offer and start a bounded low-latency WebRTC H.264 + Opus preview session.
    pub async fn accept_offer(
        self: &Arc<Self>,
        offer_sdp: &str,
        want_audio: bool,
        shutdown: watch::Receiver<bool>,
    ) -> Result<WebRtcOfferAnswer, WebRtcOfferError> {
        ensure_str0m_crypto();

        // If an active GameStream session is using H.265 (HEVC), signal immediate MSE fallback
        // without altering the live GameStream encoder!
        if self.server_state.has_active_pipeline().await {
            let status = self.preview.status().await;
            if status.active_codec.as_deref() == Some("h265") {
                return Err(WebRtcOfferError::CodecFallback(
                    "Active GameStream session uses H.265 (HEVC); falling back to MSE preview"
                        .into(),
                ));
            }
        }

        let offer = SdpOffer::from_sdp_string(offer_sdp)
            .map_err(|e| WebRtcOfferError::BadRequest(format!("Invalid SDP offer: {e}")))?;

        // Bind dedicated UDP sockets on LAN IP and (if active) Tailscale IP so both paths work
        // cleanly with exact source IPs and zero external STUN/TURN requirements.
        let sockets = self.bind_candidate_sockets().await?;
        if sockets.is_empty() {
            return Err(WebRtcOfferError::Internal(
                "Failed to bind any UDP candidate socket for WebRTC preview".into(),
            ));
        }

        let mut exts = ExtensionMap::standard();
        exts.set(5, Extension::PlayoutDelay);

        let now = Instant::now();
        let mut rtc_cfg = RtcConfig::new()
            .set_ice_lite(true)
            .set_extension_map(exts)
            .set_send_buffer_video(256)
            .clear_codecs()
            .enable_h264(true);
        // Advertise true stereo 48kHz Opus (`stereo=1;sprop-stereo=1`) so browsers don't downmix to mono voice mode.
        rtc_cfg.codec_config().add_config(
            Pt::new_with_value(111),
            None,
            Codec::Opus,
            Frequency::FORTY_EIGHT_KHZ,
            Some(2),
            FormatParams {
                min_p_time: Some(5),
                stereo: Some(true),
                sprop_stereo: Some(true),
                use_inband_fec: Some(true),
                ..Default::default()
            },
        );
        let mut rtc = rtc_cfg.build(now);

        let mut candidate_strs = Vec::with_capacity(sockets.len());
        for (_, addr) in &sockets {
            match Candidate::host(*addr, "udp") {
                Ok(cand) => {
                    candidate_strs.push(addr.to_string());
                    rtc.add_local_candidate(cand);
                }
                Err(e) => {
                    warn!(%addr, error = %e, "skipping WebRTC local host candidate");
                }
            }
        }

        let answer = rtc
            .sdp_api()
            .accept_offer(offer)
            .map_err(|e| WebRtcOfferError::BadRequest(format!("SDP negotiation failed: {e}")))?;
        let answer_sdp = answer.to_sdp_string();

        // Subscribe to PreviewHub (starts standalone H.264 capture on demand if GameStream is idle)
        let (viewer_id, raw_rx) = self
            .preview
            .subscribe_webrtc(want_audio)
            .await
            .map_err(WebRtcOfferError::Unavailable)?;

        let session_id = uuid::Uuid::new_v4().to_string();
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        self.sessions
            .lock()
            .await
            .insert(session_id.clone(), stop_tx);

        let mgr = Arc::clone(self);
        let sid_bg = session_id.clone();
        tokio::spawn(async move {
            run_webrtc_session(
                sid_bg.clone(),
                viewer_id,
                rtc,
                sockets,
                raw_rx,
                mgr.preview.clone(),
                mgr.input.clone(),
                stop_rx,
                shutdown,
            )
            .await;
            mgr.sessions.lock().await.remove(&sid_bg);
        });

        info!(
            session_id = %session_id,
            viewer_id,
            candidates = ?candidate_strs,
            want_audio,
            "WebRTC HDMI preview session created"
        );

        Ok(WebRtcOfferAnswer {
            session_id,
            sdp: answer_sdp,
            sdp_type: "answer",
            codec: "h264",
            candidates: candidate_strs,
        })
    }

    /// Explicitly stop an active WebRTC preview session by ID (called on page leave / tab close).
    pub async fn stop_session(&self, session_id: &str) -> bool {
        let tx = self.sessions.lock().await.remove(session_id);
        if let Some(tx) = tx {
            let _ = tx.send(());
            true
        } else {
            false
        }
    }

    async fn bind_candidate_sockets(
        &self,
    ) -> Result<Vec<(Arc<UdpSocket>, SocketAddr)>, WebRtcOfferError> {
        let mut candidate_ips: Vec<IpAddr> = Vec::with_capacity(3);
        let lan_ip = IpAddr::V4(self.server_state.advertise_ip);
        if !lan_ip.is_unspecified() {
            candidate_ips.push(lan_ip);
        }

        let provider = self.network_provider.clone();
        if let Ok(ts_ips) = tokio::task::spawn_blocking(move || {
            let st = provider.status();
            if st.running {
                st.virtual_ips
            } else {
                Vec::new()
            }
        })
        .await
        {
            for raw in ts_ips {
                if let Ok(ip) = raw.parse::<IpAddr>() {
                    if ip.is_ipv4() && !ip.is_unspecified() && !candidate_ips.contains(&ip) {
                        candidate_ips.push(ip);
                    }
                }
            }
        }

        let mut bound = Vec::with_capacity(candidate_ips.len());
        for ip in candidate_ips {
            match UdpSocket::bind(SocketAddr::new(ip, 0)).await {
                Ok(sock) => {
                    if let Ok(local) = sock.local_addr() {
                        bound.push((Arc::new(sock), local));
                    }
                }
                Err(e) => {
                    debug!(%ip, error = %e, "could not bind specific candidate IP for WebRTC");
                }
            }
        }

        if bound.is_empty() {
            // Fallback for synthetic/test environments where advertise_ip isn't locally bound
            let sock = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
                .await
                .map_err(|e| {
                    WebRtcOfferError::Internal(format!("UDP fallback bind failed: {e}"))
                })?;
            let local = sock
                .local_addr()
                .map_err(|e| WebRtcOfferError::Internal(format!("UDP local_addr failed: {e}")))?;
            bound.push((Arc::new(sock), local));
        }
        Ok(bound)
    }
}

#[derive(Debug)]
pub enum WebRtcOfferError {
    BadRequest(String),
    CodecFallback(String),
    Unavailable(String),
    Internal(String),
}

#[allow(clippy::too_many_arguments)]
async fn run_webrtc_session(
    session_id: String,
    viewer_id: u64,
    mut rtc: Rtc,
    sockets: Vec<(Arc<UdpSocket>, SocketAddr)>,
    mut raw_rx: mpsc::Receiver<RawPreviewPacket>,
    preview: Arc<PreviewHub>,
    input: Arc<WebInputController>,
    mut stop_rx: oneshot::Receiver<()>,
    mut shutdown: watch::Receiver<bool>,
) {
    struct CleanupGuard {
        preview: Arc<PreviewHub>,
        input: Arc<WebInputController>,
        viewer_id: u64,
        cleaned_up: bool,
    }
    impl Drop for CleanupGuard {
        fn drop(&mut self) {
            if !self.cleaned_up {
                self.input.release_for_viewer_sync(self.viewer_id);
                self.preview.unsubscribe(self.viewer_id);
            }
        }
    }
    let mut guard = CleanupGuard {
        preview: preview.clone(),
        input: input.clone(),
        viewer_id,
        cleaned_up: false,
    };

    // Merge incoming UDP datagrams from all bound candidate sockets into one cancel-safe channel.
    let (udp_tx, mut udp_rx) = mpsc::channel::<(SocketAddr, SocketAddr, Vec<u8>)>(64);
    let mut udp_tasks = Vec::with_capacity(sockets.len());
    for (sock, local_addr) in &sockets {
        let s = sock.clone();
        let tx = udp_tx.clone();
        let dst = *local_addr;
        udp_tasks.push(tokio::spawn(async move {
            let mut buf = vec![0u8; 2048];
            while let Ok((n, src)) = s.recv_from(&mut buf).await {
                if tx.send((src, dst, buf[..n].to_vec())).await.is_err() {
                    break;
                }
            }
        }));
    }
    drop(udp_tx);

    let mut video_mid: Option<Mid> = None;
    let mut video_pt: Option<Pt> = None;
    let mut audio_mid: Option<Mid> = None;
    let mut audio_pt: Option<Pt> = None;
    let mut control_ch: Option<ChannelId> = None;
    let mut dtls_connected = false;
    let mut awaiting_first_keyframe = true;
    let mut video_pts_base_us: Option<u64> = None;
    let mut last_video_ts_90k: u64 = 0;
    let mut audio_ts_48k: u64 = 0;
    let mut last_input_seq: u64 = 0;
    let handshake_deadline = tokio::time::Instant::now() + HANDSHAKE_TIMEOUT;

    // Periodic 2s runtime diagnostics (only active while a viewer is connected)
    let mut stats_window_start = Instant::now();
    let mut stat_frames_in: u32 = 0;
    let mut stat_frames_ok: u32 = 0;
    let mut stat_write_err: u32 = 0;
    let mut stat_tx_pkts: u32 = 0;
    let mut stat_tx_bytes: u64 = 0;
    let mut stat_eagain: u32 = 0;
    let mut stat_pli: u32 = 0;
    let mut stat_idr_sent: u32 = 0;
    let mut stat_input_ev: u32 = 0;

    let mut should_exit = false;

    while !should_exit {
        // 1. Drain all str0m outputs (Transmit packets & Events) until a FUTURE Timeout.
        // CRITICAL: NullPacer sets `needs_timeout_before_next_poll` after EVERY single RTP packet
        // and returns `Output::Timeout(past_time)`. Feeding `Input::Timeout(now)` immediately when
        // `t <= now` flushes an entire video frame's RTP packets back-to-back in <0.5ms instead of
        // yielding to Tokio's OS timer tick (~4-10ms on RV1106) for every 1200-byte packet!
        let mut immediate_ticks: u32 = 0;
        let next_timeout = loop {
            match rtc.poll_output() {
                Ok(Output::Timeout(t)) => {
                    let now = Instant::now();
                    if t <= now && immediate_ticks < 256 {
                        immediate_ticks += 1;
                        if let Err(e) = rtc.handle_input(Input::Timeout(now)) {
                            warn!(session_id = %session_id, error = %e, "WebRTC immediate timeout error");
                            should_exit = true;
                            break now;
                        }
                        continue;
                    }
                    break t;
                }
                Ok(Output::Transmit(tx_pkt)) => {
                    stat_tx_pkts = stat_tx_pkts.saturating_add(1);
                    stat_tx_bytes = stat_tx_bytes.saturating_add(tx_pkt.contents.len() as u64);
                    let sock = sockets
                        .iter()
                        .find(|(_, addr)| *addr == tx_pkt.source)
                        .or_else(|| sockets.first());
                    if let Some((s, _)) = sock {
                        if let Err(e) = s.try_send_to(&tx_pkt.contents, tx_pkt.destination) {
                            if e.kind() == std::io::ErrorKind::WouldBlock {
                                stat_eagain = stat_eagain.saturating_add(1);
                                let _ = s.send_to(&tx_pkt.contents, tx_pkt.destination).await;
                            }
                        }
                    }
                }
                Ok(Output::Event(ev)) => match ev {
                    Event::MediaAdded(m) => {
                        if m.kind == MediaKind::Video && video_mid.is_none() {
                            video_mid = Some(m.mid);
                            if let Some(writer) = rtc.writer(m.mid) {
                                video_pt = writer
                                    .payload_params()
                                    .find(|p| p.spec().codec == Codec::H264)
                                    .map(|p| p.pt());
                            }
                            info!(
                                session_id = %session_id,
                                mid = ?m.mid,
                                pt = ?video_pt,
                                "WebRTC video track negotiated"
                            );
                        } else if m.kind == MediaKind::Audio && audio_mid.is_none() {
                            audio_mid = Some(m.mid);
                            if let Some(writer) = rtc.writer(m.mid) {
                                audio_pt = writer
                                    .payload_params()
                                    .find(|p| p.spec().codec == Codec::Opus)
                                    .map(|p| p.pt());
                            }
                            debug!(
                                session_id = %session_id,
                                mid = ?m.mid,
                                pt = ?audio_pt,
                                "WebRTC audio track negotiated"
                            );
                        }
                    }
                    Event::Connected => {
                        info!(session_id = %session_id, "WebRTC ICE+DTLS connected; requesting hardware IDR");
                        dtls_connected = true;
                        awaiting_first_keyframe = true;
                        preview.request_idr().await;
                    }
                    Event::IceConnectionStateChange(state) => {
                        info!(session_id = %session_id, ?state, "WebRTC ICE state changed");
                        if matches!(state, IceConnectionState::Disconnected) {
                            should_exit = true;
                            break Instant::now();
                        }
                    }
                    Event::Closed => {
                        should_exit = true;
                        break Instant::now();
                    }
                    Event::KeyframeRequest(_) => {
                        stat_pli = stat_pli.saturating_add(1);
                        debug!(session_id = %session_id, "WebRTC RTCP PLI/FIR received; requesting hardware IDR");
                        preview.request_idr().await;
                    }
                    Event::ChannelOpen(cid, label) => {
                        info!(session_id = %session_id, %label, "WebRTC DataChannel opened");
                        if label == "control" || control_ch.is_none() {
                            control_ch = Some(cid);
                            let st = preview.status().await;
                            let msg = serde_json::json!({
                                "type": "status",
                                "hdmi": st,
                            })
                            .to_string();
                            if let Some(mut ch) = rtc.channel(cid) {
                                let _ = ch.write(false, msg.as_bytes());
                            }
                        }
                    }
                    Event::ChannelData(cd) => {
                        if let Ok(txt) = std::str::from_utf8(&cd.data) {
                            if let Ok(cmd) = serde_json::from_str::<serde_json::Value>(txt) {
                                if cmd.get("stop").and_then(|v| v.as_bool()).unwrap_or(false) {
                                    should_exit = true;
                                    break Instant::now();
                                }
                                if let Some(audio_on) = cmd.get("audio").and_then(|v| v.as_bool()) {
                                    preview.set_viewer_audio(viewer_id, audio_on);
                                }
                                if let Some(input_val) = cmd.get("input") {
                                    let seq_opt = cmd.get("seq").and_then(|v| v.as_u64());
                                    if let Some(seq) = seq_opt {
                                        if seq <= last_input_seq {
                                            continue;
                                        }
                                        last_input_seq = seq;
                                    }
                                    stat_input_ev = stat_input_ev.saturating_add(1);
                                    match serde_json::from_value::<WebGamepadInput>(
                                        input_val.clone(),
                                    ) {
                                        Ok(parsed) => {
                                            debug!(
                                                session_id = %session_id,
                                                seq = ?seq_opt,
                                                buttons = ?parsed.buttons,
                                                lx = parsed.lx,
                                                ly = parsed.ly,
                                                rx = parsed.rx,
                                                ry = parsed.ry,
                                                "WebRTC gamepad input"
                                            );
                                            if let Err(err) =
                                                input.apply_ws_state(viewer_id, &parsed).await
                                            {
                                                if let Some(cid) = control_ch {
                                                    if let Some(mut ch) = rtc.channel(cid) {
                                                        let msg = serde_json::json!({
                                                            "type": "input_error",
                                                            "message": err,
                                                        })
                                                        .to_string();
                                                        let _ = ch.write(false, msg.as_bytes());
                                                    }
                                                }
                                            }
                                        }
                                        Err(e) => {
                                            debug!(error = %e, "invalid WebRTC input JSON");
                                        }
                                    }
                                } else if let Some(tap_btn) =
                                    cmd.get("input_tap").and_then(|v| v.as_str())
                                {
                                    stat_input_ev = stat_input_ev.saturating_add(1);
                                    let duration_ms = cmd
                                        .get("duration_ms")
                                        .and_then(|v| v.as_u64())
                                        .unwrap_or(90);
                                    let input_ctrl = input.clone();
                                    let btn_owned = tap_btn.to_string();
                                    tokio::spawn(async move {
                                        let _ =
                                            input_ctrl.tap_button(&btn_owned, duration_ms).await;
                                    });
                                } else if cmd
                                    .get("input_reset")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false)
                                {
                                    input.release_for_viewer(viewer_id).await;
                                }
                            }
                        }
                    }
                    Event::ChannelClose(cid) if control_ch == Some(cid) => {
                        control_ch = None;
                    }
                    _ => {}
                },
                Err(e) => {
                    warn!(session_id = %session_id, error = %e, "WebRTC poll_output error");
                    should_exit = true;
                    break Instant::now();
                }
            }
        };

        if should_exit {
            break;
        }

        let now = Instant::now();
        let wait_dur = next_timeout.saturating_duration_since(now);
        let timer = tokio::time::sleep(wait_dur);
        tokio::pin!(timer);

        let hs_sleep = async {
            if !dtls_connected {
                tokio::time::sleep_until(handshake_deadline).await;
            } else {
                std::future::pending::<()>().await;
            }
        };

        tokio::select! {
            biased;
            _ = &mut stop_rx => {
                info!(session_id = %session_id, "WebRTC preview stopped explicitly");
                break;
            }
            _ = shutdown.changed() => {
                break;
            }
            _ = hs_sleep => {
                warn!(session_id = %session_id, "WebRTC ICE handshake timed out after 15s; releasing preview");
                break;
            }
            udp_pkt = udp_rx.recv() => {
                let Some((source, destination, data)) = udp_pkt else { break; };
                if let Ok(contents) = data.as_slice().try_into() {
                    let recv = Receive {
                        proto: Protocol::Udp,
                        source,
                        destination,
                        contents,
                    };
                    if let Err(e) = rtc.handle_input(Input::Receive(Instant::now(), recv)) {
                        debug!(session_id = %session_id, error = %e, "WebRTC handle_input error");
                    }
                }
            }
            _ = &mut timer => {
                if let Err(e) = rtc.handle_input(Input::Timeout(Instant::now())) {
                    warn!(session_id = %session_id, error = %e, "WebRTC timeout handling error");
                    break;
                }
            }
            maybe_media = raw_rx.recv() => {
                let Some(media) = maybe_media else { break; };
                match media {
                    RawPreviewPacket::Video {
                        codec,
                        fps,
                        is_keyframe,
                        capture_pts_us,
                        annex_b,
                        ..
                    } => {
                        if codec != VideoCodec::H264 {
                            // Live GameStream switched to HEVC while WebRTC viewer was open -> tell client to fallback to MSE
                            if let Some(cid) = control_ch {
                                if let Some(mut ch) = rtc.channel(cid) {
                                    let msg = serde_json::json!({
                                        "type": "fallback_mse",
                                        "message": "Active stream switched to H.265 (HEVC); switching preview to MSE",
                                    }).to_string();
                                    let _ = ch.write(false, msg.as_bytes());
                                }
                            }
                            continue;
                        }
                        if !dtls_connected {
                            continue;
                        }
                        stat_frames_in = stat_frames_in.saturating_add(1);
                        if awaiting_first_keyframe {
                            if !is_keyframe {
                                continue;
                            }
                            awaiting_first_keyframe = false;
                        }
                        if is_keyframe {
                            stat_idr_sent = stat_idr_sent.saturating_add(1);
                        }
                        if let (Some(mid), Some(pt)) = (video_mid, video_pt) {
                            if let Some(writer) = rtc.writer(mid) {
                                let step_90k = (90_000u64 / fps.clamp(1, 120) as u64).max(1);
                                let ts_90k = if capture_pts_us > 0 {
                                    let base = *video_pts_base_us.get_or_insert(capture_pts_us);
                                    let rel_us = capture_pts_us.saturating_sub(base);
                                    let candidate = (rel_us.saturating_mul(90)) / 1000;
                                    if candidate <= last_video_ts_90k && last_video_ts_90k > 0 {
                                        last_video_ts_90k.saturating_add(step_90k)
                                    } else {
                                        candidate
                                    }
                                } else {
                                    last_video_ts_90k.saturating_add(step_90k)
                                };
                                last_video_ts_90k = ts_90k;
                                match writer
                                    .playout_delay(MediaTime::ZERO, MediaTime::ZERO)
                                    .write(
                                        pt,
                                        Instant::now(),
                                        MediaTime::from_90khz(ts_90k),
                                        annex_b.to_vec(),
                                    ) {
                                    Ok(()) => {
                                        stat_frames_ok = stat_frames_ok.saturating_add(1);
                                    }
                                    Err(e) => {
                                        stat_write_err = stat_write_err.saturating_add(1);
                                        if stat_write_err <= 3 {
                                            warn!(session_id = %session_id, error = %e, "WebRTC video writer.write failed");
                                        }
                                    }
                                }
                            }
                        }
                        let elapsed = stats_window_start.elapsed();
                        if elapsed >= Duration::from_secs(2) {
                            let secs = elapsed.as_secs_f64().max(0.001);
                            let tx_kbps = (stat_tx_bytes as f64 * 8.0) / secs / 1000.0;
                            let hub_drop = preview.status().await.preview_dropped_frames;
                            info!(
                                session_id = %session_id,
                                fps_in = format!("{:.1}", stat_frames_in as f64 / secs),
                                fps_ok = format!("{:.1}", stat_frames_ok as f64 / secs),
                                idr = stat_idr_sent,
                                write_err = stat_write_err,
                                tx_pkts = stat_tx_pkts,
                                tx_kbps = format!("{:.0}", tx_kbps),
                                eagain = stat_eagain,
                                pli = stat_pli,
                                hub_drop,
                                input_ev = stat_input_ev,
                                "WebRTC preview stats (2s)"
                            );
                            stats_window_start = Instant::now();
                            stat_frames_in = 0;
                            stat_frames_ok = 0;
                            stat_write_err = 0;
                            stat_tx_pkts = 0;
                            stat_tx_bytes = 0;
                            stat_eagain = 0;
                            stat_pli = 0;
                            stat_idr_sent = 0;
                            stat_input_ev = 0;
                        }
                    }
                    RawPreviewPacket::Audio {
                        opus,
                        frame_duration_ms,
                        ..
                    } => {
                        if !dtls_connected {
                            continue;
                        }
                        if let (Some(mid), Some(pt)) = (audio_mid, audio_pt) {
                            if let Some(writer) = rtc.writer(mid) {
                                let samples = (frame_duration_ms.max(5) as u64) * 48;
                                let mtime = MediaTime::new(audio_ts_48k, Frequency::FORTY_EIGHT_KHZ);
                                audio_ts_48k = audio_ts_48k.saturating_add(samples);
                                let _ = writer.write(pt, Instant::now(), mtime, opus.to_vec());
                            }
                        }
                    }
                    RawPreviewPacket::StatusNotice(msg) => {
                        if let Some(cid) = control_ch {
                            if let Some(mut ch) = rtc.channel(cid) {
                                let text = serde_json::json!({
                                    "type": "notice",
                                    "message": msg,
                                    "hdmi": preview.status().await,
                                })
                                .to_string();
                                let _ = ch.write(false, text.as_bytes());
                            }
                        }
                    }
                }
            }
        }
    }

    for t in udp_tasks {
        t.abort();
    }
    rtc.disconnect();
    guard.cleaned_up = true;
    input.release_for_viewer(viewer_id).await;
    preview.unsubscribe_async(viewer_id).await;
    info!(session_id = %session_id, viewer_id, "WebRTC HDMI preview session closed");
}

#[cfg(test)]
mod tests {
    use super::*;
    use str0m::media::Direction;

    #[test]
    fn str0m_ice_lite_negotiates_h264_and_opus_offer() {
        ensure_str0m_crypto();
        let now = Instant::now();

        // Simulate browser client creating an Offer with recvonly video/audio + control DataChannel
        let mut client = RtcConfig::new()
            .clear_codecs()
            .enable_h264(true)
            .enable_opus(true, false)
            .build(now);
        client.add_local_candidate(
            Candidate::host("127.0.0.1:41000".parse().unwrap(), "udp").unwrap(),
        );
        let mut change = client.sdp_api();
        change.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        change.add_media(MediaKind::Audio, Direction::RecvOnly, None, None, None);
        let _dc = change.add_channel("control".into());
        let (offer, _pending) = change.apply().expect("client offer");
        let offer_sdp = offer.to_sdp_string();

        // Simulate PicoKVM ICE-lite server accepting the browser Offer
        let mut exts = ExtensionMap::standard();
        exts.set(5, Extension::PlayoutDelay);
        let mut server = RtcConfig::new()
            .set_ice_lite(true)
            .set_extension_map(exts)
            .clear_codecs()
            .enable_h264(true)
            .enable_opus(true, false)
            .build(now);
        server.add_local_candidate(
            Candidate::host("127.0.0.1:41001".parse().unwrap(), "udp").unwrap(),
        );
        let parsed = SdpOffer::from_sdp_string(&offer_sdp).expect("parse offer");
        let answer = server.sdp_api().accept_offer(parsed).expect("accept offer");
        let answer_sdp = answer.to_sdp_string();

        assert!(answer_sdp.contains("a=ice-lite"));
        assert!(answer_sdp.contains("H264/90000"));
        assert!(answer_sdp.contains("opus/48000"));
        assert!(answer_sdp.contains("127.0.0.1 41001"));
    }

    #[test]
    fn str0m_ice_lite_loopback_handshake_delivers_h264_and_datachannel() {
        ensure_str0m_crypto();
        let mut now = Instant::now();
        let client_addr: SocketAddr = "127.0.0.1:41100".parse().unwrap();
        let server_addr: SocketAddr = "127.0.0.1:41101".parse().unwrap();

        let mut client = RtcConfig::new()
            .clear_codecs()
            .enable_h264(true)
            .enable_opus(true, false)
            .build(now);
        client.add_local_candidate(Candidate::host(client_addr, "udp").unwrap());

        let mut change = client.sdp_api();
        change.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
        change.add_media(MediaKind::Audio, Direction::RecvOnly, None, None, None);
        let client_dc_id = change.add_channel("control".into());
        let (offer, pending) = change.apply().expect("client offer");

        let mut exts = ExtensionMap::standard();
        exts.set(5, Extension::PlayoutDelay);
        let mut server = RtcConfig::new()
            .set_ice_lite(true)
            .set_extension_map(exts)
            .clear_codecs()
            .enable_h264(true)
            .enable_opus(true, false)
            .build(now);
        server.add_local_candidate(Candidate::host(server_addr, "udp").unwrap());

        let answer = server
            .sdp_api()
            .accept_offer(SdpOffer::from_sdp_string(&offer.to_sdp_string()).unwrap())
            .expect("server accept");
        client
            .sdp_api()
            .accept_answer(pending, answer)
            .expect("client accept");

        let mut server_connected = false;
        let mut server_video_mid = None;
        let mut server_video_pt = None;
        let mut server_dc_id = None;
        let mut sent_video = false;
        let mut client_got_video = false;
        let mut client_got_dc = false;

        // Synthetic H.264 Annex-B SPS + PPS + IDR
        let sample_h264: Vec<u8> = vec![
            0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xe0, 0x1e, 0x8d, 0x68, 0x05, 0x00, 0x5b, 0xa1,
            0x00, 0x00, 0x00, 0x01, 0x68, 0xce, 0x3c, 0x80, 0x00, 0x00, 0x00, 0x01, 0x65, 0x88,
            0x84, 0x00, 0x10, 0xff,
        ];

        for _ in 0..80 {
            let mut to_server = Vec::new();
            let mut to_client = Vec::new();

            loop {
                match client.poll_output().unwrap() {
                    Output::Timeout(_) => break,
                    Output::Transmit(tx) => to_server.push(tx),
                    Output::Event(ev) => match ev {
                        Event::MediaData(md) if md.network_time <= now + Duration::from_secs(1) => {
                            if !md.data.is_empty() {
                                client_got_video = true;
                            }
                        }
                        Event::ChannelData(cd)
                            if cd.id == client_dc_id && cd.data == b"{\"ok\":true}" =>
                        {
                            client_got_dc = true;
                        }
                        _ => {}
                    },
                }
            }

            loop {
                match server.poll_output().unwrap() {
                    Output::Timeout(_) => break,
                    Output::Transmit(tx) => to_client.push(tx),
                    Output::Event(ev) => match ev {
                        Event::Connected => server_connected = true,
                        Event::MediaAdded(m) if m.kind == MediaKind::Video => {
                            server_video_mid = Some(m.mid);
                            server_video_pt = server.writer(m.mid).and_then(|w| {
                                w.payload_params()
                                    .find(|p| p.spec().codec == Codec::H264)
                                    .map(|p| p.pt())
                            });
                        }
                        Event::ChannelOpen(cid, _) => {
                            server_dc_id = Some(cid);
                            if let Some(mut ch) = server.channel(cid) {
                                let _ = ch.write(false, b"{\"ok\":true}");
                            }
                        }
                        _ => {}
                    },
                }
            }

            for tx in to_server {
                let slice: &[u8] = &tx.contents;
                let recv = Receive {
                    proto: Protocol::Udp,
                    source: tx.source,
                    destination: tx.destination,
                    contents: slice.try_into().unwrap(),
                };
                server.handle_input(Input::Receive(now, recv)).unwrap();
            }
            for tx in to_client {
                let slice: &[u8] = &tx.contents;
                let recv = Receive {
                    proto: Protocol::Udp,
                    source: tx.source,
                    destination: tx.destination,
                    contents: slice.try_into().unwrap(),
                };
                client.handle_input(Input::Receive(now, recv)).unwrap();
            }

            if server_connected && !sent_video {
                if let (Some(mid), Some(pt)) = (server_video_mid, server_video_pt) {
                    server
                        .writer(mid)
                        .unwrap()
                        .playout_delay(MediaTime::ZERO, MediaTime::ZERO)
                        .write(pt, now, MediaTime::from_90khz(0), sample_h264.clone())
                        .unwrap();
                    sent_video = true;
                }
            }

            if client_got_video && client_got_dc && server_dc_id.is_some() {
                break;
            }

            now += Duration::from_millis(20);
            client.handle_input(Input::Timeout(now)).unwrap();
            server.handle_input(Input::Timeout(now)).unwrap();
        }

        assert!(server_connected, "expected ICE+DTLS Event::Connected");
        assert!(sent_video, "expected H.264 video write");
        assert!(
            client_got_video,
            "expected browser to receive H.264 MediaData"
        );
        assert!(
            client_got_dc,
            "expected browser to receive control DataChannel JSON"
        );
    }
}
