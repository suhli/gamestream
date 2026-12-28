//! Lightweight HTTP/HTTPS (mTLS) `nvhttp` server and reserved Management HTTP API.
//!
//! Built directly over `tokio::net::TcpListener`, `tokio_rustls::TlsAcceptor`, and `httparse`
//! to keep RAM footprint minimal on 256MB embedded Linux targets and give direct access to
//! mTLS peer certificates.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gamestream_protocol::codec_support;
use gamestream_protocol::pairing::PairStepResult;
use gamestream_protocol::xml::{
    applist_xml, cancel_xml, error_xml, launch_xml, pair_xml, resume_xml, unpair_xml, ServerInfo,
    HDMI_BOX_ART_PNG,
};
use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{watch, Mutex, Notify};
use tokio_rustls::TlsAcceptor;
use tracing::{debug, info, warn};

use crate::ServerState;

/// Non-sensitive metadata about a Moonlight client currently awaiting PIN entry.
#[derive(Debug, Clone, Serialize)]
pub struct PendingPinRequestInfo {
    pub unique_id: String,
    pub device_name: String,
    pub client_ip: Option<String>,
    pub requested_at_unix: u64,
    pub timeout_secs: u64,
    pub remaining_secs: u64,
}

struct ActivePinWait {
    unique_id: String,
    device_name: String,
    client_ip: Option<String>,
    requested_at_unix: u64,
    started_at: Instant,
    timeout: Duration,
    cancelled: bool,
}

/// Coordinates interactive PIN submission during Pairing Phase 1 (`getservercert`).
#[derive(Default)]
pub struct PinBroker {
    pending_pin: Mutex<Option<String>>,
    active_wait: Mutex<Option<ActivePinWait>>,
    notify: Notify,
}

impl PinBroker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Submit a 4-digit PIN (called by CLI stdin, Management HTTP API, or Web Console).
    pub async fn submit_pin(&self, pin: String) {
        *self.pending_pin.lock().await = Some(pin);
        self.notify.notify_waiters();
    }

    /// Cancel an active pending PIN request (returns true if a request was waiting).
    pub async fn cancel_pending(&self) -> bool {
        let mut guard = self.active_wait.lock().await;
        if let Some(wait) = guard.as_mut() {
            wait.cancelled = true;
            self.notify.notify_waiters();
            true
        } else {
            false
        }
    }

    /// Inspect any client currently waiting for PIN entry (never contains any PIN value).
    pub async fn pending_request(&self) -> Option<PendingPinRequestInfo> {
        let guard = self.active_wait.lock().await;
        let w = guard.as_ref()?;
        if w.cancelled {
            return None;
        }
        let elapsed = w.started_at.elapsed();
        if elapsed >= w.timeout {
            return None;
        }
        Some(PendingPinRequestInfo {
            unique_id: w.unique_id.clone(),
            device_name: w.device_name.clone(),
            client_ip: w.client_ip.clone(),
            requested_at_unix: w.requested_at_unix,
            timeout_secs: w.timeout.as_secs(),
            remaining_secs: w.timeout.saturating_sub(elapsed).as_secs(),
        })
    }

    /// Wait up to `timeout` for a PIN submission (or immediately consume a pre-submitted PIN).
    pub async fn wait_for_pin(&self, timeout: Duration) -> Option<String> {
        self.wait_for_pin_for("unknown", "moonlight", None, timeout)
            .await
    }

    /// Wait up to `timeout` for a PIN submission while exposing non-sensitive requester info.
    pub async fn wait_for_pin_for(
        &self,
        unique_id: &str,
        device_name: &str,
        client_ip: Option<String>,
        timeout: Duration,
    ) -> Option<String> {
        // Consume pre-submitted PIN immediately if present.
        if let Some(pin) = self.pending_pin.lock().await.take() {
            return Some(pin);
        }
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        *self.active_wait.lock().await = Some(ActivePinWait {
            unique_id: unique_id.to_string(),
            device_name: device_name.to_string(),
            client_ip,
            requested_at_unix: now_unix,
            started_at: Instant::now(),
            timeout,
            cancelled: false,
        });

        let deadline = tokio::time::Instant::now() + timeout;
        let result = loop {
            if let Some(pin) = self.pending_pin.lock().await.take() {
                break Some(pin);
            }
            if self
                .active_wait
                .lock()
                .await
                .as_ref()
                .is_some_and(|w| w.cancelled)
            {
                break None;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                break None;
            }
            if tokio::time::timeout(remaining, self.notify.notified())
                .await
                .is_err()
            {
                break None;
            }
        };

        *self.active_wait.lock().await = None;
        result
    }
}

struct HttpRequest {
    method: String,
    path: String,
    query: HashMap<String, String>,
    host: Option<String>,
    body: Vec<u8>,
}

struct HttpResponse {
    status: u16,
    reason: &'static str,
    content_type: &'static str,
    body: Vec<u8>,
}

impl HttpResponse {
    fn xml(body: String) -> Self {
        Self {
            status: 200,
            reason: "OK",
            content_type: "application/xml; charset=utf-8",
            body: body.into_bytes(),
        }
    }

    fn json(status: u16, reason: &'static str, body: String) -> Self {
        Self {
            status,
            reason,
            content_type: "application/json; charset=utf-8",
            body: body.into_bytes(),
        }
    }

    fn png(body: &[u8]) -> Self {
        Self {
            status: 200,
            reason: "OK",
            content_type: "image/png",
            body: body.to_vec(),
        }
    }

    fn unauthorized() -> Self {
        Self {
            status: 401,
            reason: "Unauthorized",
            content_type: "application/xml; charset=utf-8",
            body: error_xml(401, "Client certificate is not paired").into_bytes(),
        }
    }

    fn bad_request(msg: &str) -> Self {
        Self {
            status: 400,
            reason: "Bad Request",
            content_type: "application/xml; charset=utf-8",
            body: error_xml(400, msg).into_bytes(),
        }
    }

    fn not_found() -> Self {
        Self {
            status: 404,
            reason: "Not Found",
            content_type: "application/xml; charset=utf-8",
            body: error_xml(404, "Not Found").into_bytes(),
        }
    }

    fn to_bytes(&self) -> Vec<u8> {
        let header = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            self.status,
            self.reason,
            self.content_type,
            self.body.len()
        );
        let mut out = header.into_bytes();
        out.extend_from_slice(&self.body);
        out
    }
}

/// Run the plaintext HTTP GameStream server (default port `47989`).
pub async fn run_http_server(
    listener: TcpListener,
    state: Arc<ServerState>,
    mut shutdown: watch::Receiver<bool>,
) {
    info!(addr = %listener.local_addr().unwrap(), "nvhttp HTTP server listening");
    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, peer)) => {
                        let st = state.clone();
                        tokio::spawn(async move {
                            if let Err(e) = handle_connection(stream, peer, None, st, false).await {
                                debug!(%peer, error = %e, "HTTP connection error");
                            }
                        });
                    }
                    Err(e) => {
                        warn!(error = %e, "HTTP accept error");
                    }
                }
            }
        }
    }
}

/// Run the mTLS HTTPS GameStream server (default port `47984`).
pub async fn run_https_server(
    listener: TcpListener,
    acceptor: TlsAcceptor,
    state: Arc<ServerState>,
    mut shutdown: watch::Receiver<bool>,
) {
    info!(addr = %listener.local_addr().unwrap(), "nvhttp HTTPS (mTLS) server listening");
    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, peer)) => {
                        let st = state.clone();
                        let acc = acceptor.clone();
                        tokio::spawn(async move {
                            match acc.accept(stream).await {
                                Ok(tls_stream) => {
                                    let peer_cert_der = tls_stream
                                        .get_ref()
                                        .1
                                        .peer_certificates()
                                        .and_then(|certs| certs.first())
                                        .map(|c| c.as_ref().to_vec());
                                    if let Err(e) = handle_connection(tls_stream, peer, peer_cert_der, st, false).await {
                                        debug!(%peer, error = %e, "HTTPS connection error");
                                    }
                                }
                                Err(e) => {
                                    debug!(%peer, error = %e, "HTTPS TLS handshake failed");
                                }
                            }
                        });
                    }
                    Err(e) => {
                        warn!(error = %e, "HTTPS accept error");
                    }
                }
            }
        }
    }
}

/// Run the reserved lightweight Management HTTP API (JSON endpoints, no Web UI).
pub async fn run_management_server(
    listener: TcpListener,
    state: Arc<ServerState>,
    mut shutdown: watch::Receiver<bool>,
) {
    info!(addr = %listener.local_addr().unwrap(), "reserved management HTTP API listening");
    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, peer)) => {
                        let st = state.clone();
                        tokio::spawn(async move {
                            if let Err(e) = handle_connection(stream, peer, None, st, true).await {
                                debug!(%peer, error = %e, "mgmt connection error");
                            }
                        });
                    }
                    Err(e) => {
                        warn!(error = %e, "mgmt accept error");
                    }
                }
            }
        }
    }
}

async fn handle_connection<S: AsyncRead + AsyncWrite + Unpin>(
    mut stream: S,
    peer: SocketAddr,
    peer_cert_der: Option<Vec<u8>>,
    state: Arc<ServerState>,
    is_mgmt: bool,
) -> Result<(), String> {
    let req = read_http_request(&mut stream).await?;
    let resp = if is_mgmt {
        dispatch_management(req, &state).await
    } else {
        dispatch_nvhttp(req, peer, peer_cert_der.as_deref(), &state).await
    };
    stream
        .write_all(&resp.to_bytes())
        .await
        .map_err(|e| format!("write error: {e}"))?;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
    Ok(())
}

async fn read_http_request<S: AsyncRead + Unpin>(stream: &mut S) -> Result<HttpRequest, String> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 2048];
    let header_end;

    loop {
        let n = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut tmp))
            .await
            .map_err(|_| "HTTP read timeout".to_string())?
            .map_err(|e| format!("HTTP read error: {e}"))?;
        if n == 0 {
            return Err("EOF before complete HTTP request".into());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
        if buf.len() > 64 * 1024 {
            return Err("HTTP headers exceed 64 KiB".into());
        }
    }

    let mut headers = [httparse::EMPTY_HEADER; 48];
    let mut req = httparse::Request::new(&mut headers);
    let _ = req
        .parse(&buf[..header_end])
        .map_err(|e| format!("HTTP parse error: {e}"))?;

    let method = req.method.unwrap_or("GET").to_string();
    let raw_path = req.path.unwrap_or("/");
    let (path, query) = match raw_path.split_once('?') {
        Some((p, q)) => (p.to_string(), parse_query(q)),
        None => (raw_path.to_string(), HashMap::new()),
    };

    let host = req
        .headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case("host"))
        .and_then(|h| std::str::from_utf8(h.value).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let content_len = req
        .headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case("content-length"))
        .and_then(|h| std::str::from_utf8(h.value).ok())
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(0)
        .min(64 * 1024);

    while buf.len() < header_end + content_len {
        let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut tmp))
            .await
            .map_err(|_| "HTTP body read timeout".to_string())?
            .map_err(|e| format!("HTTP body read error: {e}"))?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }

    let body = buf[header_end..(header_end + content_len).min(buf.len())].to_vec();

    Ok(HttpRequest {
        method,
        path,
        query,
        host,
        body,
    })
}

fn parse_query(q: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for pair in q.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        map.insert(percent_decode(k), percent_decode(v));
    }
    map
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(val) =
                u8::from_str_radix(std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or(""), 16)
            {
                out.push(val);
                i += 3;
                continue;
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

async fn dispatch_nvhttp(
    req: HttpRequest,
    peer: SocketAddr,
    peer_cert_der: Option<&[u8]>,
    state: &Arc<ServerState>,
) -> HttpResponse {
    let is_https = peer_cert_der.is_some();
    let paired_client = if let Some(der) = peer_cert_der {
        state.paired_clients.lock().await.get_by_cert(der).cloned()
    } else {
        None
    };

    match req.path.as_str() {
        "/serverinfo" => {
            let current_game = state.sessions.lock().await.current_game_id();
            let caps = state.effective_rtsp_capabilities();
            let hevc = caps.hevc_supported;
            let codec_mask = if hevc {
                codec_support::H264 | codec_support::HEVC
            } else {
                codec_support::H264
            };
            let info = ServerInfo {
                hostname: state.config.hostname.clone(),
                unique_id: state.server_uuid.clone(),
                mac: state.config.mac_address.clone(),
                local_ip: state.advertise_ip.to_string(),
                external_ip: state.upnp_status.public_wan_ipv4().map(|ip| ip.to_string()),
                http_port: state.actual_ports.http,
                https_port: state.actual_ports.https,
                codec_mode_support: codec_mask,
                hevc_enabled: hevc,
                paired: paired_client.is_some(),
                current_game,
                display_modes: state.effective_display_modes(),
            };
            HttpResponse::xml(info.to_xml())
        }

        "/pair" => handle_pair(&req, peer, is_https, paired_client.is_some(), state).await,

        "/unpair" => {
            let uid = req.query.get("uniqueid").cloned().unwrap_or_default();
            if !uid.is_empty() {
                let _ = state.paired_clients.lock().await.remove_by_unique_id(&uid);
                let terminated = state.sessions.lock().await.terminate_if_client(&uid);
                if terminated.is_some() {
                    state.stop_active_pipeline().await;
                }
                info!(unique_id = %uid, "unpaired client");
            }
            HttpResponse::xml(unpair_xml())
        }

        "/applist" => {
            if paired_client.is_none() {
                return HttpResponse::unauthorized();
            }
            HttpResponse::xml(applist_xml())
        }

        "/appasset" => {
            if paired_client.is_none() {
                return HttpResponse::unauthorized();
            }
            HttpResponse::png(HDMI_BOX_ART_PNG)
        }

        "/launch" | "/resume" => {
            let Some(client) = paired_client else {
                return HttpResponse::unauthorized();
            };
            let is_resume = req.path == "/resume";
            let app_id = req
                .query
                .get("appid")
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(1);
            let rikey = req.query.get("rikey").cloned().unwrap_or_default();
            let rikeyid = req
                .query
                .get("rikeyid")
                .and_then(|v| v.parse::<i32>().ok())
                .unwrap_or(0);
            let (w, h, fps) = parse_mode(req.query.get("mode").map(|s| s.as_str()));

            let res = state.sessions.lock().await.launch_or_resume(
                client.unique_id.clone(),
                client.cert_fingerprint.clone(),
                app_id,
                &rikey,
                rikeyid,
                w,
                h,
                fps,
                is_resume,
            );
            match res {
                Ok((_session, was_reconnect)) => {
                    state.sessions.lock().await.set_client_ip(peer.ip());
                    let _ = state
                        .paired_clients
                        .lock()
                        .await
                        .touch_last_connected(&client.cert_fingerprint);
                    if was_reconnect {
                        state.metrics.record_session_reconnect();
                        state.stop_active_pipeline().await;
                    }
                    let rtsp_host =
                        resolve_rtsp_session_host(req.host.as_deref(), state.advertise_ip);
                    let url = format!("rtsp://{rtsp_host}:{}", state.actual_ports.rtsp);
                    info!(client = %client.unique_id, is_resume, %url, "session launched");
                    if is_resume {
                        HttpResponse::xml(resume_xml(&url))
                    } else {
                        HttpResponse::xml(launch_xml(&url))
                    }
                }
                Err(e) => {
                    state.metrics.record_session_error();
                    warn!(error = %e, "session launch/resume rejected");
                    HttpResponse::bad_request(&e.to_string())
                }
            }
        }

        "/cancel" => {
            if paired_client.is_none() {
                return HttpResponse::unauthorized();
            }
            let existed = state.sessions.lock().await.terminate().is_some();
            state.stop_active_pipeline().await;
            info!(existed, "session cancelled by client");
            HttpResponse::xml(cancel_xml(existed))
        }

        _ => HttpResponse::not_found(),
    }
}

async fn handle_pair(
    req: &HttpRequest,
    peer: SocketAddr,
    is_https: bool,
    is_paired_tls: bool,
    state: &Arc<ServerState>,
) -> HttpResponse {
    let unique_id = req
        .query
        .get("uniqueid")
        .cloned()
        .unwrap_or_else(|| "unknown".into());
    let device_name = req
        .query
        .get("devicename")
        .cloned()
        .unwrap_or_else(|| "moonlight".into());

    // Phase 5 (HTTPS mTLS): phrase=pairchallenge
    if req.query.get("phrase").map(|s| s.as_str()) == Some("pairchallenge") {
        if is_https && is_paired_tls {
            info!(%unique_id, "pairing phase 5 (HTTPS mTLS pairchallenge) succeeded");
            return HttpResponse::xml(pair_xml(true, None));
        }
        warn!(%unique_id, "pairing phase 5 rejected (unpaired or non-TLS)");
        return HttpResponse::xml(pair_xml(false, None));
    }

    // Phase 1: phrase=getservercert
    if req.query.get("phrase").map(|s| s.as_str()) == Some("getservercert") {
        let Some(salt_hex) = req.query.get("salt") else {
            return HttpResponse::xml(pair_xml(false, None));
        };
        let Some(clientcert_hex) = req.query.get("clientcert") else {
            return HttpResponse::xml(pair_xml(false, None));
        };

        // Obtain PIN either from configured static_pin or wait for CLI/API submission
        let pin = if let Some(static_pin) = &state.config.static_pin {
            static_pin.clone()
        } else {
            info!(
                %unique_id,
                %device_name,
                timeout_secs = state.config.pairing_timeout_secs,
                "Moonlight pairing requested: enter the 4-digit PIN via CLI (`pin <PIN>`) or management API (`POST /api/pin`)"
            );
            match state
                .pin_broker
                .wait_for_pin_for(
                    &unique_id,
                    &device_name,
                    Some(peer.ip().to_string()),
                    Duration::from_secs(state.config.pairing_timeout_secs),
                )
                .await
            {
                Some(p) => p,
                None => {
                    warn!(%unique_id, "pairing timed out waiting for PIN");
                    return HttpResponse::xml(pair_xml(false, None));
                }
            }
        };

        let res = state.pairing.lock().await.phase1_get_server_cert(
            &unique_id,
            &device_name,
            salt_hex,
            clientcert_hex,
            &pin,
        );
        return match res {
            Ok(PairStepResult::ServerCert { plaincert_hex }) => {
                HttpResponse::xml(pair_xml(true, Some(("plaincert", &plaincert_hex))))
            }
            Err(e) => {
                warn!(%unique_id, error = %e, "pairing phase 1 failed");
                HttpResponse::xml(pair_xml(false, None))
            }
            _ => HttpResponse::xml(pair_xml(false, None)),
        };
    }

    // Phase 2: clientchallenge
    if let Some(challenge_hex) = req.query.get("clientchallenge") {
        let res = state
            .pairing
            .lock()
            .await
            .phase2_client_challenge(&unique_id, challenge_hex);
        return match res {
            Ok(PairStepResult::ChallengeResponse {
                challengeresponse_hex,
            }) => HttpResponse::xml(pair_xml(
                true,
                Some(("challengeresponse", &challengeresponse_hex)),
            )),
            Err(e) => {
                warn!(%unique_id, error = %e, "pairing phase 2 failed");
                HttpResponse::xml(pair_xml(false, None))
            }
            _ => HttpResponse::xml(pair_xml(false, None)),
        };
    }

    // Phase 3: serverchallengeresp
    if let Some(resp_hex) = req.query.get("serverchallengeresp") {
        let res = state
            .pairing
            .lock()
            .await
            .phase3_server_challenge_resp(&unique_id, resp_hex);
        return match res {
            Ok(PairStepResult::PairingSecret { pairingsecret_hex }) => {
                HttpResponse::xml(pair_xml(true, Some(("pairingsecret", &pairingsecret_hex))))
            }
            Err(e) => {
                warn!(%unique_id, error = %e, "pairing phase 3 failed");
                HttpResponse::xml(pair_xml(false, None))
            }
            _ => HttpResponse::xml(pair_xml(false, None)),
        };
    }

    // Phase 4: clientpairingsecret
    if let Some(secret_hex) = req.query.get("clientpairingsecret") {
        let res = state
            .pairing
            .lock()
            .await
            .phase4_client_pairing_secret(&unique_id, secret_hex);
        return match res {
            Ok(PairStepResult::Completed(client)) => {
                if let Err(e) = state.paired_clients.lock().await.add_client(client.clone()) {
                    warn!(error = %e, "failed to persist paired client");
                    return HttpResponse::xml(pair_xml(false, None));
                }
                info!(unique_id = %client.unique_id, fingerprint = %client.cert_fingerprint, "client paired and persisted");
                HttpResponse::xml(pair_xml(true, None))
            }
            Err(e) => {
                warn!(%unique_id, error = %e, "pairing phase 4 verification failed");
                HttpResponse::xml(pair_xml(false, None))
            }
            _ => HttpResponse::xml(pair_xml(false, None)),
        };
    }

    HttpResponse::xml(pair_xml(false, None))
}

async fn dispatch_management(req: HttpRequest, state: &Arc<ServerState>) -> HttpResponse {
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/api/status") => {
            let status = state.sessions.lock().await.status();
            let clients = state.paired_clients.lock().await.list().len();
            let body = serde_json::json!({
                "hostname": state.config.hostname,
                "server_uuid": state.server_uuid,
                "paired_clients": clients,
                "port_offset": state.config.port_offset,
                "session": status,
                "ports": {
                    "http": state.actual_ports.http,
                    "https": state.actual_ports.https,
                    "rtsp": state.actual_ports.rtsp,
                    "rtsp_udp": state.actual_ports.rtsp_udp,
                    "video": state.actual_ports.video,
                    "control": state.actual_ports.control,
                    "audio": state.actual_ports.audio,
                },
                "upnp": state.upnp_status.snapshot(),
            });
            HttpResponse::json(200, "OK", body.to_string())
        }
        ("GET", "/api/metrics") => {
            let snap = state.metrics.snapshot();
            let body = serde_json::to_string(&snap).unwrap_or_else(|_| "{}".into());
            HttpResponse::json(200, "OK", body)
        }
        ("GET", "/api/clients") => {
            let clients = state.paired_clients.lock().await.list();
            let list: Vec<_> = clients
                .into_iter()
                .map(|c| {
                    serde_json::json!({
                        "unique_id": c.unique_id,
                        "name": c.name,
                        "cert_fingerprint": c.cert_fingerprint,
                    })
                })
                .collect();
            HttpResponse::json(200, "OK", serde_json::to_string(&list).unwrap())
        }
        ("POST", "/api/pin") => {
            let pin = serde_json::from_slice::<serde_json::Value>(&req.body)
                .ok()
                .and_then(|v| v.get("pin").and_then(|p| p.as_str()).map(|s| s.to_string()))
                .or_else(|| req.query.get("pin").cloned());
            if let Some(pin) = pin {
                state.pin_broker.submit_pin(pin).await;
                HttpResponse::json(200, "OK", r#"{"ok":true}"#.into())
            } else {
                HttpResponse::json(400, "Bad Request", r#"{"error":"missing pin"}"#.into())
            }
        }
        ("POST", "/api/video/idr") => {
            let queued = state.request_video_idr().await;
            HttpResponse::json(
                200,
                "OK",
                serde_json::json!({ "queued": queued }).to_string(),
            )
        }
        ("POST", "/api/video/bitrate") => {
            let kbps = serde_json::from_slice::<serde_json::Value>(&req.body)
                .ok()
                .and_then(|v| v.get("bitrate_kbps").and_then(|b| b.as_u64()))
                .or_else(|| req.query.get("bitrate_kbps").and_then(|s| s.parse().ok()))
                .and_then(|v| u32::try_from(v).ok());
            if let Some(br) = kbps.filter(|v| (100..=200_000).contains(v)) {
                let queued = state.set_video_bitrate_kbps(br).await;
                HttpResponse::json(
                    200,
                    "OK",
                    serde_json::json!({ "queued": queued, "bitrate_kbps": br }).to_string(),
                )
            } else {
                HttpResponse::json(
                    400,
                    "Bad Request",
                    r#"{"error":"invalid or missing bitrate_kbps (100..=200000)"}"#.into(),
                )
            }
        }
        ("POST", "/api/session/terminate") => {
            let terminated = state.sessions.lock().await.terminate().is_some();
            state.stop_active_pipeline().await;
            HttpResponse::json(
                200,
                "OK",
                serde_json::json!({ "terminated": terminated }).to_string(),
            )
        }
        _ => HttpResponse::json(404, "Not Found", r#"{"error":"not found"}"#.into()),
    }
}

/// Resolve the hostname/IP embedded in `<sessionUrl0>rtsp://<host>:<rtsp_port></sessionUrl0>`.
///
/// Uses the incoming HTTP `Host` header (stripping `:port`) when it is a valid IPv4 or domain name,
/// so LAN clients (`192.168.1.23:48984`) receive `rtsp://192.168.1.23:49010` while WAN clients
/// (`home.example.com:48984`) receive `rtsp://home.example.com:49010` — without overwriting `LocalIP`.
/// Falls back to `advertise_ip` when `Host` is absent, invalid, or `"localhost"`.
fn resolve_rtsp_session_host(
    host_header: Option<&str>,
    advertise_ip: std::net::Ipv4Addr,
) -> String {
    let Some(raw) = host_header else {
        return advertise_ip.to_string();
    };
    let trimmed = raw.trim();
    // Strip optional :port (ignore bracketed IPv6 for IPv4-only RTSP URLs)
    if trimmed.starts_with('[') {
        return advertise_ip.to_string();
    }
    let host_only = match trimmed.rsplit_once(':') {
        Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) && !p.is_empty() => h,
        _ => trimmed,
    };
    if host_only.is_empty() || host_only.len() > 253 || host_only.eq_ignore_ascii_case("localhost")
    {
        return advertise_ip.to_string();
    }
    let valid_host = host_only
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'));
    if valid_host && !host_only.starts_with('.') && !host_only.ends_with('.') {
        host_only.to_string()
    } else {
        advertise_ip.to_string()
    }
}

fn parse_mode(mode: Option<&str>) -> (u32, u32, u32) {
    let Some(m) = mode else {
        return (1280, 720, 60);
    };
    let parts: Vec<u32> = m.split('x').filter_map(|p| p.parse::<u32>().ok()).collect();
    match parts.as_slice() {
        [w, h, fps] => (*w, *h, *fps),
        [w, h] => (*w, *h, 60),
        _ => (1280, 720, 60),
    }
}
