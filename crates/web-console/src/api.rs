//! Unified versioned REST, SSE, and WebSocket API dispatcher for the Web Management Console.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gamestream_server::ServerState;
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::watch;
use tracing::{info, warn};

use crate::assets;
use crate::auth::{AuthError, AuthManager, SessionInfo, SESSION_COOKIE_NAME};
use crate::esp32::Esp32Manager;
use crate::http::{
    send_sse_event, send_sse_headers, send_sse_keepalive, upgrade_websocket, ws_read_message,
    ws_write_frame, HttpRequest, HttpResponse, WsMessage,
};
use crate::input::{WebGamepadInput, WebInputController};
use crate::logs::{matches_filter, redact_sensitive, tail_external_log_file, LogBuffer, LogFilter};
use crate::metrics::MetricsCollector;
use crate::network::{NetworkProvider, OverlayAction};
use crate::preview::{PreviewHub, PreviewStreamFrame, WebRtcOfferError, WebRtcPreviewManager};
use crate::system::{EditableConfigDto, ServiceEntry, SystemManager, SystemStatusResponse};

pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Shared runtime context for all Web Console API, SSE, and WebSocket handlers.
pub struct ConsoleContext {
    pub server_state: Arc<ServerState>,
    pub auth: Arc<AuthManager>,
    pub logs: Arc<LogBuffer>,
    pub metrics: Arc<MetricsCollector>,
    pub esp32: Arc<Esp32Manager>,
    pub preview: Arc<PreviewHub>,
    pub webrtc: Arc<WebRtcPreviewManager>,
    pub input: Arc<WebInputController>,
    pub system: Arc<SystemManager>,
    pub network_provider: Arc<dyn NetworkProvider>,
    pub started_at_unix: u64,
    pub tls_enabled: bool,
}

/// Dispatch an HTTP request (REST API or static SPA asset).
pub async fn handle_http_request<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    mut stream: S,
    req: HttpRequest,
    ctx: Arc<ConsoleContext>,
    shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    // Handle SSE and WebSocket long-lived streams separately after authentication
    if req.method == "GET" && req.path == "/api/v1/events/state" {
        let Some(_sess) = authenticate(&req, &ctx) else {
            return write_and_close(
                &mut stream,
                HttpResponse::error_json(401, "unauthorized", "Authentication required"),
            )
            .await;
        };
        return handle_sse_state(stream, ctx, shutdown).await;
    }

    if req.method == "GET" && req.path == "/api/v1/events/logs" {
        let Some(_sess) = authenticate(&req, &ctx) else {
            return write_and_close(
                &mut stream,
                HttpResponse::error_json(401, "unauthorized", "Authentication required"),
            )
            .await;
        };
        return handle_sse_logs(stream, req, ctx, shutdown).await;
    }

    if req.method == "GET" && req.path == "/api/v1/hdmi/preview/ws" {
        let Some(_sess) = authenticate(&req, &ctx) else {
            return write_and_close(
                &mut stream,
                HttpResponse::error_json(401, "unauthorized", "Authentication required"),
            )
            .await;
        };
        if !req.is_websocket_upgrade() {
            return write_and_close(
                &mut stream,
                HttpResponse::error_json(400, "ws_required", "Expected WebSocket upgrade request"),
            )
            .await;
        }
        return handle_hdmi_preview_ws(stream, req, ctx, shutdown).await;
    }

    let resp = if req.path.starts_with("/api/") {
        dispatch_api(&req, &ctx, shutdown).await
    } else {
        assets::serve_static(&req)
    };
    write_and_close(&mut stream, resp).await
}

async fn write_and_close<S: AsyncWrite + Unpin>(
    stream: &mut S,
    resp: HttpResponse,
) -> Result<(), String> {
    stream
        .write_all(&resp.to_bytes())
        .await
        .map_err(|e| format!("HTTP write failed: {e}"))?;
    let _ = stream.flush().await;
    let _ = stream.shutdown().await;
    Ok(())
}

fn authenticate(req: &HttpRequest, ctx: &ConsoleContext) -> Option<SessionInfo> {
    let cookie = req.cookie(SESSION_COOKIE_NAME)?;
    ctx.auth.verify_session(&cookie)
}

fn require_csrf(
    req: &HttpRequest,
    ctx: &ConsoleContext,
    sess: &SessionInfo,
) -> Result<(), HttpResponse> {
    if matches!(req.method.as_str(), "POST" | "PUT" | "PATCH" | "DELETE") {
        let token = req.header("x-csrf-token");
        if !ctx.auth.verify_csrf(sess, token) {
            return Err(HttpResponse::error_json(
                403,
                "invalid_csrf",
                "Missing or invalid X-CSRF-Token header",
            ));
        }
    }
    Ok(())
}

async fn dispatch_api(
    req: &HttpRequest,
    ctx: &ConsoleContext,
    shutdown: watch::Receiver<bool>,
) -> HttpResponse {
    let method = req.method.as_str();
    let path = req.path.as_str();

    // Public endpoints (strictly non-sensitive)
    match (method, path) {
        ("GET", "/api/v1/health") => {
            let uptime = ctx.server_state.metrics.snapshot().uptime_secs as u64;
            return HttpResponse::json_ok(&serde_json::json!({
                "ok": true,
                "version": APP_VERSION,
                "uptime_secs": uptime,
                "initialized": ctx.auth.is_initialized(),
                "has_web_bundle": assets::has_embedded_bundle(),
            }));
        }
        ("GET", "/api/v1/auth/status") => {
            let sess = authenticate(req, ctx);
            return HttpResponse::json_ok(&ctx.auth.status(sess.as_ref()));
        }
        ("POST", "/api/v1/auth/setup") => return handle_auth_setup(req, ctx),
        ("POST", "/api/v1/auth/login") => return handle_auth_login(req, ctx),
        _ => {}
    }

    // All other /api/v1/* routes require authenticated admin session
    let Some(sess) = authenticate(req, ctx) else {
        return HttpResponse::error_json(401, "unauthorized", "Authentication required");
    };
    if let Err(resp) = require_csrf(req, ctx, &sess) {
        return resp;
    }

    match (method, path) {
        ("POST", "/api/v1/auth/logout") => {
            ctx.auth.logout(&sess.session_id);
            let mut resp = HttpResponse::json_ok(&serde_json::json!({ "ok": true }));
            resp.add_header("Set-Cookie", &ctx.auth.build_clear_cookie(ctx.tls_enabled));
            resp
        }
        ("POST", "/api/v1/auth/password") => handle_auth_password(req, ctx, &sess),

        // Overview
        ("GET", "/api/v1/overview") => handle_overview(ctx).await,

        // GameStream Pairing & Clients
        ("GET", "/api/v1/clients") => handle_clients_list(ctx).await,
        ("POST", "/api/v1/clients/pin") => handle_submit_pin(req, ctx).await,
        ("POST", "/api/v1/clients/pin/cancel") => {
            let cancelled = ctx.server_state.pin_broker.cancel_pending().await;
            HttpResponse::json_ok(&serde_json::json!({ "cancelled": cancelled }))
        }
        ("POST", "/api/v1/clients/clear") => handle_clear_clients(req, ctx).await,
        ("DELETE", p) if p.starts_with("/api/v1/clients/") => {
            let id = &p["/api/v1/clients/".len()..];
            handle_revoke_client(id, ctx).await
        }
        ("POST", "/api/v1/session/terminate") => {
            let existed = ctx.server_state.sessions.lock().await.terminate().is_some();
            ctx.server_state.stop_active_pipeline().await;
            info!(
                existed,
                "admin terminated active streaming session via Web Console"
            );
            HttpResponse::json_ok(&serde_json::json!({ "terminated": existed }))
        }
        ("POST", "/api/v1/session/idr") => {
            let queued = ctx.server_state.request_video_idr().await;
            HttpResponse::json_ok(&serde_json::json!({ "queued": queued }))
        }
        ("POST", "/api/v1/session/bitrate") => handle_session_bitrate(req, ctx).await,

        // ESP32 BLE Wake
        ("GET", "/api/v1/esp32/status") => {
            let refresh = req
                .query
                .get("refresh")
                .map(|v| v == "1" || v == "true")
                .unwrap_or(true);
            let st = if refresh {
                ctx.esp32.poll_status().await
            } else {
                ctx.esp32.cached_status().await
            };
            HttpResponse::json_ok(&st)
        }
        ("POST", "/api/v1/esp32/discover") => match ctx.esp32.discover().await {
            Ok(beacons) => {
                let status = ctx.esp32.cached_status().await;
                HttpResponse::json_ok(&serde_json::json!({
                    "beacons": beacons,
                    "status": status,
                }))
            }
            Err(e) => HttpResponse::error_json(409, "discovery_failed", e),
        },
        ("POST", "/api/v1/esp32/pair") => handle_esp32_pair(req, ctx).await,
        ("POST", "/api/v1/esp32/unpair") => match ctx.esp32.unpair().await {
            Ok(st) => HttpResponse::json_ok(&st),
            Err(e) => HttpResponse::error_json(500, "unpair_failed", e),
        },
        ("POST", "/api/v1/esp32/learn") => {
            let secs = serde_json::from_slice::<serde_json::Value>(&req.body)
                .ok()
                .and_then(|v| v.get("seconds").and_then(|s| s.as_u64()))
                .unwrap_or(30) as u32;
            match ctx.esp32.start_learn(secs).await {
                Ok(_) => HttpResponse::json_ok(&serde_json::json!({
                    "ok": true,
                    "seconds": secs,
                    "message": "ESP32 BLE learn mode started; press HOME on paired Joy-Con 2 / Pro 2"
                })),
                Err(e) => HttpResponse::error_json(502, "esp32_learn_failed", e),
            }
        }
        ("POST", "/api/v1/esp32/wake") => {
            let preview = ctx.preview.clone();
            match ctx
                .esp32
                .trigger_wake(move || {
                    let p = preview.clone();
                    async move { p.is_hdmi_signal_active().await }
                })
                .await
            {
                Ok(summary) => HttpResponse::json_ok(&summary),
                Err(e) => HttpResponse::error_json(409, "esp32_wake_failed", e),
            }
        }
        ("POST", "/api/v1/esp32/reboot") => {
            if let Err(e) = ctx.auth.check_sensitive_rate_limit(req.peer_addr.ip()) {
                return map_auth_error(e);
            }
            match ctx.esp32.reboot().await {
                Ok(msg) => {
                    HttpResponse::json_ok(&serde_json::json!({ "ok": true, "message": msg }))
                }
                Err(e) => HttpResponse::error_json(400, "esp32_reboot_unsupported", e),
            }
        }
        ("PUT", "/api/v1/esp32/wake-config") => handle_esp32_wake_config(req, ctx).await,
        ("POST", "/api/v1/esp32/hid-action") => handle_esp32_hid_action(req, ctx).await,

        // HDMI status, reinit & fallback single-button input tap
        ("GET", "/api/v1/hdmi/status") => {
            let st = ctx.preview.status().await;
            HttpResponse::json_ok(&st)
        }
        ("POST", "/api/v1/hdmi/reinit") => match ctx.preview.reinit_capture().await {
            Ok(msg) => HttpResponse::json_ok(&serde_json::json!({ "ok": true, "message": msg })),
            Err(e) => HttpResponse::error_json(500, "hdmi_reinit_failed", e),
        },
        ("POST", "/api/v1/hdmi/input/tap") => handle_hdmi_input_tap(req, ctx).await,
        ("POST", "/api/v1/hdmi/preview/webrtc/offer") => {
            handle_hdmi_webrtc_offer(req, ctx, shutdown).await
        }
        ("DELETE", p) if p.starts_with("/api/v1/hdmi/preview/webrtc/") => {
            let sid = &p["/api/v1/hdmi/preview/webrtc/".len()..];
            let stopped = ctx.webrtc.stop_session(sid).await;
            HttpResponse::json_ok(&serde_json::json!({ "ok": true, "stopped": stopped }))
        }
        ("POST", p) if p.starts_with("/api/v1/hdmi/preview/webrtc/") && p.ends_with("/stop") => {
            let rest = &p["/api/v1/hdmi/preview/webrtc/".len()..];
            let sid = rest.trim_end_matches("/stop");
            let stopped = ctx.webrtc.stop_session(sid).await;
            HttpResponse::json_ok(&serde_json::json!({ "ok": true, "stopped": stopped }))
        }

        // Performance Metrics
        ("GET", "/api/v1/metrics/current") => {
            let sample = ctx.metrics.current().await;
            HttpResponse::json_ok(&sample)
        }
        ("GET", "/api/v1/metrics/history") => {
            let range = req.query.get("range").map(|s| s.as_str()).unwrap_or("1m");
            let hist = ctx.metrics.history(range);
            HttpResponse::json_ok(&hist)
        }

        // Network & Tailscale
        ("GET", "/api/v1/network/status") => handle_network_status(req, ctx).await,
        ("POST", "/api/v1/network/tailscale/action") => handle_tailscale_action(req, ctx).await,

        // Logs & Redacted Diagnostics
        ("GET", "/api/v1/logs") => handle_logs_query(req, ctx),
        ("GET", "/api/v1/logs/export") => handle_logs_export(req, ctx),
        ("GET", "/api/v1/diagnostics/export") => handle_diagnostics_export(req, ctx).await,

        // System & Config Management
        ("GET", "/api/v1/system/status") => handle_system_status(ctx).await,
        ("POST", "/api/v1/system/action") => handle_system_action(req, ctx).await,
        ("GET", "/api/v1/system/config") => {
            let dto = ctx.system.read_editable_config();
            HttpResponse::json_ok(&serde_json::json!({
                "config": dto,
                "config_path": ctx.system.config_path().map(|p| p.display().to_string()),
                "writable": ctx.system.config_path().is_some(),
            }))
        }
        ("PUT", "/api/v1/system/config") => handle_system_config_save(req, ctx).await,

        _ => HttpResponse::error_json(404, "not_found", "API endpoint not found"),
    }
}

// ============================================================================
// Auth handlers
// ============================================================================

#[derive(Deserialize)]
struct AuthCredsPayload {
    username: String,
    password: String,
}

fn handle_auth_setup(req: &HttpRequest, ctx: &ConsoleContext) -> HttpResponse {
    let Ok(payload) = serde_json::from_slice::<AuthCredsPayload>(&req.body) else {
        return HttpResponse::error_json(400, "invalid_json", "Expected username and password");
    };
    match ctx
        .auth
        .setup_admin(&payload.username, &payload.password, req.peer_addr.ip())
    {
        Ok(sess) => {
            info!(username = %sess.username, "Web Console administrator initialized");
            let mut resp = HttpResponse::json_ok(&ctx.auth.status(Some(&sess)));
            resp.add_header(
                "Set-Cookie",
                &ctx.auth
                    .build_session_cookie(&sess.session_id, ctx.tls_enabled),
            );
            resp
        }
        Err(e) => map_auth_error(e),
    }
}

fn handle_auth_login(req: &HttpRequest, ctx: &ConsoleContext) -> HttpResponse {
    let Ok(payload) = serde_json::from_slice::<AuthCredsPayload>(&req.body) else {
        return HttpResponse::error_json(400, "invalid_json", "Expected username and password");
    };
    match ctx
        .auth
        .login(&payload.username, &payload.password, req.peer_addr.ip())
    {
        Ok(sess) => {
            info!(username = %sess.username, peer = %req.peer_addr.ip(), "Web Console login succeeded");
            let mut resp = HttpResponse::json_ok(&ctx.auth.status(Some(&sess)));
            resp.add_header(
                "Set-Cookie",
                &ctx.auth
                    .build_session_cookie(&sess.session_id, ctx.tls_enabled),
            );
            resp
        }
        Err(e) => {
            warn!(peer = %req.peer_addr.ip(), error = %e, "Web Console login rejected");
            map_auth_error(e)
        }
    }
}

#[derive(Deserialize)]
struct ChangePasswordPayload {
    current_password: String,
    new_password: String,
}

fn handle_auth_password(
    req: &HttpRequest,
    ctx: &ConsoleContext,
    sess: &SessionInfo,
) -> HttpResponse {
    if let Err(e) = ctx.auth.check_sensitive_rate_limit(req.peer_addr.ip()) {
        return map_auth_error(e);
    }
    let Ok(payload) = serde_json::from_slice::<ChangePasswordPayload>(&req.body) else {
        return HttpResponse::error_json(
            400,
            "invalid_json",
            "Expected current_password and new_password",
        );
    };
    match ctx.auth.change_password(
        &sess.session_id,
        &payload.current_password,
        &payload.new_password,
    ) {
        Ok(()) => {
            info!(username = %sess.username, "Web Console admin password changed");
            HttpResponse::json_ok(&serde_json::json!({ "ok": true }))
        }
        Err(e) => map_auth_error(e),
    }
}

fn map_auth_error(e: AuthError) -> HttpResponse {
    match e {
        AuthError::AlreadyInitialized => {
            HttpResponse::error_json(409, "already_initialized", e.to_string())
        }
        AuthError::NotInitialized => {
            HttpResponse::error_json(409, "not_initialized", e.to_string())
        }
        AuthError::InvalidCredentials => {
            HttpResponse::error_json(401, "invalid_credentials", e.to_string())
        }
        AuthError::Validation(msg) => HttpResponse::error_json(400, "validation_error", msg),
        AuthError::RateLimited { retry_after_secs } => {
            let mut resp = HttpResponse::error_json(
                429,
                "rate_limited",
                format!("Too many requests; retry after {retry_after_secs}s"),
            );
            resp.set_header("Retry-After", &retry_after_secs.to_string());
            resp
        }
        AuthError::Storage(msg) => HttpResponse::error_json(500, "storage_error", msg),
    }
}

// ============================================================================
// Overview & Clients handlers
// ============================================================================

async fn handle_overview(ctx: &ConsoleContext) -> HttpResponse {
    let metrics = ctx.metrics.current().await;
    let session = ctx.server_state.sessions.lock().await.active_details();
    let paired_count = ctx.server_state.paired_clients.lock().await.list().len();
    let pending_pin = ctx.server_state.pin_broker.pending_request().await;
    let hdmi = ctx.preview.status().await;
    ctx.esp32
        .maybe_trigger_background_poll(Duration::from_secs(3))
        .await;
    let esp32 = ctx.esp32.cached_status().await;
    let provider = ctx.network_provider.clone();
    let tailscale = tokio::task::spawn_blocking(move || provider.status())
        .await
        .ok();
    let alerts = ctx.logs.recent_alerts(8);
    let uptime_secs = ctx.server_state.metrics.snapshot().uptime_secs as u64;

    HttpResponse::json_ok(&serde_json::json!({
        "service": {
            "status": if ctx.server_state.is_shutting_down() { "stopping" } else { "running" },
            "version": APP_VERSION,
            "hostname": ctx.server_state.config.hostname,
            "server_uuid": ctx.server_state.server_uuid,
            "advertise_ip": ctx.server_state.advertise_ip.to_string(),
            "uptime_secs": uptime_secs,
            "port_offset": ctx.server_state.config.port_offset,
            "video_source": ctx.server_state.config.video.source,
            "audio_source": ctx.server_state.config.audio.source,
            "input_sink": ctx.server_state.config.input.sink,
        },
        "paired_clients_count": paired_count,
        "pending_pin_request": pending_pin,
        "active_session": session,
        "hdmi": hdmi,
        "esp32": esp32,
        "tailscale": tailscale,
        "upnp": ctx.server_state.upnp_status.snapshot(),
        "metrics": metrics,
        "alerts": alerts,
    }))
}

async fn handle_clients_list(ctx: &ConsoleContext) -> HttpResponse {
    let clients = ctx.server_state.paired_clients.lock().await.list();
    let active_session = ctx.server_state.sessions.lock().await.active_details();
    let pending_pin = ctx.server_state.pin_broker.pending_request().await;
    let pending_handshakes = ctx.server_state.pairing.lock().await.list_pending();

    let items: Vec<_> = clients
        .into_iter()
        .map(|c| {
            let is_active = active_session
                .as_ref()
                .is_some_and(|s| s.client_fingerprint == c.cert_fingerprint);
            let status = if is_active {
                match active_session.as_ref().map(|s| s.phase) {
                    Some(gamestream_server::SessionPhase::Streaming) => "streaming",
                    Some(_) => "connected",
                    None => "paired",
                }
            } else {
                "paired"
            };
            // NEVER return cert_pem private keys or sensitive secrets; cert_fingerprint is a public SHA-256 hash
            serde_json::json!({
                "unique_id": c.unique_id,
                "name": c.name,
                "cert_fingerprint": c.cert_fingerprint,
                "status": status,
                "paired_at_unix": c.paired_at_unix,
                "last_connected_at_unix": c.last_connected_at_unix,
            })
        })
        .collect();

    let ports = ctx.server_state.actual_ports;
    let upnp = ctx.server_state.upnp_status.snapshot();
    let provider = ctx.network_provider.clone();
    let tailscale_ip = tokio::task::spawn_blocking(move || {
        let st = provider.status();
        if st.running {
            st.virtual_ips.into_iter().next()
        } else {
            None
        }
    })
    .await
    .ok()
    .flatten();

    HttpResponse::json_ok(&serde_json::json!({
        "clients": items,
        "pending_pin_request": pending_pin,
        "pending_handshakes": pending_handshakes,
        "active_session": active_session,
        "static_pin_configured": ctx.server_state.config.static_pin.is_some(),
        "pairing_timeout_secs": ctx.server_state.config.pairing_timeout_secs,
        "connection": {
            "hostname": ctx.server_state.config.hostname,
            "lan_ip": ctx.server_state.advertise_ip.to_string(),
            "tailscale_ip": tailscale_ip,
            "wan_ip": if upnp.state == "mapped" { upnp.wan_ip } else { None },
            "port_offset": ctx.server_state.config.port_offset,
            "mdns_enabled": ctx.server_state.config.mdns_enabled,
            "ports": {
                "http": ports.http,
                "https": ports.https,
                "rtsp": ports.rtsp,
                "rtsp_udp": ports.rtsp_udp,
                "video": ports.video,
                "control": ports.control,
                "audio": ports.audio,
                "web_console": ctx.server_state.config.web_console.port,
            },
        },
    }))
}

async fn handle_submit_pin(req: &HttpRequest, ctx: &ConsoleContext) -> HttpResponse {
    let pin = serde_json::from_slice::<serde_json::Value>(&req.body)
        .ok()
        .and_then(|v| {
            v.get("pin")
                .and_then(|p| p.as_str())
                .map(|s| s.trim().to_string())
        });
    let Some(pin) = pin else {
        return HttpResponse::error_json(400, "missing_pin", "PIN is required");
    };
    if pin.len() != 4 || !pin.chars().all(|c| c.is_ascii_digit()) {
        return HttpResponse::error_json(
            400,
            "invalid_pin",
            "PIN must be exactly 4 numeric digits",
        );
    }
    ctx.server_state.pin_broker.submit_pin(pin).await;
    info!("submitted pairing PIN via Web Console");
    HttpResponse::json_ok(&serde_json::json!({ "ok": true }))
}

async fn handle_revoke_client(id: &str, ctx: &ConsoleContext) -> HttpResponse {
    let decoded = crate::http::percent_decode(id);
    if decoded.is_empty() {
        return HttpResponse::error_json(400, "invalid_client_id", "Client ID required");
    }
    let removed = {
        let mut store = ctx.server_state.paired_clients.lock().await;
        let by_fp = store.remove_by_fingerprint(&decoded).unwrap_or(false);
        if by_fp {
            true
        } else {
            store.remove_by_unique_id(&decoded).unwrap_or(false)
        }
    };
    // Also terminate active session if it belongs to this client
    let should_stop = {
        let mut sm = ctx.server_state.sessions.lock().await;
        if sm
            .active()
            .is_some_and(|s| s.client_unique_id == decoded || s.client_fingerprint == decoded)
        {
            sm.terminate().is_some()
        } else {
            false
        }
    };
    if should_stop {
        ctx.server_state.stop_active_pipeline().await;
    }
    info!(client_id = %decoded, removed, session_stopped = should_stop, "revoked paired client via Web Console");
    HttpResponse::json_ok(&serde_json::json!({
        "removed": removed,
        "session_stopped": should_stop,
    }))
}

async fn handle_clear_clients(req: &HttpRequest, ctx: &ConsoleContext) -> HttpResponse {
    if let Err(e) = ctx.auth.check_sensitive_rate_limit(req.peer_addr.ip()) {
        return map_auth_error(e);
    }
    let confirm = serde_json::from_slice::<serde_json::Value>(&req.body)
        .ok()
        .and_then(|v| v.get("confirm").and_then(|b| b.as_bool()))
        .unwrap_or(false);
    if !confirm {
        return HttpResponse::error_json(
            400,
            "confirmation_required",
            "Clearing all paired clients requires confirm: true",
        );
    }
    if let Err(e) = ctx.server_state.paired_clients.lock().await.clear() {
        return HttpResponse::error_json(500, "clear_failed", e.to_string());
    }
    let _ = ctx.server_state.sessions.lock().await.terminate();
    ctx.server_state.stop_active_pipeline().await;
    warn!("cleared ALL paired GameStream clients via Web Console");
    HttpResponse::json_ok(&serde_json::json!({ "ok": true }))
}

async fn handle_session_bitrate(req: &HttpRequest, ctx: &ConsoleContext) -> HttpResponse {
    let kbps = serde_json::from_slice::<serde_json::Value>(&req.body)
        .ok()
        .and_then(|v| v.get("bitrate_kbps").and_then(|b| b.as_u64()))
        .and_then(|v| u32::try_from(v).ok());
    let Some(br) = kbps.filter(|v| (1_000..=100_000).contains(v)) else {
        return HttpResponse::error_json(
            400,
            "invalid_bitrate",
            "bitrate_kbps must be within 1000..=100000",
        );
    };
    let queued = ctx.server_state.set_video_bitrate_kbps(br).await;
    HttpResponse::json_ok(&serde_json::json!({ "queued": queued, "bitrate_kbps": br }))
}

// ============================================================================
// ESP32 Pair handler
// ============================================================================

#[derive(Deserialize)]
struct Esp32PairPayload {
    host: String,
    #[serde(default = "default_esp_port")]
    port: u16,
}

fn default_esp_port() -> u16 {
    80
}

async fn handle_esp32_pair(req: &HttpRequest, ctx: &ConsoleContext) -> HttpResponse {
    let Ok(payload) = serde_json::from_slice::<Esp32PairPayload>(&req.body) else {
        return HttpResponse::error_json(400, "invalid_json", "Expected host (and optional port)");
    };
    match ctx
        .esp32
        .pair(
            &payload.host,
            payload.port,
            &ctx.server_state.config.hostname,
        )
        .await
    {
        Ok(st) => HttpResponse::json_ok(&st),
        Err(e) => HttpResponse::error_json(502, "esp32_pair_failed", e),
    }
}

async fn handle_esp32_wake_config(req: &HttpRequest, ctx: &ConsoleContext) -> HttpResponse {
    let parsed = serde_json::from_slice::<serde_json::Value>(&req.body).ok();
    let mode_opt = parsed.as_ref().and_then(|v| {
        v.get("wake_post_tap")
            .and_then(|m| m.as_str())
            .map(|s| s.to_string())
    });
    let claim_opt = parsed
        .as_ref()
        .and_then(|v| v.get("wake_claim_extra_tap").and_then(|b| b.as_bool()));

    if mode_opt.is_none() && claim_opt.is_none() {
        return HttpResponse::error_json(
            400,
            "missing_field",
            "Expected wake_post_tap (\"none\"|\"once\"|\"triple\") and/or wake_claim_extra_tap (bool)",
        );
    }

    let canonical = if let Some(mode) = mode_opt {
        match ctx.esp32.set_wake_post_tap(&mode).await {
            Ok(c) => c,
            Err(e) => return HttpResponse::error_json(400, "invalid_wake_post_tap", e),
        }
    } else {
        ctx.esp32.wake_post_tap()
    };

    let claim_enabled = if let Some(claim) = claim_opt {
        ctx.esp32.set_wake_claim_extra_tap(claim).await
    } else {
        ctx.esp32.wake_claim_extra_tap()
    };

    let mut persisted = false;
    if ctx.system.config_path().is_some() {
        let mut dto = ctx.system.read_editable_config();
        dto.wake_post_tap = canonical.to_string();
        dto.wake_claim_extra_tap = claim_enabled;
        if ctx.system.save_editable_config(&dto).is_ok() {
            persisted = true;
        }
    }
    HttpResponse::json_ok(&serde_json::json!({
        "ok": true,
        "wake_post_tap": canonical,
        "wake_claim_extra_tap": claim_enabled,
        "persisted": persisted,
    }))
}

async fn handle_esp32_hid_action(req: &HttpRequest, ctx: &ConsoleContext) -> HttpResponse {
    let action = serde_json::from_slice::<serde_json::Value>(&req.body)
        .ok()
        .and_then(|v| {
            v.get("action")
                .and_then(|a| a.as_str())
                .map(|s| s.to_string())
        });
    let Some(action) = action else {
        return HttpResponse::error_json(
            400,
            "missing_field",
            "Expected action: a | unlock | home",
        );
    };
    match ctx.esp32.send_hid_action(&action).await {
        Ok(msg) => HttpResponse::json_ok(&serde_json::json!({ "ok": true, "message": msg })),
        Err(e) => HttpResponse::error_json(400, "hid_action_failed", e),
    }
}

// ============================================================================
// Network & Tailscale handlers
// ============================================================================

async fn handle_network_status(req: &HttpRequest, ctx: &ConsoleContext) -> HttpResponse {
    let provider = ctx.network_provider.clone();
    let overlay = tokio::task::spawn_blocking(move || provider.status())
        .await
        .unwrap_or_else(|_| crate::network::OverlayNetworkStatus {
            provider_id: "tailscale".into(),
            display_name: "Tailscale".into(),
            installed: false,
            running: false,
            backend_state: "Error".into(),
            version: None,
            virtual_ips: Vec::new(),
            magic_dns_name: None,
            tailnet_name: None,
            self_hostname: None,
            self_relay: None,
            auth_url: None,
            peers: Vec::new(),
            last_error: Some("Failed to query overlay provider".into()),
        });

    let metrics = ctx.metrics.current().await;
    let ports = ctx.server_state.actual_ports;

    HttpResponse::json_ok(&serde_json::json!({
        "lan": {
            "advertise_ip": ctx.server_state.advertise_ip.to_string(),
            "bind_addr": ctx.server_state.config.bind_addr.to_string(),
            "mdns_enabled": ctx.server_state.config.mdns_enabled,
            "port_offset": ctx.server_state.config.port_offset,
            "ports": {
                "http": ports.http,
                "https": ports.https,
                "rtsp": ports.rtsp,
                "rtsp_udp": ports.rtsp_udp,
                "video": ports.video,
                "control": ports.control,
                "audio": ports.audio,
            },
            "interfaces": metrics.network,
        },
        "upnp": ctx.server_state.upnp_status.snapshot(),
        "management_access": {
            "port": ctx.server_state.config.web_console.port,
            "bind_addr": ctx.server_state.config.web_console.bind_addr.to_string(),
            "tls_enabled": ctx.tls_enabled,
            "allowed_cidrs": ctx.server_state.config.web_console.allowed_cidrs,
            "allowed_interfaces": ctx.server_state.config.web_console.allowed_interfaces,
            "upnp_mapped": false,
            "caller_ip": req.peer_addr.ip().to_string(),
            "caller_via_tailscale": req.is_from_tailscale_cgnat(),
        },
        "overlay": overlay,
        "supported_providers": [
            { "id": "tailscale", "name": "Tailscale", "implemented": true },
            { "id": "easytier", "name": "EasyTier", "implemented": false },
            { "id": "zerotier", "name": "ZeroTier", "implemented": false },
        ],
    }))
}

#[derive(Deserialize)]
struct TailscaleActionPayload {
    action: OverlayAction,
    #[serde(default)]
    force_confirm_remote_disconnect: bool,
}

async fn handle_tailscale_action(req: &HttpRequest, ctx: &ConsoleContext) -> HttpResponse {
    if let Err(e) = ctx.auth.check_sensitive_rate_limit(req.peer_addr.ip()) {
        return map_auth_error(e);
    }
    let Ok(payload) = serde_json::from_slice::<TailscaleActionPayload>(&req.body) else {
        return HttpResponse::error_json(
            400,
            "invalid_json",
            "Expected action: start|stop|reconnect|login",
        );
    };

    // Guard against accidentally severing the user's current Tailscale remote management connection
    if payload.action == OverlayAction::Stop
        && req.is_from_tailscale_cgnat()
        && !payload.force_confirm_remote_disconnect
    {
        return HttpResponse::error_json(
            409,
            "remote_lockout_risk",
            "You are currently accessing this console over Tailscale. Stopping Tailscale will disconnect your remote session. Re-submit with force_confirm_remote_disconnect: true to confirm.",
        );
    }

    let provider = ctx.network_provider.clone();
    let action = payload.action;
    match tokio::task::spawn_blocking(move || provider.perform_action(action)).await {
        Ok(Ok(res)) => HttpResponse::json_ok(&res),
        Ok(Err(e)) => HttpResponse::error_json(400, "tailscale_action_failed", e),
        Err(e) => HttpResponse::error_json(500, "internal_error", format!("task failed: {e}")),
    }
}

// ============================================================================
// Logs & Redacted Diagnostics handlers
// ============================================================================

fn parse_log_filter(req: &HttpRequest) -> LogFilter {
    LogFilter {
        source: req.query.get("source").cloned(),
        level: req.query.get("level").cloned(),
        query: req.query.get("q").cloned(),
        since_ms: req.query.get("since").and_then(|s| s.parse().ok()),
        limit: req
            .query
            .get("limit")
            .and_then(|s| s.parse().ok())
            .unwrap_or(500),
    }
}

fn handle_logs_query(req: &HttpRequest, ctx: &ConsoleContext) -> HttpResponse {
    let filter = parse_log_filter(req);
    let mut entries = ctx.logs.query(&filter);

    // Optionally include bounded tail from external system log files when requested
    if filter.source.as_deref() == Some("system") {
        let mut ext =
            tail_external_log_file(Path::new("/run/gamestream/autostart.log"), "system", 150);
        ext.extend(tail_external_log_file(
            Path::new("/run/tailscale/tailscaled.log"),
            "tailscale",
            100,
        ));
        ext.retain(|e| matches_filter(e, &filter));
        entries.extend(ext);
    }

    HttpResponse::json_ok(&serde_json::json!({
        "entries": entries,
        "sources": [
            "all",
            "streamd",
            "stream-capture",
            "usb-gadget",
            "pairing-session",
            "esp32",
            "tailscale",
            "web-console",
            "system"
        ],
    }))
}

fn handle_logs_export(req: &HttpRequest, ctx: &ConsoleContext) -> HttpResponse {
    let filter = parse_log_filter(req);
    let entries = ctx.logs.query(&filter);
    let mut text = String::new();
    for e in entries {
        text.push_str(&format!(
            "[{}] [{}] [{}] ({}) {}\n",
            e.ts_ms,
            e.level.to_uppercase(),
            e.source,
            e.target,
            redact_sensitive(&e.message)
        ));
    }
    let mut resp = HttpResponse::new(200, "OK", "text/plain; charset=utf-8", text.into_bytes());
    resp.set_header(
        "Content-Disposition",
        "attachment; filename=\"gamestream-logs-redacted.txt\"",
    );
    resp.set_header("Cache-Control", "no-store");
    resp
}

async fn handle_diagnostics_export(_req: &HttpRequest, ctx: &ConsoleContext) -> HttpResponse {
    let metrics = ctx.metrics.current().await;
    let hdmi = ctx.preview.status().await;
    let esp32 = ctx.esp32.cached_status().await;
    let session = ctx.server_state.sessions.lock().await.active_details();
    let provider = ctx.network_provider.clone();
    let overlay = tokio::task::spawn_blocking(move || provider.status())
        .await
        .ok();
    let usb = ctx.system.read_usb_gadget_status();
    let logs = ctx.logs.query(&LogFilter {
        limit: 400,
        ..Default::default()
    });

    let report = serde_json::json!({
        "generated_at_unix": now_unix_secs(),
        "redacted": true,
        "version": APP_VERSION,
        "hostname": ctx.server_state.config.hostname,
        "server_uuid": ctx.server_state.server_uuid,
        "ports": {
            "http": ctx.server_state.actual_ports.http,
            "https": ctx.server_state.actual_ports.https,
            "rtsp": ctx.server_state.actual_ports.rtsp,
            "video": ctx.server_state.actual_ports.video,
            "control": ctx.server_state.actual_ports.control,
            "audio": ctx.server_state.actual_ports.audio,
            "web_console": ctx.server_state.config.web_console.port,
        },
        "active_session": session,
        "hdmi": hdmi,
        "esp32": esp32,
        "usb_gadget": usb,
        "upnp": ctx.server_state.upnp_status.snapshot(),
        "overlay": overlay,
        "metrics": metrics,
        "recent_logs": logs,
    });

    let body = serde_json::to_string_pretty(&report).unwrap_or_else(|_| "{}".into());
    let mut resp = HttpResponse::new(
        200,
        "OK",
        "application/json; charset=utf-8",
        redact_sensitive(&body).into_bytes(),
    );
    resp.set_header(
        "Content-Disposition",
        "attachment; filename=\"gamestream-diagnostics-redacted.json\"",
    );
    resp.set_header("Cache-Control", "no-store");
    resp
}

// ============================================================================
// System & Config handlers
// ============================================================================

async fn handle_system_status(ctx: &ConsoleContext) -> HttpResponse {
    let uptime_secs = ctx.server_state.metrics.snapshot().uptime_secs as u64;
    let usb_gadget = ctx.system.read_usb_gadget_status();
    let hdmi = ctx.preview.status().await;
    let esp32 = ctx.esp32.cached_status().await;
    let provider = ctx.network_provider.clone();
    let ts = tokio::task::spawn_blocking(move || provider.status())
        .await
        .ok();
    let operation = ctx.system.current_operation().await;

    let services = vec![
        ServiceEntry {
            id: "streamd",
            name: "GameStream Daemon (streamd)",
            status: if ctx.server_state.is_shutting_down() {
                "stopping".into()
            } else {
                "running".into()
            },
            detail: format!("v{} · uptime {}s", APP_VERSION, uptime_secs),
            controllable: true,
        },
        ServiceEntry {
            id: "hdmi_capture",
            name: "HDMI Capture & Hardware VENC",
            status: hdmi.capture_state.clone(),
            detail: format!(
                "source={} · mode={}",
                ctx.server_state.config.video.source, hdmi.source_mode
            ),
            controllable: true,
        },
        ServiceEntry {
            id: "usb_gadget",
            name: "USB HID Gamepad Gadget",
            status: if usb_gadget.device_present {
                "ready".into()
            } else {
                usb_gadget.udc_state.clone()
            },
            detail: format!(
                "sink={} · dev={}",
                usb_gadget.configured_sink, usb_gadget.device_path
            ),
            controllable: false,
        },
        ServiceEntry {
            id: "esp32_waker",
            name: "ESP32 BLE Wake Module",
            status: format!("{:?}", esp32.state).to_ascii_lowercase(),
            detail: esp32.ip.clone().unwrap_or_else(|| "not paired".into()),
            controllable: true,
        },
        ServiceEntry {
            id: "tailscale",
            name: "Tailscale Overlay Network",
            status: ts
                .as_ref()
                .map(|t| t.backend_state.clone())
                .unwrap_or_else(|| "unknown".into()),
            detail: ts
                .as_ref()
                .and_then(|t| t.virtual_ips.first().cloned())
                .unwrap_or_else(|| "not connected".into()),
            controllable: true,
        },
    ];

    let resp = SystemStatusResponse {
        version: APP_VERSION,
        hostname: ctx.server_state.config.hostname.clone(),
        server_uuid: ctx.server_state.server_uuid.clone(),
        uptime_secs,
        config_path: ctx.system.config_path().map(|p| p.display().to_string()),
        config_writable: ctx.system.config_path().is_some(),
        usb_gadget,
        services,
        operation,
    };
    HttpResponse::json_ok(&resp)
}

#[derive(Deserialize)]
struct SystemActionPayload {
    action: String,
    #[serde(default)]
    confirm: bool,
}

async fn handle_system_action(req: &HttpRequest, ctx: &ConsoleContext) -> HttpResponse {
    if let Err(e) = ctx.auth.check_sensitive_rate_limit(req.peer_addr.ip()) {
        return map_auth_error(e);
    }
    let Ok(payload) = serde_json::from_slice::<SystemActionPayload>(&req.body) else {
        return HttpResponse::error_json(400, "invalid_json", "Expected action and confirm");
    };
    if !payload.confirm {
        return HttpResponse::error_json(
            400,
            "confirmation_required",
            "System control actions require explicit confirm: true",
        );
    }

    match payload.action.as_str() {
        "restart_gamestream" => match ctx.system.restart_gamestream().await {
            Ok(op) => HttpResponse::json_ok(&op),
            Err(e) => HttpResponse::error_json(409, "operation_failed", e),
        },
        "reinit_hdmi" => match ctx.preview.reinit_capture().await {
            Ok(msg) => HttpResponse::json_ok(&serde_json::json!({
                "phase": "succeeded",
                "action": "reinit_hdmi",
                "message": msg,
            })),
            Err(e) => HttpResponse::error_json(500, "hdmi_reinit_failed", e),
        },
        "reboot_device" => match ctx.system.reboot_device().await {
            Ok(op) => HttpResponse::json_ok(&op),
            Err(e) => HttpResponse::error_json(400, "reboot_failed", e),
        },
        other => HttpResponse::error_json(
            400,
            "unknown_action",
            format!("Unsupported system action `{other}`"),
        ),
    }
}

async fn handle_system_config_save(req: &HttpRequest, ctx: &ConsoleContext) -> HttpResponse {
    if let Err(e) = ctx.auth.check_sensitive_rate_limit(req.peer_addr.ip()) {
        return map_auth_error(e);
    }
    let Ok(dto) = serde_json::from_slice::<EditableConfigDto>(&req.body) else {
        return HttpResponse::error_json(400, "invalid_json", "Invalid configuration payload");
    };
    match ctx.system.save_editable_config(&dto) {
        Ok(saved) => {
            let _ = ctx.esp32.set_wake_post_tap(&saved.wake_post_tap).await;
            ctx.esp32
                .set_wake_claim_extra_tap(saved.wake_claim_extra_tap)
                .await;
            ctx.server_state.set_encrypt_video(saved.encrypt_video);
            HttpResponse::json_ok(&serde_json::json!({
                "ok": true,
                "config": saved,
                "restart_required": true,
                "message": "Configuration saved atomically (video encryption & wake A-tap applied immediately; restart GameStream for port/pipeline changes)",
            }))
        }
        Err(e) => HttpResponse::error_json(400, "config_validation_failed", e),
    }
}

// ============================================================================
// SSE real-time streams (State & Logs)
// ============================================================================

async fn handle_sse_state<S: AsyncWrite + Unpin>(
    mut stream: S,
    ctx: Arc<ConsoleContext>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    send_sse_headers(&mut stream).await?;
    ctx.metrics.add_watcher();
    let _guard = WatcherGuard {
        metrics: ctx.metrics.clone(),
    };

    let interval_ms = ctx
        .server_state
        .config
        .web_console
        .metrics_interval_ms
        .clamp(500, 5_000);
    let mut ticker = tokio::time::interval(Duration::from_millis(interval_ms));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = ticker.tick() => {
                let sample = ctx.metrics.current().await;
                let session = ctx.server_state.sessions.lock().await.active_details();
                let pending_pin = ctx.server_state.pin_broker.pending_request().await;
                let hdmi = ctx.preview.status().await;
                ctx.esp32
                    .maybe_trigger_background_poll(Duration::from_secs(15))
                    .await;
                let esp32 = ctx.esp32.cached_status().await;
                let payload = serde_json::json!({
                    "metrics": sample,
                    "active_session": session,
                    "pending_pin_request": pending_pin,
                    "hdmi": hdmi,
                    "esp32": esp32,
                });
                if send_sse_event(&mut stream, "state", &payload.to_string()).await.is_err() {
                    break;
                }
            }
        }
    }
    Ok(())
}

struct WatcherGuard {
    metrics: Arc<MetricsCollector>,
}

impl Drop for WatcherGuard {
    fn drop(&mut self) {
        self.metrics.remove_watcher();
    }
}

async fn handle_sse_logs<S: AsyncWrite + Unpin>(
    mut stream: S,
    req: HttpRequest,
    ctx: Arc<ConsoleContext>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    send_sse_headers(&mut stream).await?;
    let filter = parse_log_filter(&req);
    let mut rx = ctx.logs.subscribe();
    let mut keepalive = tokio::time::interval(Duration::from_secs(15));
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = keepalive.tick() => {
                if send_sse_keepalive(&mut stream).await.is_err() {
                    break;
                }
            }
            ev = rx.recv() => {
                match ev {
                    Ok(entry) => {
                        if matches_filter(&entry, &filter) {
                            let json = serde_json::to_string(&entry).unwrap_or_default();
                            if send_sse_event(&mut stream, "log", &json).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        let note = serde_json::json!({ "skipped": skipped }).to_string();
                        if send_sse_event(&mut stream, "lagged", &note).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
    Ok(())
}

// ============================================================================
// WebSocket HDMI fMP4 Live Preview stream
// ============================================================================

async fn handle_hdmi_preview_ws<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    mut stream: S,
    req: HttpRequest,
    ctx: Arc<ConsoleContext>,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), String> {
    let want_audio = req
        .query
        .get("audio")
        .map(|v| v == "1" || v == "true")
        .unwrap_or(false);

    let (viewer_id, mut rx) = match ctx.preview.subscribe(want_audio).await {
        Ok(pair) => pair,
        Err(e) => {
            return write_and_close(
                &mut stream,
                HttpResponse::error_json(503, "preview_unavailable", e),
            )
            .await;
        }
    };

    struct PreviewGuard {
        hub: Arc<PreviewHub>,
        input: Arc<WebInputController>,
        id: u64,
        cleaned_up: bool,
    }
    impl Drop for PreviewGuard {
        fn drop(&mut self) {
            if !self.cleaned_up {
                self.input.release_for_viewer_sync(self.id);
                self.hub.unsubscribe(self.id);
            }
        }
    }
    let mut guard = PreviewGuard {
        hub: ctx.preview.clone(),
        input: ctx.input.clone(),
        id: viewer_id,
        cleaned_up: false,
    };

    upgrade_websocket(&mut stream, &req).await?;
    info!(viewer_id, want_audio, "HDMI preview WebSocket connected");

    // Send initial metadata JSON text frame
    let init_status = ctx.preview.status().await;
    let meta_json = serde_json::json!({
        "type": "status",
        "hdmi": init_status,
    })
    .to_string();
    ws_write_frame(&mut stream, 0x01, meta_json.as_bytes()).await?;

    let (mut reader, mut writer) = tokio::io::split(stream);
    // Dedicated cancel-safe reader task: `ws_read_message` uses multiple `read_exact` calls,
    // so polling it directly inside `tokio::select!` alongside 60fps `rx.recv()` would cancel
    // partial reads and drop browser Close / input frames!
    let (ws_in_tx, mut ws_in_rx) = tokio::sync::mpsc::channel::<WsMessage>(16);
    let reader_task = tokio::spawn(async move {
        loop {
            match ws_read_message(&mut reader).await {
                Ok(WsMessage::Close) => {
                    let _ = ws_in_tx.send(WsMessage::Close).await;
                    break;
                }
                Ok(msg) => {
                    if ws_in_tx.send(msg).await.is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    const WS_PING_INTERVAL: Duration = Duration::from_secs(5);
    const WS_PONG_TIMEOUT: Duration = Duration::from_secs(12);
    let mut last_client_activity = tokio::time::Instant::now();
    let mut ping_ticker = tokio::time::interval_at(
        tokio::time::Instant::now() + WS_PING_INTERVAL,
        WS_PING_INTERVAL,
    );
    ping_ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            biased;
            _ = shutdown.changed() => {
                let _ = ws_write_frame(&mut writer, 0x08, &[]).await;
                break;
            }
            incoming = ws_in_rx.recv() => {
                match incoming {
                    None | Some(WsMessage::Close) => {
                        let _ = ws_write_frame(&mut writer, 0x08, &[]).await;
                        break;
                    }
                    Some(WsMessage::Ping(p)) => {
                        last_client_activity = tokio::time::Instant::now();
                        if ws_write_frame(&mut writer, 0x0A, &p).await.is_err() {
                            break;
                        }
                    }
                    Some(WsMessage::Text(txt)) => {
                        last_client_activity = tokio::time::Instant::now();
                        if let Ok(cmd) = serde_json::from_str::<serde_json::Value>(&txt) {
                            if cmd.get("stop").and_then(|v| v.as_bool()).unwrap_or(false) {
                                let _ = ws_write_frame(&mut writer, 0x08, &[]).await;
                                break;
                            }
                            if let Some(audio_on) = cmd.get("audio").and_then(|v| v.as_bool()) {
                                ctx.preview.set_viewer_audio(viewer_id, audio_on);
                            }
                            if let Some(input_val) = cmd.get("input") {
                                match serde_json::from_value::<WebGamepadInput>(input_val.clone()) {
                                    Ok(parsed) => {
                                        if let Err(err) =
                                            ctx.input.apply_ws_state(viewer_id, &parsed).await
                                        {
                                            let msg = serde_json::json!({
                                                "type": "input_error",
                                                "message": err,
                                            })
                                            .to_string();
                                            let _ =
                                                ws_write_frame(&mut writer, 0x01, msg.as_bytes())
                                                    .await;
                                        }
                                    }
                                    Err(e) => {
                                        let msg = serde_json::json!({
                                            "type": "input_error",
                                            "message": format!("Invalid input payload: {e}"),
                                        })
                                        .to_string();
                                        let _ = ws_write_frame(&mut writer, 0x01, msg.as_bytes())
                                            .await;
                                    }
                                }
                            } else if let Some(tap_btn) =
                                cmd.get("input_tap").and_then(|v| v.as_str())
                            {
                                let duration_ms = cmd
                                    .get("duration_ms")
                                    .and_then(|v| v.as_u64())
                                    .unwrap_or(90);
                                let input_ctrl = ctx.input.clone();
                                let btn_owned = tap_btn.to_string();
                                tokio::spawn(async move {
                                    let _ = input_ctrl.tap_button(&btn_owned, duration_ms).await;
                                });
                            } else if cmd
                                .get("input_reset")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false)
                            {
                                ctx.input.release_for_viewer(viewer_id).await;
                            }
                        }
                    }
                    Some(WsMessage::Pong(_) | WsMessage::Binary(_)) => {
                        last_client_activity = tokio::time::Instant::now();
                    }
                }
            }
            _ = ping_ticker.tick() => {
                if last_client_activity.elapsed() > WS_PONG_TIMEOUT {
                    warn!(viewer_id, "HDMI preview WebSocket client heartbeat timed out; releasing preview");
                    let _ = ws_write_frame(&mut writer, 0x08, &[]).await;
                    break;
                }
                if ws_write_frame(&mut writer, 0x09, b"hb").await.is_err() {
                    break;
                }
            }
            maybe_frame = rx.recv() => {
                let Some(frame) = maybe_frame else { break; };
                match &frame {
                    PreviewStreamFrame::StatusNotice(msg) => {
                        let text = serde_json::json!({
                            "type": "notice",
                            "message": msg,
                            "hdmi": ctx.preview.status().await,
                        }).to_string();
                        if ws_write_frame(&mut writer, 0x01, text.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                    _ => {
                        if let Some(bin) = frame.encode_ws_binary() {
                            if ws_write_frame(&mut writer, 0x02, &bin).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    reader_task.abort();
    guard.cleaned_up = true;
    ctx.input.release_for_viewer(viewer_id).await;
    ctx.preview.unsubscribe_async(viewer_id).await;
    info!(viewer_id, "HDMI preview WebSocket closed");
    Ok(())
}

#[derive(Deserialize)]
struct WebRtcOfferPayload {
    sdp: String,
    #[serde(default)]
    audio: bool,
}

async fn handle_hdmi_webrtc_offer(
    req: &HttpRequest,
    ctx: &ConsoleContext,
    shutdown: watch::Receiver<bool>,
) -> HttpResponse {
    let Ok(payload) = serde_json::from_slice::<WebRtcOfferPayload>(&req.body) else {
        return HttpResponse::error_json(400, "invalid_json", "Expected {\"sdp\":\"...\"}");
    };
    match ctx
        .webrtc
        .accept_offer(&payload.sdp, payload.audio, shutdown)
        .await
    {
        Ok(ans) => HttpResponse::json_ok(&ans),
        Err(WebRtcOfferError::BadRequest(msg)) => {
            HttpResponse::error_json(400, "webrtc_bad_offer", msg)
        }
        Err(WebRtcOfferError::CodecFallback(msg)) => {
            HttpResponse::error_json(409, "webrtc_hevc_fallback", msg)
        }
        Err(WebRtcOfferError::Unavailable(msg)) => {
            HttpResponse::error_json(503, "preview_unavailable", msg)
        }
        Err(WebRtcOfferError::Internal(msg)) => {
            HttpResponse::error_json(500, "webrtc_internal_error", msg)
        }
    }
}

#[derive(Deserialize)]
struct HdmiInputTapPayload {
    button: String,
    #[serde(default)]
    duration_ms: Option<u64>,
}

async fn handle_hdmi_input_tap(req: &HttpRequest, ctx: &ConsoleContext) -> HttpResponse {
    let Ok(payload) = serde_json::from_slice::<HdmiInputTapPayload>(&req.body) else {
        return HttpResponse::error_json(400, "invalid_json", "Expected {\"button\":\"a\"}");
    };
    let duration_ms = payload.duration_ms.unwrap_or(90);
    match ctx.input.tap_button(&payload.button, duration_ms).await {
        Ok(msg) => HttpResponse::json_ok(&serde_json::json!({
            "ok": true,
            "message": msg,
            "sink": ctx.input.sink_name(),
        })),
        Err(e) => HttpResponse::error_json(409, "hdmi_input_failed", e),
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
