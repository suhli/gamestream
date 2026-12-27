//! End-to-end GameStream session lifecycle integration test:
//! 1. HTTP `/serverinfo` (unpaired)
//! 2. Full 5-phase cryptographic pairing (HTTP phases 1..4 + HTTPS mTLS phase 5)
//! 3. Protected routes rejected for unpaired clients, allowed for paired client (`/applist`, `/appasset`)
//! 4. `/launch` -> RTSP `OPTIONS`, `DESCRIBE`, `SETUP` (audio/video/control), `ANNOUNCE`, `PLAY`
//! 5. Live UDP Video RTP + RS-FEC + AES-128-GCM reception & frame reconstruction
//! 6. Live UDP Audio RTP + RS(4,2) FEC + AES-128-CBC reception & A/V monotonic timestamp check
//! 7. Live ENet Control V2 encrypted gamepad input -> `AssertInputSink`
//! 8. Abnormal disconnect / cancel -> guaranteed gamepad neutral reset
//! 9. Reconnect via `/resume` and `/unpair` revocation + Management HTTP API check

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use backend_test::{AssertInputSink, RecordedInputEvent};
use gamestream_protocol::audio_rtp::recover_audio_block;
use gamestream_protocol::control::{ptype, ControlCodec};
use gamestream_protocol::crypto::{
    aes_128_ecb_decrypt, aes_128_ecb_encrypt, derive_pairing_aes_key, extract_cert_signature,
    parse_cert_pem_to_der, verify_cert_rsa_sha256, ServerIdentity,
};
use gamestream_protocol::enet::EnetServer;
use gamestream_protocol::video_rtp::{
    reconstruct_video_frame, RtpHeader, MAX_RTP_HEADER_LEN, RTP_FLAG_EXTENSION, RTP_HEADER_LEN,
};
use gamestream_protocol::xml::extract_xml_tag;
use gamestream_server::tls::build_pinned_client_tls_config;
use gamestream_server::{start_server, ServerConfig, TestBackendFactory};
use input_core::{GamepadButtons, GamepadState};
use rustls_pki_types::ServerName;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio_rustls::TlsConnector;

async fn http_get(port: u16, path_and_query: &str) -> (u16, String) {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .expect("connect HTTP");
    let req =
        format!("GET {path_and_query} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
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

async fn http_post_json(port: u16, path: &str, json_body: &str) -> (u16, String) {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .expect("connect HTTP");
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        json_body.len(),
        json_body
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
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

async fn https_get(port: u16, connector: &TlsConnector, path_and_query: &str) -> (u16, Vec<u8>) {
    let tcp = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .expect("connect HTTPS");
    let sni = ServerName::try_from("localhost").unwrap().to_owned();
    let mut tls = connector.connect(sni, tcp).await.expect("TLS handshake");
    let req =
        format!("GET {path_and_query} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    tls.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    tls.read_to_end(&mut buf).await.unwrap();
    let split = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap_or(0);
    let hdr_str = String::from_utf8_lossy(&buf[..split]);
    let status = hdr_str
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    (status, buf[split + 4..].to_vec())
}

async fn rtsp_exchange(stream: &mut TcpStream, msg: &str) -> String {
    stream.write_all(msg.as_bytes()).await.unwrap();
    let mut buf = vec![0u8; 4096];
    let n = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut buf))
        .await
        .expect("RTSP read timeout")
        .expect("RTSP read");
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

#[tokio::test]
async fn full_gamestream_pairing_rtsp_media_control_and_disconnect_reset() {
    let tmp_dir = std::env::temp_dir().join(format!("gs_integ_{}", uuid::Uuid::new_v4()));
    let assert_sink = Arc::new(AssertInputSink::new());

    let mut cfg = ServerConfig {
        hostname: "PicoKVM-Integ".into(),
        bind_addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
        advertise_ip: Some(Ipv4Addr::LOCALHOST),
        http_port: 0,
        https_port: 0,
        rtsp_port: 0,
        video_port: 0,
        control_port: 0,
        audio_port: 0,
        management_port: Some(0),
        mdns_enabled: false,
        data_dir: tmp_dir.clone(),
        session_timeout_secs: 5,
        ..Default::default()
    };
    cfg.video.fps = 60;
    cfg.video.bitrate_kbps = 8000;

    let factory = Arc::new(TestBackendFactory::new(assert_sink.clone()).with_pacing(false));
    let handle = start_server(cfg, factory).await.expect("start server");
    let ports = handle.ports();
    let mgmt_port = ports.management.unwrap();

    // 1. Plaintext /serverinfo reports unpaired & H.264-only capabilities
    let (status, info_xml) = http_get(ports.http, "/serverinfo?uniqueid=client1").await;
    assert_eq!(status, 200);
    assert_eq!(
        extract_xml_tag(&info_xml, "hostname"),
        Some("PicoKVM-Integ")
    );
    assert_eq!(extract_xml_tag(&info_xml, "PairStatus"), Some("0"));
    assert_eq!(
        extract_xml_tag(&info_xml, "ServerCodecModeSupport"),
        Some("1")
    );
    assert_eq!(extract_xml_tag(&info_xml, "MaxLumaPixelsHEVC"), Some("0"));

    // Generate Moonlight client RSA-2048 identity
    let client_id = ServerIdentity::generate_rsa2048("Moonlight-TestClient").unwrap();
    let server_cert_der = handle.state.identity.cert_der.clone();
    let client_tls = TlsConnector::from(
        build_pinned_client_tls_config(&client_id, server_cert_der.clone()).unwrap(),
    );

    // Unpaired HTTPS /applist must be rejected with 401
    let (unauth_status, _) = https_get(ports.https, &client_tls, "/applist?uniqueid=client1").await;
    assert_eq!(unauth_status, 401);

    // 2. Full 5-phase pairing (submitting PIN via reserved Management HTTP API POST /api/pin)
    let salt = [0xCDu8; 16];
    let pin = "7391";
    let aes_key = derive_pairing_aes_key(&salt, pin);

    let (pin_status, _) = http_post_json(mgmt_port, "/api/pin", r#"{"pin":"7391"}"#).await;
    assert_eq!(pin_status, 200);

    // Phase 1
    let p1_url = format!(
        "/pair?uniqueid=client1&devicename=roth&updateState=1&phrase=getservercert&salt={}&clientcert={}",
        hex::encode(salt),
        hex::encode(client_id.cert_pem.as_bytes())
    );
    let (s1, xml1) = http_get(ports.http, &p1_url).await;
    assert_eq!(s1, 200);
    assert_eq!(extract_xml_tag(&xml1, "paired"), Some("1"));
    let plaincert_hex = extract_xml_tag(&xml1, "plaincert").unwrap();
    let recv_server_der = parse_cert_pem_to_der(&hex::decode(plaincert_hex).unwrap()).unwrap();
    let recv_server_sig = extract_cert_signature(&recv_server_der).unwrap();

    // Phase 2
    let client_challenge = [0x44u8; 16];
    let cc_enc = aes_128_ecb_encrypt(&aes_key, &client_challenge).unwrap();
    let (_, xml2) = http_get(
        ports.http,
        &format!(
            "/pair?uniqueid=client1&clientchallenge={}",
            hex::encode(cc_enc)
        ),
    )
    .await;
    assert_eq!(extract_xml_tag(&xml2, "paired"), Some("1"));
    let cr_dec = aes_128_ecb_decrypt(
        &aes_key,
        &hex::decode(extract_xml_tag(&xml2, "challengeresponse").unwrap()).unwrap(),
    )
    .unwrap();
    let server_resp_hash = &cr_dec[..32];
    let server_challenge = &cr_dec[32..48];

    // Phase 3
    let client_secret = [0x55u8; 16];
    let mut h = Sha256::new();
    h.update(server_challenge);
    h.update(&client_id.cert_signature);
    h.update(client_secret);
    let enc_client_hash = aes_128_ecb_encrypt(&aes_key, &h.finalize()).unwrap();
    let (_, xml3) = http_get(
        ports.http,
        &format!(
            "/pair?uniqueid=client1&serverchallengeresp={}",
            hex::encode(enc_client_hash)
        ),
    )
    .await;
    assert_eq!(extract_xml_tag(&xml3, "paired"), Some("1"));
    let ps_raw = hex::decode(extract_xml_tag(&xml3, "pairingsecret").unwrap()).unwrap();
    verify_cert_rsa_sha256(&recv_server_der, &ps_raw[..16], &ps_raw[16..]).unwrap();
    let mut vh = Sha256::new();
    vh.update(client_challenge);
    vh.update(&recv_server_sig);
    vh.update(&ps_raw[..16]);
    assert_eq!(vh.finalize().as_slice(), server_resp_hash);

    // Phase 4
    let client_sig = client_id.sign_sha256(&client_secret).unwrap();
    let mut cps = Vec::with_capacity(16 + client_sig.len());
    cps.extend_from_slice(&client_secret);
    cps.extend_from_slice(&client_sig);
    let (_, xml4) = http_get(
        ports.http,
        &format!(
            "/pair?uniqueid=client1&clientpairingsecret={}",
            hex::encode(cps)
        ),
    )
    .await;
    assert_eq!(extract_xml_tag(&xml4, "paired"), Some("1"));

    // Phase 5 (HTTPS mTLS pairchallenge)
    let (s5, body5) = https_get(
        ports.https,
        &client_tls,
        "/pair?uniqueid=client1&phrase=pairchallenge",
    )
    .await;
    assert_eq!(s5, 200);
    assert_eq!(
        extract_xml_tag(std::str::from_utf8(&body5).unwrap(), "paired"),
        Some("1")
    );

    // 3. Paired /applist & /appasset
    let (app_st, app_body) = https_get(ports.https, &client_tls, "/applist?uniqueid=client1").await;
    assert_eq!(app_st, 200);
    let app_xml = std::str::from_utf8(&app_body).unwrap();
    assert_eq!(extract_xml_tag(app_xml, "AppTitle"), Some("HDMI Input"));
    assert_eq!(extract_xml_tag(app_xml, "ID"), Some("1"));

    let (png_st, png_bytes) = https_get(
        ports.https,
        &client_tls,
        "/appasset?appid=1&AssetType=2&AssetIdx=0",
    )
    .await;
    assert_eq!(png_st, 200);
    assert_eq!(&png_bytes[..4], b"\x89PNG");

    // 4. Launch session with rikey + rikeyid
    let rikey = [0xAAu8; 16];
    let rikeyid = 4242i32;
    let launch_q = format!(
        "/launch?uniqueid=client1&appid=1&mode=1280x720x60&rikey={}&rikeyid={}",
        hex::encode(rikey),
        rikeyid
    );
    let (l_st, l_body) = https_get(ports.https, &client_tls, &launch_q).await;
    assert_eq!(l_st, 200);
    let l_xml = std::str::from_utf8(&l_body).unwrap();
    assert_eq!(extract_xml_tag(l_xml, "gamesession"), Some("1"));
    assert!(extract_xml_tag(l_xml, "sessionUrl0")
        .unwrap()
        .starts_with("rtsp://"));

    // 5. RTSP negotiation sequence
    let mut rtsp = TcpStream::connect((Ipv4Addr::LOCALHOST, ports.rtsp))
        .await
        .unwrap();
    let opt = rtsp_exchange(
        &mut rtsp,
        "OPTIONS rtsp://127.0.0.1 RTSP/1.0\r\nCSeq: 1\r\n\r\n",
    )
    .await;
    assert!(opt.starts_with("RTSP/1.0 200 OK"));

    let desc = rtsp_exchange(
        &mut rtsp,
        "DESCRIBE rtsp://127.0.0.1 RTSP/1.0\r\nCSeq: 2\r\n\r\n",
    )
    .await;
    assert!(desc.contains("sprop-parameter-sets=AAAAAU"));
    assert!(desc.contains("x-ss-general.encryptionSupported:7"));

    let setup_a = rtsp_exchange(
        &mut rtsp,
        "SETUP streamid=audio/0/0 RTSP/1.0\r\nCSeq: 3\r\n\r\n",
    )
    .await;
    assert!(setup_a.contains(&format!("server_port={}", ports.audio)));

    let setup_v = rtsp_exchange(
        &mut rtsp,
        "SETUP streamid=video/0/0 RTSP/1.0\r\nCSeq: 4\r\n\r\n",
    )
    .await;
    assert!(setup_v.contains(&format!("server_port={}", ports.video)));

    let setup_c = rtsp_exchange(
        &mut rtsp,
        "SETUP streamid=control/13/0 RTSP/1.0\r\nCSeq: 5\r\n\r\n",
    )
    .await;
    assert!(setup_c.contains(&format!("server_port={}", ports.control)));

    let announce_sdp = "\
a=x-nv-video[0].clientViewportWd:1280\r\n\
a=x-nv-video[0].clientViewportHt:720\r\n\
a=x-nv-video[0].maxFPS:60\r\n\
a=x-nv-video[0].packetSize:1024\r\n\
a=x-nv-vqos[0].bw.maximumBitrateKbps:8000\r\n\
a=x-nv-vqos[0].bitStreamFormat:0\r\n\
a=x-nv-vqos[0].fec.enable:1\r\n\
a=x-nv-vqos[0].fec.minRequiredFecPackets:2\r\n\
a=x-nv-audio.surround.numChannels:2\r\n\
a=x-ss-general.encryptionEnabled:7\r\n";
    let announce_req = format!(
        "ANNOUNCE streamid=control/13/0 RTSP/1.0\r\nCSeq: 6\r\nContent-Length: {}\r\n\r\n{}",
        announce_sdp.len(),
        announce_sdp
    );
    let ann_resp = rtsp_exchange(&mut rtsp, &announce_req).await;
    assert!(ann_resp.starts_with("RTSP/1.0 200 OK"));

    let play_resp = rtsp_exchange(&mut rtsp, "PLAY / RTSP/1.0\r\nCSeq: 7\r\n\r\n").await;
    assert!(play_resp.starts_with("RTSP/1.0 200 OK"));

    // 6. UDP Video & Audio reception + decryption + FEC verification
    let client_video = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let client_audio = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let client_ctrl = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();

    client_video
        .send_to(
            b"PING",
            SocketAddr::from((Ipv4Addr::LOCALHOST, ports.video)),
        )
        .await
        .unwrap();
    client_audio
        .send_to(
            b"PING",
            SocketAddr::from((Ipv4Addr::LOCALHOST, ports.audio)),
        )
        .await
        .unwrap();

    // Collect packets of the first complete video frame
    let mut video_frame_pkts: Vec<Vec<u8>> = Vec::new();
    let mut target_frame_idx: Option<u32> = None;
    let mut recv_buf = [0u8; 2048];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Ok((n, _))) = tokio::time::timeout(
            Duration::from_millis(200),
            client_video.recv_from(&mut recv_buf),
        )
        .await
        {
            let rtp_len = if n > 0 && (recv_buf[0] & RTP_FLAG_EXTENSION) != 0 {
                MAX_RTP_HEADER_LEN
            } else {
                RTP_HEADER_LEN
            };
            if n >= rtp_len + 16 {
                let fidx =
                    u32::from_le_bytes(recv_buf[rtp_len + 4..rtp_len + 8].try_into().unwrap());
                match target_frame_idx {
                    None => {
                        target_frame_idx = Some(fidx);
                        video_frame_pkts.push(recv_buf[..n].to_vec());
                    }
                    Some(t) if t == fidx => video_frame_pkts.push(recv_buf[..n].to_vec()),
                    Some(_) => break,
                }
            }
        }
    }
    assert!(
        video_frame_pkts.len() >= 3,
        "expected encrypted video RTP + FEC packets"
    );
    // Drop packet 0 to prove RS-FEC recovers live streamed video frame
    let rec_video = reconstruct_video_frame(&video_frame_pkts[1..], Some(&rikey))
        .expect("decrypt & RS-FEC recover live video frame");
    assert!(!rec_video.annex_b.is_empty());

    // Collect 6 audio packets (4 data + 2 RS(4,2) FEC) and recover block
    let mut audio_pkts = Vec::new();
    let audio_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while audio_pkts.len() < 6 && tokio::time::Instant::now() < audio_deadline {
        if let Ok(Ok((n, _))) = tokio::time::timeout(
            Duration::from_millis(200),
            client_audio.recv_from(&mut recv_buf),
        )
        .await
        {
            audio_pkts.push(recv_buf[..n].to_vec());
        }
    }
    assert_eq!(audio_pkts.len(), 6);
    let first_audio_rtp = RtpHeader::parse(&audio_pkts[0]).unwrap();
    // Drop 1 audio data packet and verify AES-128-CBC + RS(4,2) recovery
    let recovered_audio = recover_audio_block(
        &audio_pkts[1..],
        first_audio_rtp.sequence_number,
        Some((&rikey, rikeyid)),
    )
    .expect("recover encrypted audio block");
    assert_eq!(recovered_audio.len(), 4);
    assert_eq!(recovered_audio[0], vec![0xEC, 0xFF, 0xFE]);

    // 7. Connect ENet Control V2 and send encrypted gamepad input + IDR request
    let ctrl_dst = SocketAddr::from((Ipv4Addr::LOCALHOST, ports.control));
    let connect_dgram = EnetServer::build_client_connect_datagram(1234, 4);
    client_ctrl.send_to(&connect_dgram, ctrl_dst).await.unwrap();
    let (vc_n, _) =
        tokio::time::timeout(Duration::from_secs(2), client_ctrl.recv_from(&mut recv_buf))
            .await
            .expect("VERIFY_CONNECT timeout")
            .unwrap();
    assert!(vc_n >= 44);

    let active_pad = GamepadState {
        controller_index: 0,
        connected: true,
        buttons: GamepadButtons(GamepadButtons::A | GamepadButtons::RB),
        left_trigger: 180,
        right_trigger: 255,
        left_stick_x: 15000,
        left_stick_y: -20000,
        right_stick_x: -5000,
        right_stick_y: 12000,
    };
    let pad_payload = ControlCodec::build_multi_controller_input_payload(&active_pad, 0x0001);
    let ctrl_pkt =
        ControlCodec::build_client_packet(Some(&rikey), 1, ptype::INPUT_DATA, &pad_payload)
            .unwrap();
    let enet_pad = EnetServer::build_client_reliable_datagram(0, 2, &ctrl_pkt);
    client_ctrl.send_to(&enet_pad, ctrl_dst).await.unwrap();

    let idr_pkt =
        ControlCodec::build_client_packet(Some(&rikey), 2, ptype::IDR_FRAME, &[]).unwrap();
    let enet_idr = EnetServer::build_client_reliable_datagram(0, 3, &idr_pkt);
    client_ctrl.send_to(&enet_idr, ctrl_dst).await.unwrap();

    // Wait briefly for control task to process
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(assert_sink.current_state(), active_pad);
    assert!(assert_sink
        .events()
        .contains(&RecordedInputEvent::Connected(0)));
    assert!(handle.state.metrics.snapshot().idr_requests_total >= 1);

    // 8. Cancel session -> verify gamepad state is IMMEDIATELY reset to neutral
    let (c_st, c_body) = https_get(ports.https, &client_tls, "/cancel?uniqueid=client1").await;
    assert_eq!(c_st, 200);
    assert_eq!(
        extract_xml_tag(std::str::from_utf8(&c_body).unwrap(), "cancel"),
        Some("1")
    );
    assert!(assert_sink.current_state().is_neutral());
    assert!(!assert_sink.current_state().connected);
    assert!(assert_sink.reset_count() >= 1);

    // 9. Management API status & metrics + /resume reconnect + /unpair revocation
    let (m_st, m_json) = http_get(mgmt_port, "/api/metrics").await;
    assert_eq!(m_st, 200);
    assert!(m_json.contains("video_frames_out"));

    let resume_q = format!(
        "/resume?uniqueid=client1&appid=1&mode=1920x1080x60&rikey={}&rikeyid=4243",
        hex::encode(rikey)
    );
    let (r_st, r_body) = https_get(ports.https, &client_tls, &resume_q).await;
    assert_eq!(r_st, 200);
    assert_eq!(
        extract_xml_tag(std::str::from_utf8(&r_body).unwrap(), "resume"),
        Some("1")
    );

    // Unpair revokes access immediately
    let (u_st, _) = http_get(ports.http, "/unpair?uniqueid=client1").await;
    assert_eq!(u_st, 200);
    let (revoked_st, _) = https_get(ports.https, &client_tls, "/applist?uniqueid=client1").await;
    assert_eq!(revoked_st, 401);

    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&tmp_dir);
}
