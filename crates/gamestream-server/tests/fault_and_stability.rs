//! Fault recovery, abnormal client timeout reset, H.265 mode, and sustained streaming stability tests.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use backend_test::{AssertInputSink, NetworkFaultProfile};
use gamestream_protocol::control::{ptype, ControlCodec};
use gamestream_protocol::crypto::ServerIdentity;
use gamestream_protocol::enet::EnetServer;
use gamestream_protocol::pairing::PairedClient;
use gamestream_protocol::xml::extract_xml_tag;
use gamestream_server::tls::build_pinned_client_tls_config;
use gamestream_server::{start_server, ServerConfig, TestBackendFactory};
use input_core::{GamepadButtons, GamepadState};
use media_core::VideoCodec;
use rustls_pki_types::ServerName;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio_rustls::TlsConnector;

async fn https_get(port: u16, connector: &TlsConnector, path_and_query: &str) -> (u16, String) {
    let tcp = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .unwrap();
    let sni = ServerName::try_from("localhost").unwrap().to_owned();
    let mut tls = connector.connect(sni, tcp).await.unwrap();
    let req =
        format!("GET {path_and_query} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    tls.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    tls.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8_lossy(&buf).into_owned();
    let status = text
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default();
    (status, body)
}

async fn rtsp_exchange(stream: &mut TcpStream, msg: &str) -> String {
    stream.write_all(msg.as_bytes()).await.unwrap();
    let mut buf = vec![0u8; 4096];
    let n = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut buf))
        .await
        .unwrap()
        .unwrap();
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

#[tokio::test]
async fn h265_fault_recovery_and_abnormal_client_timeout_resets_gamepad() {
    let tmp_dir = std::env::temp_dir().join(format!("gs_fault_{}", uuid::Uuid::new_v4()));
    let assert_sink = Arc::new(AssertInputSink::new());

    let mut cfg = ServerConfig {
        hostname: "PicoKVM-FaultTest".into(),
        bind_addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
        advertise_ip: Some(Ipv4Addr::LOCALHOST),
        http_port: 0,
        https_port: 0,
        rtsp_port: 0,
        video_port: 0,
        control_port: 0,
        audio_port: 0,
        mdns_enabled: false,
        data_dir: tmp_dir.clone(),
        // Short 2-second timeout to verify abnormal client drop cleanup quickly
        session_timeout_secs: 2,
        test_faults: NetworkFaultProfile {
            loss_rate: 0.10,
            base_delay_ms: 0,
            jitter_ms: 0,
            seed: 7,
        },
        ..Default::default()
    };
    cfg.video.codec = VideoCodec::H265;
    cfg.video.enable_h265 = true;
    cfg.video.fps = 60;
    cfg.audio.source = "unavailable".into(); // Verify graceful audio degradation

    // Inject video source disconnect every 15 frames
    let factory = Arc::new(
        TestBackendFactory::new(assert_sink.clone())
            .with_pacing(false)
            .with_video_disconnect_fault(15),
    );
    let handle = start_server(cfg, factory).await.expect("start server");
    let ports = handle.ports();

    // Pre-register a paired client directly in store for focused fault-recovery testing
    let client_id = ServerIdentity::generate_rsa2048("FaultClient").unwrap();
    handle
        .state
        .paired_clients
        .lock()
        .await
        .add_client(PairedClient {
            unique_id: "fault-c1".into(),
            name: "fault".into(),
            cert_fingerprint: client_id.fingerprint_hex(),
            cert_pem: client_id.cert_pem.clone(),
            paired_at_unix: None,
            last_connected_at_unix: None,
        })
        .unwrap();

    let tls = TlsConnector::from(
        build_pinned_client_tls_config(&client_id, handle.state.identity.cert_der.clone()).unwrap(),
    );

    let rikey = [0x22u8; 16];
    let (st, body) = https_get(
        ports.https,
        &tls,
        &format!(
            "/launch?uniqueid=fault-c1&appid=1&mode=1920x1080x60&rikey={}&rikeyid=1",
            hex::encode(rikey)
        ),
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(extract_xml_tag(&body, "gamesession"), Some("1"));

    // Negotiate H.265 (bitStreamFormat:1)
    let mut rtsp = TcpStream::connect((Ipv4Addr::LOCALHOST, ports.rtsp))
        .await
        .unwrap();
    let ann_sdp = "\
a=x-nv-video[0].clientViewportWd:1920\r\n\
a=x-nv-video[0].clientViewportHt:1080\r\n\
a=x-nv-video[0].maxFPS:60\r\n\
a=x-nv-video[0].packetSize:1024\r\n\
a=x-nv-vqos[0].bw.maximumBitrateKbps:10000\r\n\
a=x-nv-vqos[0].bitStreamFormat:1\r\n\
a=x-nv-vqos[0].fec.enable:1\r\n\
a=x-ss-general.encryptionEnabled:5\r\n";
    let ann_req = format!(
        "ANNOUNCE streamid=control/13/0 RTSP/1.0\r\nCSeq: 1\r\nContent-Length: {}\r\n\r\n{}",
        ann_sdp.len(),
        ann_sdp
    );
    assert!(rtsp_exchange(&mut rtsp, &ann_req)
        .await
        .starts_with("RTSP/1.0 200 OK"));
    assert!(
        rtsp_exchange(&mut rtsp, "PLAY / RTSP/1.0\r\nCSeq: 2\r\n\r\n")
            .await
            .starts_with("RTSP/1.0 200 OK")
    );

    // Ping video + audio and connect control with held-down button
    let v_sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let a_sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let c_sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    v_sock
        .send_to(
            b"PING",
            SocketAddr::from((Ipv4Addr::LOCALHOST, ports.video)),
        )
        .await
        .unwrap();
    a_sock
        .send_to(
            b"PING",
            SocketAddr::from((Ipv4Addr::LOCALHOST, ports.audio)),
        )
        .await
        .unwrap();

    let ctrl_dst = SocketAddr::from((Ipv4Addr::LOCALHOST, ports.control));
    c_sock
        .send_to(&EnetServer::build_client_connect_datagram(99, 4), ctrl_dst)
        .await
        .unwrap();
    let mut tmp = [0u8; 2048];
    let _ = tokio::time::timeout(Duration::from_secs(2), c_sock.recv_from(&mut tmp)).await;

    let held_pad = GamepadState {
        controller_index: 0,
        connected: true,
        buttons: GamepadButtons(GamepadButtons::X | GamepadButtons::START),
        left_trigger: 255,
        right_trigger: 255,
        left_stick_x: 32767,
        left_stick_y: 32767,
        right_stick_x: -32768,
        right_stick_y: -32768,
    };
    let pad_pkt = ControlCodec::build_client_packet(
        Some(&rikey),
        1,
        ptype::INPUT_DATA,
        &ControlCodec::build_multi_controller_input_payload(&held_pad, 0x0001),
    )
    .unwrap();
    c_sock
        .send_to(
            &EnetServer::build_client_reliable_datagram(0, 2, &pad_pkt),
            ctrl_dst,
        )
        .await
        .unwrap();

    // Stream ~1 second so multiple video disconnects recover & hundreds of packets flow
    let drain_end = tokio::time::Instant::now() + Duration::from_millis(600);
    let mut video_pkts_recv = 0u64;
    let mut audio_pkts_recv = 0u64;
    let mut v_buf = [0u8; 2048];
    let mut a_buf = [0u8; 2048];
    while tokio::time::Instant::now() < drain_end {
        tokio::select! {
            res = v_sock.recv_from(&mut v_buf) => { if res.is_ok() { video_pkts_recv += 1; } }
            res = a_sock.recv_from(&mut a_buf) => { if res.is_ok() { audio_pkts_recv += 1; } }
            _ = tokio::time::sleep(Duration::from_millis(20)) => {}
        }
    }

    assert_eq!(assert_sink.current_state(), held_pad);
    assert!(
        video_pkts_recv > 20,
        "expected continuous H.265 stream recovery"
    );
    assert!(
        audio_pkts_recv > 10,
        "expected graceful silence audio packets when source unavailable"
    );

    let snap = handle.state.metrics.snapshot();
    assert!(snap.video_frames_out > 10);
    assert!(snap.video_queue_depth <= 3, "bounded queue depth violated");
    assert!(
        snap.session_errors_total >= 1,
        "expected simulated disconnect to be recorded and recovered"
    );

    // Simulate ABNORMAL client disconnect: stop sending heartbeats and wait past 2s timeout
    tokio::time::sleep(Duration::from_millis(2600)).await;

    // Session must auto-clean and gamepad MUST be forced back to neutral!
    assert_eq!(handle.state.sessions.lock().await.current_game_id(), 0);
    assert!(
        assert_sink.current_state().is_neutral(),
        "gamepad MUST reset to neutral after abnormal client timeout"
    );
    assert!(!assert_sink.current_state().connected);

    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&tmp_dir);
}
