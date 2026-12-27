//! Async TCP and ENet-over-UDP RTSP 1.0 server handling Moonlight `OPTIONS`, `DESCRIBE`,
//! `SETUP`, `ANNOUNCE`, `PLAY`, and `TEARDOWN`.

use std::sync::Arc;
use std::time::Duration;

use gamestream_protocol::enet::{EnetEvent, EnetServer};
use gamestream_protocol::rtsp::{
    build_describe_sdp, parse_announce_sdp, RtspMethod, RtspRequest, RtspResponse, SetupTrack,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::watch;
use tracing::{debug, info, warn};

use crate::ServerState;

pub async fn run_rtsp_server(
    listener: TcpListener,
    state: Arc<ServerState>,
    mut shutdown: watch::Receiver<bool>,
) {
    info!(addr = %listener.local_addr().unwrap(), "RTSP TCP server listening");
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

/// ENet-over-UDP RTSP 1.0 server (used by modern Moonlight clients for GFE Gen 7 / 7.1.431.*).
pub async fn run_rtsp_enet_server(
    sock: Arc<UdpSocket>,
    state: Arc<ServerState>,
    mut shutdown: watch::Receiver<bool>,
) {
    info!(addr = %sock.local_addr().unwrap(), "RTSP ENet/UDP server listening");
    let mut enet = EnetServer::new(Duration::from_secs(15));
    let mut buf = [0u8; 4096];

    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            recv_res = sock.recv_from(&mut buf) => {
                match recv_res {
                    Ok((n, peer)) => {
                        match enet.handle_datagram(peer, &buf[..n]) {
                            Ok((replies, events)) => {
                                for (dst, pkt) in replies {
                                    let _ = sock.send_to(&pkt, dst).await;
                                }
                                for ev in events {
                                    match ev {
                                        EnetEvent::Connected { addr, .. } => {
                                            debug!(%addr, "RTSP ENet peer connected");
                                        }
                                        EnetEvent::Packet { channel_id, payload } => {
                                            match RtspRequest::parse(&payload) {
                                                Ok(Some((req, _))) => {
                                                    info!(
                                                        method = ?req.method,
                                                        uri = %req.uri,
                                                        cseq = req.cseq(),
                                                        "RTSP (ENet) request"
                                                    );
                                                    let resp = handle_rtsp_request(&req, &state).await;
                                                    if let Some((dst, pkt)) =
                                                        enet.build_reliable_packet(channel_id, &resp.to_bytes())
                                                    {
                                                        let _ = sock.send_to(&pkt, dst).await;
                                                    }
                                                }
                                                Ok(None) => {
                                                    warn!(len = payload.len(), "incomplete RTSP message inside ENet packet");
                                                }
                                                Err(e) => {
                                                    warn!(error = %e, "invalid RTSP message inside ENet packet");
                                                }
                                            }
                                        }
                                        EnetEvent::Disconnected { .. } => {
                                            debug!("RTSP ENet peer disconnected");
                                        }
                                    }
                                }
                            }
                            Err(e) => {
                                debug!(%peer, error = %e, "RTSP ENet datagram ignored");
                            }
                        }
                    }
                    Err(e) => warn!(error = %e, "RTSP ENet UDP recv error"),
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
    let mut handled_any = false;

    loop {
        while let Some((req, consumed)) =
            RtspRequest::parse(&buf).map_err(|e| format!("RTSP parse error: {e}"))?
        {
            buf.drain(..consumed);
            handled_any = true;
            let close_after = req.method == RtspMethod::Teardown
                || req.header("x-gs-clientversion").is_some()
                || req
                    .header("connection")
                    .map(|v| v.eq_ignore_ascii_case("close"))
                    .unwrap_or(false);
            info!(
                method = ?req.method,
                uri = %req.uri,
                cseq = req.cseq(),
                close_after,
                "RTSP (TCP) request"
            );
            let resp = handle_rtsp_request(&req, &state).await;
            info!(
                method = ?req.method,
                cseq = req.cseq(),
                status = resp.status_code,
                "RTSP (TCP) response"
            );
            stream
                .write_all(&resp.to_bytes())
                .await
                .map_err(|e| format!("RTSP write error: {e}"))?;
            stream
                .flush()
                .await
                .map_err(|e| format!("RTSP flush: {e}"))?;

            // `moonlight-common-c` TCP RTSP opens a fresh TCP socket per request and reads
            // until EOF before parsing the response; closing immediately avoids error 60 timeout.
            if close_after {
                let _ = stream.shutdown().await;
                return Ok(());
            }
        }

        let idle_timeout = if handled_any {
            Duration::from_millis(500)
        } else {
            Duration::from_secs(10)
        };
        let n = match tokio::time::timeout(idle_timeout, stream.read(&mut tmp)).await {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => return Err(format!("RTSP read error: {e}")),
            Err(_) => {
                let _ = stream.shutdown().await;
                return Ok(());
            }
        };
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

async fn handle_rtsp_request(req: &RtspRequest, state: &Arc<ServerState>) -> RtspResponse {
    let cseq = req.cseq();
    let caps = state.effective_rtsp_capabilities();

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
            if state.is_shutting_down() {
                return RtspResponse::error(503, "Service Unavailable", cseq);
            }
            let session = match state.sessions.lock().await.mark_streaming() {
                Ok(s) => s,
                Err(_) => return RtspResponse::error(454, "Session Not Found", cseq),
            };
            let sid = session.session_id.clone();
            if let Err(e) = state.start_pipeline(session).await {
                warn!(error = %e, session_id = %sid, "failed to start streaming pipeline; rolling back only matching session");
                state.sessions.lock().await.terminate_if_session(&sid);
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
