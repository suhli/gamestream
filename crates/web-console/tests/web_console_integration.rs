//! End-to-end integration tests for the embedded Web Management Console.

use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;

use backend_test::AssertInputSink;
use gamestream_protocol::crypto::ServerIdentity;
use gamestream_protocol::pairing::PairedClient;
use gamestream_server::{start_server, ServerConfig, TestBackendFactory};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use web_console::logs::LogBuffer;
use web_console::network::{
    NetworkProvider, OverlayAction, OverlayActionResult, OverlayNetworkStatus, OverlayPeer,
};
use web_console::{start_web_console, WebConsoleOptions};

struct MockTailscaleProvider;

impl NetworkProvider for MockTailscaleProvider {
    fn id(&self) -> &'static str {
        "tailscale"
    }

    fn display_name(&self) -> &'static str {
        "Tailscale"
    }

    fn status(&self) -> OverlayNetworkStatus {
        OverlayNetworkStatus {
            provider_id: "tailscale".into(),
            display_name: "Tailscale".into(),
            installed: true,
            running: true,
            backend_state: "Running".into(),
            version: Some("1.78.0-mock".into()),
            virtual_ips: vec!["100.88.1.10".into()],
            magic_dns_name: Some("picokvm.mock.ts.net".into()),
            tailnet_name: Some("mock.ts.net".into()),
            self_hostname: Some("picokvm".into()),
            self_relay: Some("hkg".into()),
            auth_url: None,
            peers: vec![OverlayPeer {
                id: "peer-1".into(),
                hostname: "macbook".into(),
                dns_name: Some("macbook.mock.ts.net".into()),
                ips: vec!["100.88.1.20".into()],
                online: true,
                active: true,
                connection_mode: "direct".into(),
                relay: Some("hkg".into()),
                cur_addr: Some("192.168.1.50:41641".into()),
                rx_bytes: 4096,
                tx_bytes: 8192,
                last_seen: None,
            }],
            last_error: None,
        }
    }

    fn perform_action(&self, action: OverlayAction) -> Result<OverlayActionResult, String> {
        Ok(OverlayActionResult {
            ok: true,
            action: format!("{action:?}").to_ascii_lowercase(),
            message: "mock action ok".into(),
            auth_url: None,
            status: self.status(),
        })
    }
}

struct RawResp {
    status: u16,
    headers: String,
    body: Vec<u8>,
}

impl RawResp {
    fn body_str(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    fn cookie_value(&self, name: &str) -> Option<String> {
        for line in self.headers.lines() {
            if line.to_ascii_lowercase().starts_with("set-cookie:") {
                let rest = line.split_once(':')?.1.trim();
                if let Some(after) = rest.strip_prefix(&format!("{name}=")) {
                    return Some(after.split(';').next().unwrap_or("").to_string());
                }
            }
        }
        None
    }
}

async fn send_http(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> RawResp {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .expect("connect web console");
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    ));
    stream.write_all(req.as_bytes()).await.unwrap();
    if !body.is_empty() {
        stream.write_all(body).await.unwrap();
    }
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or(raw.len());
    let hdr_text = String::from_utf8_lossy(&raw[..split]).into_owned();
    let status = hdr_text
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let body_bytes = if split + 4 <= raw.len() {
        raw[split + 4..].to_vec()
    } else {
        Vec::new()
    };
    RawResp {
        status,
        headers: hdr_text,
        body: body_bytes,
    }
}

#[tokio::test]
async fn web_console_end_to_end_auth_csrf_api_diagnostics_and_preview_ws() {
    let tmp_dir = std::env::temp_dir().join(format!("gs-web-integ-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let cfg_path = tmp_dir.join("streamd.toml");

    let mut cfg = ServerConfig {
        hostname: "PicoKVM-WebTest".into(),
        bind_addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
        advertise_ip: Some(Ipv4Addr::LOCALHOST),
        http_port: 0,
        https_port: 0,
        rtsp_port: 0,
        video_port: 0,
        control_port: 0,
        audio_port: 0,
        mdns_enabled: false,
        data_dir: tmp_dir.join("data"),
        ..Default::default()
    };
    cfg.web_console.enabled = true;
    cfg.web_console.bind_addr = IpAddr::V4(Ipv4Addr::LOCALHOST);
    cfg.web_console.port = 0; // Ephemeral port for test isolation
    cfg.web_console.waker_conf_path = tmp_dir.join("waker.conf");
    std::fs::write(&cfg_path, cfg.to_toml_string().unwrap()).unwrap();

    let factory =
        Arc::new(TestBackendFactory::new(Arc::new(AssertInputSink::new())).with_pacing(false));
    let server = start_server(cfg, factory).await.expect("start server");

    let log_buf = LogBuffer::new(200);
    log_buf.push(
        "warn",
        "esp32",
        "web_console::test",
        "sample alert WAKER_TOKEN=topsecret123456 tskey-auth-secret999",
    );

    let web = start_web_console(
        server.state.clone(),
        WebConsoleOptions {
            config_path: Some(cfg_path.clone()),
            log_buffer: Some(log_buf),
            network_provider: Some(Arc::new(MockTailscaleProvider)),
            hardware_sensors: None,
        },
    )
    .await
    .expect("start web console");
    let port = web.local_addr.port();

    // 1. Public health & static SPA serving + gzip + security headers
    let h = send_http(port, "GET", "/api/v1/health", &[], &[]).await;
    assert_eq!(h.status, 200);
    assert!(h.body_str().contains("\"initialized\":false"));
    assert!(h.headers.contains("X-Content-Type-Options: nosniff"));
    assert!(h.headers.contains("Content-Security-Policy:"));

    let root = send_http(port, "GET", "/", &[("Accept-Encoding", "gzip")], &[]).await;
    assert_eq!(root.status, 200);
    assert!(root.headers.to_ascii_lowercase().contains("text/html"));

    // 2. Unauthenticated access to protected routes must return 401
    let unauth = send_http(port, "GET", "/api/v1/overview", &[], &[]).await;
    assert_eq!(unauth.status, 401);
    let unauth_ws = send_http(
        port,
        "GET",
        "/api/v1/hdmi/preview/ws",
        &[
            ("Upgrade", "websocket"),
            ("Connection", "Upgrade"),
            ("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ=="),
            ("Sec-WebSocket-Version", "13"),
        ],
        &[],
    )
    .await;
    assert_eq!(unauth_ws.status, 401);

    // 3. First-time admin setup (no default password)
    let setup_body = br#"{"username":"admin","password":"SuperSecurePassword!2026"}"#;
    let setup = send_http(
        port,
        "POST",
        "/api/v1/auth/setup",
        &[("Content-Type", "application/json")],
        setup_body,
    )
    .await;
    assert_eq!(setup.status, 200);
    let cookie = setup
        .cookie_value("gs_web_session")
        .expect("session cookie set");
    let setup_json: serde_json::Value = serde_json::from_str(&setup.body_str()).unwrap();
    let csrf = setup_json["csrf_token"].as_str().unwrap().to_string();
    let cookie_hdr = format!("gs_web_session={cookie}");

    // Duplicate setup rejected with 409
    let dup = send_http(
        port,
        "POST",
        "/api/v1/auth/setup",
        &[("Content-Type", "application/json")],
        setup_body,
    )
    .await;
    assert_eq!(dup.status, 409);

    // 4. CSRF enforcement on state-changing endpoint
    let no_csrf = send_http(
        port,
        "POST",
        "/api/v1/clients/pin",
        &[
            ("Cookie", &cookie_hdr),
            ("Content-Type", "application/json"),
        ],
        br#"{"pin":"1234"}"#,
    )
    .await;
    assert_eq!(no_csrf.status, 403);

    // Valid CSRF submits PIN and unblocks PinBroker
    let with_csrf = send_http(
        port,
        "POST",
        "/api/v1/clients/pin",
        &[
            ("Cookie", &cookie_hdr),
            ("X-CSRF-Token", &csrf),
            ("Content-Type", "application/json"),
        ],
        br#"{"pin":"4829"}"#,
    )
    .await;
    assert_eq!(with_csrf.status, 200);
    let got_pin = server
        .state
        .pin_broker
        .wait_for_pin(Duration::from_secs(1))
        .await;
    assert_eq!(got_pin.as_deref(), Some("4829"));

    // 5. Add paired client -> list -> revoke via Web API
    let cid = ServerIdentity::generate_rsa2048("Moonlight-iPad").unwrap();
    server
        .state
        .paired_clients
        .lock()
        .await
        .add_client(PairedClient {
            unique_id: "ipad-uid-1".into(),
            name: "iPad Pro".into(),
            cert_fingerprint: cid.fingerprint_hex(),
            cert_pem: cid.cert_pem.clone(),
            paired_at_unix: Some(1_700_000_000),
            last_connected_at_unix: None,
        })
        .unwrap();

    let clients = send_http(
        port,
        "GET",
        "/api/v1/clients",
        &[("Cookie", &cookie_hdr)],
        &[],
    )
    .await;
    assert_eq!(clients.status, 200);
    assert!(clients.body_str().contains("iPad Pro"));
    assert!(!clients.body_str().contains("BEGIN PRIVATE KEY"));

    let revoke = send_http(
        port,
        "DELETE",
        &format!("/api/v1/clients/{}", cid.fingerprint_hex()),
        &[("Cookie", &cookie_hdr), ("X-CSRF-Token", &csrf)],
        &[],
    )
    .await;
    assert_eq!(revoke.status, 200);
    assert!(revoke.body_str().contains("\"removed\":true"));

    // 6. Overview, Network (mock Tailscale), Metrics, and Redacted Diagnostics
    assert_eq!(web.context.metrics.watcher_count(), 0); // Lazy when idle!
    let ov = send_http(
        port,
        "GET",
        "/api/v1/overview",
        &[("Cookie", &cookie_hdr)],
        &[],
    )
    .await;
    assert_eq!(ov.status, 200);
    assert!(ov.body_str().contains("PicoKVM-WebTest"));

    let net = send_http(
        port,
        "GET",
        "/api/v1/network/status",
        &[("Cookie", &cookie_hdr)],
        &[],
    )
    .await;
    assert_eq!(net.status, 200);
    assert!(net.body_str().contains("100.88.1.10"));
    assert!(net.body_str().contains("\"upnp_mapped\":false"));

    let diag = send_http(
        port,
        "GET",
        "/api/v1/diagnostics/export",
        &[("Cookie", &cookie_hdr)],
        &[],
    )
    .await;
    assert_eq!(diag.status, 200);
    let diag_str = diag.body_str();
    assert!(diag_str.contains("\"redacted\": true"));
    assert!(!diag_str.contains("topsecret123456"));
    assert!(!diag_str.contains("secret999"));

    // 7. Config read + validation rejection + atomic validated write
    let cfg_get = send_http(
        port,
        "GET",
        "/api/v1/system/config",
        &[("Cookie", &cookie_hdr)],
        &[],
    )
    .await;
    assert_eq!(cfg_get.status, 200);
    let mut cfg_json: serde_json::Value = serde_json::from_str(&cfg_get.body_str()).unwrap();
    // Port 0 (< 1024) must be rejected by config validator
    let invalid_body = serde_json::to_vec(&cfg_json["config"]).unwrap();
    let cfg_bad = send_http(
        port,
        "PUT",
        "/api/v1/system/config",
        &[
            ("Cookie", &cookie_hdr),
            ("X-CSRF-Token", &csrf),
            ("Content-Type", "application/json"),
        ],
        &invalid_body,
    )
    .await;
    assert_eq!(cfg_bad.status, 400);

    // Valid config update persists atomically AND hot-applies encrypt_video immediately
    assert!(server.state.encrypt_video());
    cfg_json["config"]["web_console_port"] = serde_json::json!(8080);
    cfg_json["config"]["video_bitrate_kbps"] = serde_json::json!(18000);
    cfg_json["config"]["encrypt_video"] = serde_json::json!(false);
    let save_body = serde_json::to_vec(&cfg_json["config"]).unwrap();
    let cfg_put = send_http(
        port,
        "PUT",
        "/api/v1/system/config",
        &[
            ("Cookie", &cookie_hdr),
            ("X-CSRF-Token", &csrf),
            ("Content-Type", "application/json"),
        ],
        &save_body,
    )
    .await;
    assert_eq!(cfg_put.status, 200);
    assert!(!server.state.encrypt_video());
    let reloaded = ServerConfig::from_toml_file(&cfg_path).unwrap();
    assert_eq!(reloaded.video.bitrate_kbps, 18000);
    assert_eq!(reloaded.web_console.port, 8080);
    assert!(!reloaded.video.encrypt_video);

    // 8. Live HDMI fMP4 WebSocket preview (receives status + fMP4 init/media frames, cleans up on close)
    let mut ws_stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .unwrap();
    let ws_req = format!(
        "GET /api/v1/hdmi/preview/ws?audio=0 HTTP/1.1\r\n\
         Host: 127.0.0.1:{port}\r\n\
         Cookie: {cookie_hdr}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n"
    );
    ws_stream.write_all(ws_req.as_bytes()).await.unwrap();

    let mut ws_buf = vec![0u8; 4096];
    let n = tokio::time::timeout(Duration::from_secs(3), ws_stream.read(&mut ws_buf))
        .await
        .expect("WS upgrade timeout")
        .unwrap();
    let resp_head = String::from_utf8_lossy(&ws_buf[..n]);
    assert!(resp_head.starts_with("HTTP/1.1 101 Switching Protocols"));
    assert!(resp_head.contains("Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo="));

    // Read a few binary fMP4 preview frames from the synthetic backend
    let mut saw_binary = false;
    for _ in 0..10 {
        let mut chunk = vec![0u8; 8192];
        if let Ok(Ok(m)) =
            tokio::time::timeout(Duration::from_secs(2), ws_stream.read(&mut chunk)).await
        {
            if m > 2 && chunk[..m].windows(4).any(|w| w == b"ftyp" || w == b"moof") {
                saw_binary = true;
                break;
            }
        }
    }
    assert!(
        saw_binary,
        "expected fMP4 ftyp/moof packets over preview WebSocket"
    );

    // Close WebSocket and confirm viewer count returns to 0 and standalone capture goes idle
    drop(ws_stream);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let hdmi_st = web.context.preview.status().await;
    assert_eq!(hdmi_st.preview_viewers, 0);
    assert_eq!(hdmi_st.source_mode, "idle");

    // 8b. WebRTC ICE-lite SDP Offer -> Answer & explicit stop releases viewer cleanly
    let offer_sdp = {
        str0m::crypto::from_feature_flags().install_process_default();
        let mut client = str0m::RtcConfig::new()
            .clear_codecs()
            .enable_h264(true)
            .enable_opus(true, false)
            .build(std::time::Instant::now());
        client.add_local_candidate(
            str0m::Candidate::host("127.0.0.1:42000".parse().unwrap(), "udp").unwrap(),
        );
        let mut change = client.sdp_api();
        change.add_media(
            str0m::media::MediaKind::Video,
            str0m::media::Direction::RecvOnly,
            None,
            None,
            None,
        );
        change.add_media(
            str0m::media::MediaKind::Audio,
            str0m::media::Direction::RecvOnly,
            None,
            None,
            None,
        );
        let _ = change.add_channel("control".into());
        let (offer, _) = change.apply().unwrap();
        offer.to_sdp_string()
    };
    let offer_body = serde_json::to_vec(&serde_json::json!({
        "sdp": offer_sdp,
        "audio": false
    }))
    .unwrap();
    let rtc_resp = send_http(
        port,
        "POST",
        "/api/v1/hdmi/preview/webrtc/offer",
        &[
            ("Cookie", &cookie_hdr),
            ("X-CSRF-Token", &csrf),
            ("Content-Type", "application/json"),
        ],
        &offer_body,
    )
    .await;
    assert_eq!(rtc_resp.status, 200);
    let rtc_json: serde_json::Value = serde_json::from_str(&rtc_resp.body_str()).unwrap();
    let rtc_sid = rtc_json["session_id"].as_str().unwrap().to_string();
    let ans_sdp = rtc_json["sdp"].as_str().unwrap();
    assert!(ans_sdp.contains("a=ice-lite"));
    assert!(ans_sdp.contains("H264/90000"));

    let hdmi_rtc = web.context.preview.status().await;
    assert_eq!(hdmi_rtc.preview_viewers, 1);

    let stop_resp = send_http(
        port,
        "POST",
        &format!("/api/v1/hdmi/preview/webrtc/{rtc_sid}/stop"),
        &[("Cookie", &cookie_hdr), ("X-CSRF-Token", &csrf)],
        b"{}",
    )
    .await;
    assert_eq!(stop_resp.status, 200);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let hdmi_after_rtc = web.context.preview.status().await;
    assert_eq!(hdmi_after_rtc.preview_viewers, 0);
    assert_eq!(hdmi_after_rtc.source_mode, "idle");

    // 9. UPnP mappings must NEVER include web_console port
    let upnp_specs = gamestream_server::upnp::build_gamestream_mappings(&server.ports(), "test");
    assert!(upnp_specs.iter().all(|s| s.port != port));

    web.shutdown().await;
    server.shutdown().await;
    let _ = std::fs::remove_dir_all(&tmp_dir);
}
