//! Async TCP RTSP 1.0 server handling Moonlight `OPTIONS`, `DESCRIBE`, `SETUP`,
//! `ANNOUNCE`, `PLAY`, and `TEARDOWN`.

use std::sync::Arc;
use std::time::Duration;

use gamestream_protocol::rtsp::{
    build_describe_sdp, parse_announce_sdp, HostRtspCapabilities, RtspMethod, RtspRequest,
    RtspResponse, SetupTrack,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::ServerState;

pub async fn run_rtsp_server(
    listener: TcpListener,
    state: Arc<ServerState>,
    mut shutdown: watch::Receiver<bool>,
) {
    info!(addr = %listener.local_addr().unwrap(), "RTSP server listening");
    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, peer)) => {
                        let st = state.clone();
                        tokio::spawn(async move {
                            if let Err(e) = handle_rtsp_connection(stream, st).await {
                                debug!(%peer, error = %e, "RTSP connection closed");
                            }
                        });
                    }
                    Err(e) => warn!(error = %e, "RTSP accept error"),
                }
            }
        }
    }
}

async fn handle_rtsp_connection(
    mut stream: TcpStream,
    state: Arc<ServerState>,
) -> Result<(), String> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 2048];

    loop {
        while let Some((req, consumed)) =
            RtspRequest::parse(&buf).map_err(|e| format!("RTSP parse error: {e}"))?
        {
            buf.drain(..consumed);
            let resp = handle_rtsp_request(&req, &state).await;
            stream
                .write_all(&resp.to_bytes())
                .await
                .map_err(|e| format!("RTSP write error: {e}"))?;
            stream
                .flush()
                .await
                .map_err(|e| format!("RTSP flush: {e}"))?;

            if req.method == RtspMethod::Teardown {
                return Ok(());
            }
        }

        let n = tokio::time::timeout(Duration::from_secs(30), stream.read(&mut tmp))
            .await
            .map_err(|_| "RTSP idle timeout".to_string())?
            .map_err(|e| format!("RTSP read error: {e}"))?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

async fn handle_rtsp_request(req: &RtspRequest, state: &Arc<ServerState>) -> RtspResponse {
    let cseq = req.cseq();
    let caps = HostRtspCapabilities {
        max_width: 1920,
        max_height: 1080,
        max_fps: 60,
        max_bitrate_kbps: state.config.video.bitrate_kbps.max(20_000),
        hevc_supported: state.config.video.enable_h265,
        audio_enabled: state.config.audio.enabled,
        fec_percentage: state.config.video.fec_percentage,
        ..Default::default()
    };

    match req.method {
        RtspMethod::Options => RtspResponse::ok(cseq).with_header(
            "Public",
            "OPTIONS, DESCRIBE, SETUP, ANNOUNCE, PLAY, TEARDOWN",
        ),

        RtspMethod::Describe => {
            if state.sessions.lock().await.active().is_none() {
                return RtspResponse::error(454, "Session Not Found", cseq);
            }
            let sdp = build_describe_sdp(&caps);
            RtspResponse::ok(cseq).with_sdp_body(sdp)
        }

        RtspMethod::Setup => {
            let active = state.sessions.lock().await.active().cloned();
            let Some(session) = active else {
                return RtspResponse::error(454, "Session Not Found", cseq);
            };
            let track = match SetupTrack::from_uri(&req.uri) {
                Ok(t) => t,
                Err(e) => return RtspResponse::error(404, &e.to_string(), cseq),
            };

            let sess_hdr = format!("{};timeout=90", session.session_id);
            match track {
                SetupTrack::Video => RtspResponse::ok(cseq)
                    .with_header(
                        "Transport",
                        format!("server_port={}", state.actual_ports.video),
                    )
                    .with_header("Session", sess_hdr)
                    .with_header(
                        "X-SS-Ping-Payload",
                        hex::encode_upper(session.video_ping_payload),
                    ),
                SetupTrack::Audio => RtspResponse::ok(cseq)
                    .with_header(
                        "Transport",
                        format!("server_port={}", state.actual_ports.audio),
                    )
                    .with_header("Session", sess_hdr)
                    .with_header(
                        "X-SS-Ping-Payload",
                        hex::encode_upper(session.audio_ping_payload),
                    ),
                SetupTrack::Control => RtspResponse::ok(cseq)
                    .with_header(
                        "Transport",
                        format!("server_port={}", state.actual_ports.control),
                    )
                    .with_header("Session", sess_hdr)
                    .with_header(
                        "X-SS-Connect-Data",
                        session.control_connect_data.to_string(),
                    ),
            }
        }

        RtspMethod::Announce => {
            let sdp_str = match std::str::from_utf8(&req.body) {
                Ok(s) => s,
                Err(_) => return RtspResponse::error(400, "Invalid UTF-8 SDP", cseq),
            };
            let negotiated = match parse_announce_sdp(sdp_str, &caps) {
                Ok(n) => n,
                Err(e) => {
                    warn!(error = %e, "RTSP ANNOUNCE rejected");
                    return RtspResponse::error(415, "Unsupported Media Type", cseq);
                }
            };
            info!(
                width = negotiated.width,
                height = negotiated.height,
                fps = negotiated.fps,
                codec = ?negotiated.codec,
                bitrate_kbps = negotiated.bitrate_kbps,
                packet_size = negotiated.packet_size,
                fec = negotiated.fec_enabled,
                enc_flags = negotiated.encryption_flags,
                "RTSP ANNOUNCE negotiated"
            );
            match state.sessions.lock().await.set_negotiated(negotiated) {
                Ok(_) => RtspResponse::ok(cseq),
                Err(_) => RtspResponse::error(454, "Session Not Found", cseq),
            }
        }

        RtspMethod::Play => {
            let session = match state.sessions.lock().await.mark_streaming() {
                Ok(s) => s,
                Err(_) => return RtspResponse::error(454, "Session Not Found", cseq),
            };
            if let Err(e) = state.start_pipeline(session).await {
                warn!(error = %e, "failed to start streaming pipeline");
                state.metrics.record_session_error();
                return RtspResponse::error(500, "Pipeline Start Failed", cseq);
            }
            RtspResponse::ok(cseq)
        }

        RtspMethod::Teardown => {
            state.sessions.lock().await.terminate();
            state.stop_active_pipeline().await;
            info!("RTSP TEARDOWN terminated active session");
            RtspResponse::ok(cseq)
        }
    }
}
