//! Integration tests for `port_offset` protocol adaptation and async UPnP IGD lifecycle.
//!
//! Uses an in-process real UDP SSDP + TCP HTTP/SOAP Mock IGD Gateway so every UPnP scenario
//! (disabled, discovery, mapping, lease renewal, 725 permanent fallback, port conflict
//! preservation & rollback, router reboot recovery, unavailable gateway, and ownership-checked
//! shutdown cleanup) is verified deterministically without touching any real router.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use backend_test::AssertInputSink;
use gamestream_protocol::control::{ptype, ControlCodec};
use gamestream_protocol::crypto::{
    aes_128_ecb_decrypt, aes_128_ecb_encrypt, derive_pairing_aes_key, extract_cert_signature,
    parse_cert_pem_to_der, verify_cert_rsa_sha256, ServerIdentity,
};
use gamestream_protocol::enet::EnetServer;
use gamestream_protocol::mdns::{build_announcement_packet, MdnsServiceInfo};
use gamestream_protocol::video_rtp::{
    reconstruct_video_frame, MAX_RTP_HEADER_LEN, RTP_FLAG_EXTENSION, RTP_HEADER_LEN,
};
use gamestream_protocol::xml::extract_xml_tag;
use gamestream_server::tls::build_pinned_client_tls_config;
use gamestream_server::{
    start_server, start_server_with_upnp_options, ServerConfig, TestBackendFactory, UpnpOptions,
    WanIpKind,
};
use input_core::{GamepadButtons, GamepadState};
use rustls_pki_types::ServerName;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::watch;
use tokio_rustls::TlsConnector;

#[derive(Debug, Clone, PartialEq, Eq)]
struct MockMapping {
    internal_client: String,
    internal_port: u16,
    description: String,
    lease_duration: u32,
}

#[derive(Debug, Default)]
struct MockIgdState {
    ssdp_requests: usize,
    wan_ip: String,
    service_type: String,
    only_permanent_leases: bool,
    mappings: HashMap<(String, u16), MockMapping>,
    add_calls: usize,
    delete_calls: usize,
}

struct MockIgdGateway {
    ssdp_addr: SocketAddrV4,
    state: Arc<StdMutex<MockIgdState>>,
    shutdown_tx: watch::Sender<bool>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl MockIgdGateway {
    async fn start(wan_ip: &str, service_type: &str, only_permanent_leases: bool) -> Self {
        let ssdp_sock = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let ssdp_addr = match ssdp_sock.local_addr().unwrap() {
            SocketAddr::V4(v4) => v4,
            _ => unreachable!(),
        };
        let http_listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let http_port = http_listener.local_addr().unwrap().port();

        let state = Arc::new(StdMutex::new(MockIgdState {
            ssdp_requests: 0,
            wan_ip: wan_ip.to_string(),
            service_type: service_type.to_string(),
            only_permanent_leases,
            mappings: HashMap::new(),
            add_calls: 0,
            delete_calls: 0,
        }));

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let mut tasks = Vec::new();

        // SSDP UDP responder
        {
            let st = state.clone();
            let mut rx = shutdown_rx.clone();
            tasks.push(tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                loop {
                    tokio::select! {
                        _ = rx.changed() => break,
                        res = ssdp_sock.recv_from(&mut buf) => {
                            let Ok((n, peer)) = res else { continue; };
                            let text = String::from_utf8_lossy(&buf[..n]);
                            if text.starts_with("M-SEARCH") {
                                st.lock().unwrap().ssdp_requests += 1;
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\n\
                                     CACHE-CONTROL: max-age=120\r\n\
                                     LOCATION: http://127.0.0.1:{http_port}/rootDesc.xml\r\n\
                                     ST: urn:schemas-upnp-org:device:InternetGatewayDevice:1\r\n\r\n"
                                );
                                let _ = ssdp_sock.send_to(resp.as_bytes(), peer).await;
                            }
                        }
                    }
                }
            }));
        }

        // HTTP XML + SOAP server
        {
            let st = state.clone();
            let mut rx = shutdown_rx.clone();
            tasks.push(tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = rx.changed() => break,
                        res = http_listener.accept() => {
                            let Ok((stream, _)) = res else { continue; };
                            let st_conn = st.clone();
                            tokio::spawn(async move {
                                let _ = handle_mock_igd_http(stream, st_conn).await;
                            });
                        }
                    }
                }
            }));
        }

        Self {
            ssdp_addr,
            state,
            shutdown_tx,
            tasks,
        }
    }

    fn upnp_options(&self) -> UpnpOptions {
        UpnpOptions {
            ssdp_target: self.ssdp_addr,
            ssdp_bind_ip: Ipv4Addr::LOCALHOST,
            discovery_timeout: Duration::from_millis(400),
            multi_gateway_collect_window: Duration::from_millis(60),
            preferred_gateway_ip: None,
            http_timeout: Duration::from_secs(2),
            lease_duration_secs: 2,
            verify_interval: Duration::from_millis(120),
            initial_retry_backoff: Duration::from_millis(80),
            max_retry_backoff: Duration::from_millis(200),
            cleanup_timeout: Duration::from_secs(2),
        }
    }

    async fn shutdown(self) {
        let _ = self.shutdown_tx.send(true);
        for t in self.tasks {
            let _ = t.await;
        }
    }
}

async fn handle_mock_igd_http(
    mut stream: TcpStream,
    state: Arc<StdMutex<MockIgdState>>,
) -> Result<(), String> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 2048];
    let header_end;
    loop {
        let n = stream.read(&mut tmp).await.map_err(|e| e.to_string())?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
    }
    let hdr_str = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let content_len = hdr_str
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            if k.trim().eq_ignore_ascii_case("content-length") {
                v.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_len {
        let n = stream.read(&mut tmp).await.map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    let body_str =
        String::from_utf8_lossy(&buf[header_end..(header_end + content_len).min(buf.len())])
            .into_owned();
    let first_line = hdr_str.lines().next().unwrap_or("");

    let (status, resp_body) = if first_line.starts_with("GET /rootDesc.xml") {
        let st_type = state.lock().unwrap().service_type.clone();
        let xml = format!(
            "<?xml version=\"1.0\"?>\
             <root><device><deviceList><device><deviceList><device><serviceList>\
             <service>\
               <serviceType>{st_type}</serviceType>\
               <controlURL>/ctl/IPConn</controlURL>\
             </service>\
             </serviceList></device></deviceList></device></deviceList></device></root>"
        );
        (200u16, xml)
    } else if first_line.starts_with("POST /ctl/IPConn") {
        let soap_action = hdr_str
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                if k.trim().eq_ignore_ascii_case("soapaction") {
                    Some(v.trim().trim_matches('"').to_string())
                } else {
                    None
                }
            })
            .unwrap_or_default();

        let mut guard = state.lock().unwrap();
        let st_type = guard.service_type.clone();

        if soap_action.ends_with("#GetExternalIPAddress") {
            let xml = format!(
                "<s:Envelope><s:Body><u:GetExternalIPAddressResponse xmlns:u=\"{st_type}\">\
                 <NewExternalIPAddress>{}</NewExternalIPAddress>\
                 </u:GetExternalIPAddressResponse></s:Body></s:Envelope>",
                guard.wan_ip
            );
            (200, xml)
        } else if soap_action.ends_with("#GetSpecificPortMappingEntry") {
            let port = extract_xml_tag(&body_str, "NewExternalPort")
                .and_then(|v| v.parse::<u16>().ok())
                .unwrap_or(0);
            let proto = extract_xml_tag(&body_str, "NewProtocol")
                .unwrap_or("")
                .to_string();
            if let Some(m) = guard.mappings.get(&(proto, port)) {
                let xml = format!(
                    "<s:Envelope><s:Body><u:GetSpecificPortMappingEntryResponse xmlns:u=\"{st_type}\">\
                     <NewInternalPort>{}</NewInternalPort>\
                     <NewInternalClient>{}</NewInternalClient>\
                     <NewEnabled>1</NewEnabled>\
                     <NewPortMappingDescription>{}</NewPortMappingDescription>\
                     <NewLeaseDuration>{}</NewLeaseDuration>\
                     </u:GetSpecificPortMappingEntryResponse></s:Body></s:Envelope>",
                    m.internal_port, m.internal_client, m.description, m.lease_duration
                );
                (200, xml)
            } else {
                (500, soap_fault(714, "NoSuchEntryInArray"))
            }
        } else if soap_action.ends_with("#AddPortMapping") {
            let port = extract_xml_tag(&body_str, "NewExternalPort")
                .and_then(|v| v.parse::<u16>().ok())
                .unwrap_or(0);
            let proto = extract_xml_tag(&body_str, "NewProtocol")
                .unwrap_or("")
                .to_string();
            let int_port = extract_xml_tag(&body_str, "NewInternalPort")
                .and_then(|v| v.parse::<u16>().ok())
                .unwrap_or(0);
            let int_client = extract_xml_tag(&body_str, "NewInternalClient")
                .unwrap_or("")
                .to_string();
            let desc = extract_xml_tag(&body_str, "NewPortMappingDescription")
                .unwrap_or("")
                .to_string();
            let lease = extract_xml_tag(&body_str, "NewLeaseDuration")
                .and_then(|v| v.parse::<u32>().ok())
                .unwrap_or(0);

            if guard.only_permanent_leases && lease != 0 {
                (500, soap_fault(725, "OnlyPermanentLeasesSupported"))
            } else {
                guard.add_calls += 1;
                guard.mappings.insert(
                    (proto, port),
                    MockMapping {
                        internal_client: int_client,
                        internal_port: int_port,
                        description: desc,
                        lease_duration: lease,
                    },
                );
                (
                    200,
                    format!("<s:Envelope><s:Body><u:AddPortMappingResponse xmlns:u=\"{st_type}\"/></s:Body></s:Envelope>"),
                )
            }
        } else if soap_action.ends_with("#DeletePortMapping") {
            let port = extract_xml_tag(&body_str, "NewExternalPort")
                .and_then(|v| v.parse::<u16>().ok())
                .unwrap_or(0);
            let proto = extract_xml_tag(&body_str, "NewProtocol")
                .unwrap_or("")
                .to_string();
            guard.delete_calls += 1;
            guard.mappings.remove(&(proto, port));
            (
                200,
                format!("<s:Envelope><s:Body><u:DeletePortMappingResponse xmlns:u=\"{st_type}\"/></s:Body></s:Envelope>"),
            )
        } else {
            (500, soap_fault(401, "Invalid Action"))
        }
    } else {
        (404, "not found".to_string())
    };

    let reason = if status == 200 {
        "OK"
    } else if status == 404 {
        "Not Found"
    } else {
        "Internal Server Error"
    };
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/xml; charset=\"utf-8\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        resp_body.len(),
        resp_body
    );
    stream
        .write_all(resp.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    let _ = stream.shutdown().await;
    Ok(())
}

fn soap_fault(code: u16, desc: &str) -> String {
    format!(
        "<s:Envelope><s:Body><s:Fault><detail><UPnPError>\
         <errorCode>{code}</errorCode><errorDescription>{desc}</errorDescription>\
         </UPnPError></detail></s:Fault></s:Body></s:Envelope>"
    )
}

async fn http_get_with_host(port: u16, host_hdr: &str, path: &str) -> (u16, String) {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .expect("connect HTTP");
    let req = format!("GET {path} HTTP/1.1\r\nHost: {host_hdr}\r\nConnection: close\r\n\r\n");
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

async fn https_get_with_host(
    port: u16,
    connector: &TlsConnector,
    host_hdr: &str,
    path: &str,
) -> (u16, String) {
    let tcp = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
        .await
        .expect("connect HTTPS");
    let sni = ServerName::try_from("localhost").unwrap().to_owned();
    let mut tls = connector.connect(sni, tcp).await.expect("TLS handshake");
    let req = format!("GET {path} HTTP/1.1\r\nHost: {host_hdr}\r\nConnection: close\r\n\r\n");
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
        .expect("RTSP read timeout")
        .expect("RTSP read");
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

/// Find a free block of contiguous ports so non-default `port_offset = 1000` tests never collide in CI.
async fn allocate_offset_test_base(offset: u16) -> u16 {
    for candidate_base in (35000u16..55000u16).step_by(50) {
        let https = candidate_base + offset;
        let http = candidate_base + 5 + offset;
        let video = candidate_base + 14 + offset;
        let control = candidate_base + 15 + offset;
        let audio = candidate_base + 16 + offset;
        let rtsp = candidate_base + 26 + offset;
        let ok = TcpListener::bind((Ipv4Addr::LOCALHOST, https))
            .await
            .is_ok()
            && TcpListener::bind((Ipv4Addr::LOCALHOST, http)).await.is_ok()
            && TcpListener::bind((Ipv4Addr::LOCALHOST, rtsp)).await.is_ok()
            && UdpSocket::bind((Ipv4Addr::LOCALHOST, rtsp)).await.is_ok()
            && UdpSocket::bind((Ipv4Addr::LOCALHOST, video)).await.is_ok()
            && UdpSocket::bind((Ipv4Addr::LOCALHOST, control))
                .await
                .is_ok()
            && UdpSocket::bind((Ipv4Addr::LOCALHOST, audio)).await.is_ok();
        if ok {
            return candidate_base;
        }
    }
    panic!("could not find free port block for offset test");
}

#[test]
fn mdns_srv_record_advertises_offset_http_port() {
    let info = MdnsServiceInfo {
        instance_name: "PicoKVM-GameStream".into(),
        host_label: "picokvm-gamestream".into(),
        ipv4: Ipv4Addr::new(192, 168, 1, 23),
        http_port: 48989,
        ttl_secs: 120,
    };
    let pkt = build_announcement_packet(&info, None);
    // SRV RDATA begins with priority(0x0000), weight(0x0000), port(48989 BE = 0xBF5D)
    let expected_srv_prefix = [0x00, 0x00, 0x00, 0x00, 0xBF, 0x5D];
    assert!(
        pkt.windows(expected_srv_prefix.len())
            .any(|w| w == expected_srv_prefix),
        "mDNS announcement packet must carry offset HTTP port 48989 in SRV record"
    );
}

#[tokio::test]
async fn full_pairing_rtsp_and_streaming_on_offset_ports() {
    let offset = 1000u16;
    let base = allocate_offset_test_base(offset).await;
    let tmp_dir = std::env::temp_dir().join(format!("gs_offset_{}", uuid::Uuid::new_v4()));
    let assert_sink = Arc::new(AssertInputSink::new());

    let mut cfg = ServerConfig {
        hostname: "PicoKVM-Offset".into(),
        bind_addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
        advertise_ip: Some(Ipv4Addr::LOCALHOST),
        https_port: base,
        http_port: base + 5,
        video_port: base + 14,
        control_port: base + 15,
        audio_port: base + 16,
        rtsp_port: base + 26,
        port_offset: offset,
        upnp: false,
        management_port: Some(0),
        mdns_enabled: false,
        static_pin: Some("1234".into()),
        data_dir: tmp_dir.clone(),
        session_timeout_secs: 5,
        ..Default::default()
    };
    cfg.video.fps = 60;
    cfg.video.bitrate_kbps = 6000;

    let factory = Arc::new(TestBackendFactory::new(assert_sink.clone()).with_pacing(false));
    let handle = start_server(cfg, factory).await.expect("start server");
    let ports = handle.ports();

    assert_eq!(ports.https, base + offset);
    assert_eq!(ports.http, base + 5 + offset);
    assert_eq!(ports.video, base + 14 + offset);
    assert_eq!(ports.control, base + 15 + offset);
    assert_eq!(ports.audio, base + 16 + offset);
    assert_eq!(ports.rtsp, base + 26 + offset);
    assert_eq!(ports.rtsp_udp, Some(base + 26 + offset));

    // /serverinfo returns exact offset HttpsPort & ExternalPort and preserves LocalIP
    let (st, xml) = http_get_with_host(
        ports.http,
        &format!("home.example.com:{}", ports.http),
        "/serverinfo?uniqueid=offclient",
    )
    .await;
    assert_eq!(st, 200);
    assert_eq!(
        extract_xml_tag(&xml, "HttpsPort"),
        Some(ports.https.to_string().as_str())
    );
    assert_eq!(
        extract_xml_tag(&xml, "ExternalPort"),
        Some(ports.http.to_string().as_str())
    );
    assert_eq!(extract_xml_tag(&xml, "LocalIP"), Some("127.0.0.1"));
    assert_eq!(extract_xml_tag(&xml, "ExternalIP"), None);

    // Complete 5-phase pairing on offset HTTP/HTTPS ports
    let client_id = ServerIdentity::generate_rsa2048("Moonlight-OffsetClient").unwrap();
    let server_cert_der = handle.state.identity.cert_der.clone();
    let client_tls =
        TlsConnector::from(build_pinned_client_tls_config(&client_id, server_cert_der).unwrap());

    let salt = [0x11u8; 16];
    let aes_key = derive_pairing_aes_key(&salt, "1234");
    let (_, xml1) = http_get_with_host(
        ports.http,
        "127.0.0.1",
        &format!(
            "/pair?uniqueid=offclient&devicename=ipad&phrase=getservercert&salt={}&clientcert={}",
            hex::encode(salt),
            hex::encode(client_id.cert_pem.as_bytes())
        ),
    )
    .await;
    let recv_der =
        parse_cert_pem_to_der(&hex::decode(extract_xml_tag(&xml1, "plaincert").unwrap()).unwrap())
            .unwrap();
    let recv_sig = extract_cert_signature(&recv_der).unwrap();

    let cc = [0x22u8; 16];
    let (_, xml2) = http_get_with_host(
        ports.http,
        "127.0.0.1",
        &format!(
            "/pair?uniqueid=offclient&clientchallenge={}",
            hex::encode(aes_128_ecb_encrypt(&aes_key, &cc).unwrap())
        ),
    )
    .await;
    let cr = aes_128_ecb_decrypt(
        &aes_key,
        &hex::decode(extract_xml_tag(&xml2, "challengeresponse").unwrap()).unwrap(),
    )
    .unwrap();
    let client_secret = [0x33u8; 16];
    let mut h = Sha256::new();
    h.update(&cr[32..48]);
    h.update(&client_id.cert_signature);
    h.update(client_secret);
    let (_, xml3) = http_get_with_host(
        ports.http,
        "127.0.0.1",
        &format!(
            "/pair?uniqueid=offclient&serverchallengeresp={}",
            hex::encode(aes_128_ecb_encrypt(&aes_key, &h.finalize()).unwrap())
        ),
    )
    .await;
    let ps_raw = hex::decode(extract_xml_tag(&xml3, "pairingsecret").unwrap()).unwrap();
    verify_cert_rsa_sha256(&recv_der, &ps_raw[..16], &ps_raw[16..]).unwrap();
    let mut vh = Sha256::new();
    vh.update(cc);
    vh.update(&recv_sig);
    vh.update(&ps_raw[..16]);
    assert_eq!(vh.finalize().as_slice(), &cr[..32]);

    let sig = client_id.sign_sha256(&client_secret).unwrap();
    let mut cps = Vec::with_capacity(16 + sig.len());
    cps.extend_from_slice(&client_secret);
    cps.extend_from_slice(&sig);
    let (_, xml4) = http_get_with_host(
        ports.http,
        "127.0.0.1",
        &format!(
            "/pair?uniqueid=offclient&clientpairingsecret={}",
            hex::encode(cps)
        ),
    )
    .await;
    assert_eq!(extract_xml_tag(&xml4, "paired"), Some("1"));

    let (s5, xml5) = https_get_with_host(
        ports.https,
        &client_tls,
        &format!("home.example.com:{}", ports.https),
        "/pair?uniqueid=offclient&phrase=pairchallenge",
    )
    .await;
    assert_eq!(s5, 200);
    assert_eq!(extract_xml_tag(&xml5, "paired"), Some("1"));

    // Launch with WAN Host header -> sessionUrl0 uses WAN host + offset RTSP port
    let rikey = [0xBBu8; 16];
    let (l_st, l_xml) = https_get_with_host(
        ports.https,
        &client_tls,
        &format!("home.example.com:{}", ports.https),
        &format!(
            "/launch?uniqueid=offclient&appid=1&mode=1280x720x60&rikey={}&rikeyid=7",
            hex::encode(rikey)
        ),
    )
    .await;
    assert_eq!(l_st, 200);
    assert_eq!(
        extract_xml_tag(&l_xml, "sessionUrl0"),
        Some(format!("rtsp://home.example.com:{}", ports.rtsp).as_str())
    );

    // RTSP SETUP on offset RTSP port returns offset video/audio/control ports
    let mut rtsp = TcpStream::connect((Ipv4Addr::LOCALHOST, ports.rtsp))
        .await
        .unwrap();
    let setup_a = rtsp_exchange(
        &mut rtsp,
        "SETUP streamid=audio/0/0 RTSP/1.0\r\nCSeq: 1\r\n\r\n",
    )
    .await;
    assert!(setup_a.contains(&format!("server_port={}", ports.audio)));

    let setup_v = rtsp_exchange(
        &mut rtsp,
        "SETUP streamid=video/0/0 RTSP/1.0\r\nCSeq: 2\r\n\r\n",
    )
    .await;
    assert!(setup_v.contains(&format!("server_port={}", ports.video)));

    let setup_c = rtsp_exchange(
        &mut rtsp,
        "SETUP streamid=control/13/0 RTSP/1.0\r\nCSeq: 3\r\n\r\n",
    )
    .await;
    assert!(setup_c.contains(&format!("server_port={}", ports.control)));

    let sdp = "a=x-nv-video[0].clientViewportWd:1280\r\n\
               a=x-nv-video[0].clientViewportHt:720\r\n\
               a=x-nv-video[0].maxFPS:60\r\n\
               a=x-nv-video[0].packetSize:1024\r\n\
               a=x-nv-vqos[0].bw.maximumBitrateKbps:6000\r\n\
               a=x-nv-vqos[0].bitStreamFormat:0\r\n\
               a=x-nv-vqos[0].fec.enable:1\r\n\
               a=x-nv-audio.surround.numChannels:2\r\n\
               a=x-ss-general.encryptionEnabled:7\r\n";
    let ann = rtsp_exchange(
        &mut rtsp,
        &format!(
            "ANNOUNCE streamid=control/13/0 RTSP/1.0\r\nCSeq: 4\r\nContent-Length: {}\r\n\r\n{sdp}",
            sdp.len()
        ),
    )
    .await;
    assert!(ann.starts_with("RTSP/1.0 200 OK"));
    let play = rtsp_exchange(&mut rtsp, "PLAY / RTSP/1.0\r\nCSeq: 5\r\n\r\n").await;
    assert!(play.starts_with("RTSP/1.0 200 OK"));

    // Receive real UDP video on offset video port & send encrypted gamepad on offset control port
    let client_video = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let client_ctrl = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    client_video
        .send_to(
            b"PING",
            SocketAddr::from((Ipv4Addr::LOCALHOST, ports.video)),
        )
        .await
        .unwrap();

    let mut pkts = Vec::new();
    let mut fidx_target = None;
    let mut buf = [0u8; 2048];
    let dl = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < dl {
        if let Ok(Ok((n, _))) =
            tokio::time::timeout(Duration::from_millis(200), client_video.recv_from(&mut buf)).await
        {
            let rtp_len = if n > 0 && (buf[0] & RTP_FLAG_EXTENSION) != 0 {
                MAX_RTP_HEADER_LEN
            } else {
                RTP_HEADER_LEN
            };
            if n >= rtp_len + 16 {
                let fidx = u32::from_le_bytes(buf[rtp_len + 4..rtp_len + 8].try_into().unwrap());
                match fidx_target {
                    None => {
                        fidx_target = Some(fidx);
                        pkts.push(buf[..n].to_vec());
                    }
                    Some(t) if t == fidx => pkts.push(buf[..n].to_vec()),
                    Some(_) => break,
                }
            }
        }
    }
    assert!(pkts.len() >= 2);
    assert!(reconstruct_video_frame(&pkts, Some(&rikey)).is_ok());

    let ctrl_dst = SocketAddr::from((Ipv4Addr::LOCALHOST, ports.control));
    client_ctrl
        .send_to(&EnetServer::build_client_connect_datagram(77, 4), ctrl_dst)
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), client_ctrl.recv_from(&mut buf))
        .await
        .unwrap()
        .unwrap();
    let pad = GamepadState {
        controller_index: 0,
        connected: true,
        buttons: GamepadButtons(GamepadButtons::B),
        ..GamepadState::neutral(0, true)
    };
    let p_in = ControlCodec::build_multi_controller_input_payload(&pad, 1);
    let c_pkt =
        ControlCodec::build_client_packet(Some(&rikey), 1, ptype::INPUT_DATA, &p_in).unwrap();
    client_ctrl
        .send_to(
            &EnetServer::build_client_reliable_datagram(0, 2, &c_pkt),
            ctrl_dst,
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(assert_sink.current_state(), pad);

    // /resume with LAN Host header -> sessionUrl0 uses LAN IP + offset RTSP port
    let (r_st, r_xml) = https_get_with_host(
        ports.https,
        &client_tls,
        &format!("192.168.1.23:{}", ports.https),
        &format!(
            "/resume?uniqueid=offclient&appid=1&mode=1280x720x60&rikey={}&rikeyid=8",
            hex::encode(rikey)
        ),
    )
    .await;
    assert_eq!(r_st, 200);
    assert_eq!(
        extract_xml_tag(&r_xml, "sessionUrl0"),
        Some(format!("rtsp://192.168.1.23:{}", ports.rtsp).as_str())
    );

    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn upnp_disabled_sends_zero_ssdp_discovery_packets() {
    let mock = MockIgdGateway::start(
        "203.0.113.10",
        "urn:schemas-upnp-org:service:WANIPConnection:1",
        false,
    )
    .await;
    let tmp_dir = std::env::temp_dir().join(format!("gs_upnp_off_{}", uuid::Uuid::new_v4()));

    let cfg = ServerConfig {
        hostname: "PicoKVM-NoUPnP".into(),
        bind_addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
        advertise_ip: Some(Ipv4Addr::LOCALHOST),
        http_port: 0,
        https_port: 0,
        rtsp_port: 0,
        video_port: 0,
        control_port: 0,
        audio_port: 0,
        upnp: false,
        mdns_enabled: false,
        data_dir: tmp_dir.clone(),
        ..Default::default()
    };

    let handle = start_server_with_upnp_options(
        cfg,
        Arc::new(TestBackendFactory::default()),
        mock.upnp_options(),
    )
    .await
    .unwrap();

    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(mock.state.lock().unwrap().ssdp_requests, 0);
    assert_eq!(handle.state.upnp_status.snapshot().state, "disabled");

    handle.shutdown().await;
    mock.shutdown().await;
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn upnp_mock_igd_discovers_maps_renews_recovers_after_reboot_and_cleans_up_own_only() {
    // Use public routable WAN IP (e.g. 198.51.100.* is doc; use 93.184.216.34 which is public)
    let mock = MockIgdGateway::start(
        "93.184.216.34",
        "urn:schemas-upnp-org:service:WANIPConnection:1",
        false,
    )
    .await;

    // Pre-populate an unrelated Windows Sunshine mapping that MUST remain untouched forever
    mock.state.lock().unwrap().mappings.insert(
        ("TCP".into(), 47989),
        MockMapping {
            internal_client: "192.168.1.10".into(),
            internal_port: 47989,
            description: "Sunshine HTTP".into(),
            lease_duration: 0,
        },
    );

    let tmp_dir = std::env::temp_dir().join(format!("gs_upnp_full_{}", uuid::Uuid::new_v4()));
    let cfg = ServerConfig {
        hostname: "PicoKVM-UPnP".into(),
        bind_addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
        advertise_ip: Some(Ipv4Addr::LOCALHOST),
        http_port: 0,
        https_port: 0,
        rtsp_port: 0,
        video_port: 0,
        control_port: 0,
        audio_port: 0,
        management_port: Some(0),
        upnp: true,
        mdns_enabled: false,
        data_dir: tmp_dir.clone(),
        ..Default::default()
    };

    let handle = start_server_with_upnp_options(
        cfg,
        Arc::new(TestBackendFactory::default()),
        mock.upnp_options(),
    )
    .await
    .unwrap();
    let ports = handle.ports();
    let mgmt_port = ports.management.unwrap();
    let expected_count = if ports.rtsp_udp.is_some() { 7 } else { 6 };

    // Wait for initial discovery + mapping
    let dl = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < dl {
        if handle.state.upnp_status.snapshot().state == "mapped" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let snap = handle.state.upnp_status.snapshot();
    assert_eq!(snap.state, "mapped");
    assert_eq!(snap.wan_ip.as_deref(), Some("93.184.216.34"));
    assert_eq!(snap.wan_ip_kind, Some(WanIpKind::Public));
    assert_eq!(snap.active_mappings.len(), expected_count);

    // /serverinfo advertises public <ExternalIP> while keeping <LocalIP> as LAN IP
    let (_, info_xml) = http_get_with_host(ports.http, "127.0.0.1", "/serverinfo").await;
    assert_eq!(extract_xml_tag(&info_xml, "LocalIP"), Some("127.0.0.1"));
    assert_eq!(
        extract_xml_tag(&info_xml, "ExternalIP"),
        Some("93.184.216.34")
    );

    // Management API port must NEVER be mapped via UPnP
    {
        let st = mock.state.lock().unwrap();
        assert!(!st.mappings.contains_key(&("TCP".into(), mgmt_port)));
        assert!(st.mappings.contains_key(&("TCP".into(), 47989))); // Sunshine preserved!
    }

    // Verify finite lease renewal executes (lease=2s -> renews after ~1s)
    let initial_adds = mock.state.lock().unwrap().add_calls;
    let renew_dl = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < renew_dl {
        if mock.state.lock().unwrap().add_calls > initial_adds {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        mock.state.lock().unwrap().add_calls > initial_adds,
        "expected finite UPnP lease to renew automatically"
    );

    // Simulate router reboot: wipe all NAT entries except Sunshine (or wipe all)
    {
        let mut st = mock.state.lock().unwrap();
        st.mappings.retain(|_, v| v.description == "Sunshine HTTP");
    }
    // Wait for automatic router-reboot detection & recovery
    let recover_dl = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < recover_dl {
        let count = mock.state.lock().unwrap().mappings.len();
        if count == expected_count + 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        mock.state.lock().unwrap().mappings.len(),
        expected_count + 1,
        "expected all GameStream mappings to be restored after simulated router reboot"
    );

    // Simulate one port being reassigned externally right before shutdown:
    // shutdown MUST re-check ownership and refuse to delete the reassigned port!
    {
        let mut st = mock.state.lock().unwrap();
        st.mappings.insert(
            ("UDP".into(), ports.audio),
            MockMapping {
                internal_client: "192.168.1.88".into(),
                internal_port: ports.audio,
                description: "Other Host Audio".into(),
                lease_duration: 0,
            },
        );
    }

    // Graceful shutdown must remove ONLY our still-owned mappings and preserve both Sunshine
    // and the externally reassigned mapping!
    handle.shutdown().await;
    {
        let final_st = mock.state.lock().unwrap();
        assert_eq!(final_st.mappings.len(), 2);
        let sun = final_st
            .mappings
            .get(&("TCP".into(), 47989))
            .expect("Windows Sunshine mapping must remain intact");
        assert_eq!(sun.internal_client, "192.168.1.10");
        assert_eq!(sun.description, "Sunshine HTTP");
        let reassigned = final_st
            .mappings
            .get(&("UDP".into(), ports.audio))
            .expect("externally reassigned port must NOT be deleted on shutdown");
        assert_eq!(reassigned.internal_client, "192.168.1.88");
    }

    mock.shutdown().await;
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn upnp_conflict_never_overwrites_other_device_and_rolls_back_partial_batch() {
    let offset = 1000u16;
    let base = allocate_offset_test_base(offset).await;
    let conflict_http_port = base + 5 + offset;

    let mock = MockIgdGateway::start(
        "100.64.10.20", // Also exercises CGNAT detection & WANPPPConnection:1 + 725 permanent fallback!
        "urn:schemas-upnp-org:service:WANPPPConnection:1",
        true,
    )
    .await;

    // Pre-occupy the HTTP port with Windows Sunshine on another LAN IP
    mock.state.lock().unwrap().mappings.insert(
        ("TCP".into(), conflict_http_port),
        MockMapping {
            internal_client: "192.168.1.99".into(),
            internal_port: conflict_http_port,
            description: "Windows Sunshine".into(),
            lease_duration: 0,
        },
    );

    let tmp_dir = std::env::temp_dir().join(format!("gs_upnp_conflict_{}", uuid::Uuid::new_v4()));
    let cfg = ServerConfig {
        hostname: "PicoKVM-Conflict".into(),
        bind_addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
        advertise_ip: Some(Ipv4Addr::LOCALHOST),
        https_port: base,
        http_port: base + 5,
        video_port: base + 14,
        control_port: base + 15,
        audio_port: base + 16,
        rtsp_port: base + 26,
        port_offset: offset,
        upnp: true,
        mdns_enabled: false,
        data_dir: tmp_dir.clone(),
        ..Default::default()
    };

    let handle = start_server_with_upnp_options(
        cfg,
        Arc::new(TestBackendFactory::default()),
        mock.upnp_options(),
    )
    .await
    .unwrap();
    let ports = handle.ports();

    // Wait for UPnP attempt to hit conflict and enter retry_backoff
    let dl = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < dl {
        if handle.state.upnp_status.snapshot().state == "retry_backoff" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    let snap = handle.state.upnp_status.snapshot();
    assert_eq!(snap.state, "retry_backoff");
    assert!(
        snap.last_error
            .as_deref()
            .unwrap_or("")
            .contains("UPnP port conflict"),
        "expected conflict error, got {:?}",
        snap.last_error
    );

    // Verify Windows Sunshine mapping was NOT overwritten AND partial HTTPS mapping was rolled back!
    {
        let st = mock.state.lock().unwrap();
        assert_eq!(st.mappings.len(), 1, "partial mappings must be rolled back");
        let existing = st
            .mappings
            .get(&("TCP".into(), conflict_http_port))
            .unwrap();
        assert_eq!(existing.internal_client, "192.168.1.99");
        assert_eq!(existing.description, "Windows Sunshine");
    }

    // LAN server must still respond normally and must NOT advertise CGNAT IP as <ExternalIP>
    let (st, xml) = http_get_with_host(ports.http, "127.0.0.1", "/serverinfo").await;
    assert_eq!(st, 200);
    assert_eq!(extract_xml_tag(&xml, "ExternalIP"), None);

    handle.shutdown().await;
    mock.shutdown().await;
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[tokio::test]
async fn upnp_unavailable_gateway_keeps_lan_server_healthy_and_permanent_lease_fallback_works() {
    // Part A: Gateway completely unavailable (unbound UDP port -> SSDP timeout)
    let dead_sock = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let dead_addr = match dead_sock.local_addr().unwrap() {
        SocketAddr::V4(v4) => v4,
        _ => unreachable!(),
    };
    drop(dead_sock);

    let tmp_dir_a = std::env::temp_dir().join(format!("gs_upnp_dead_{}", uuid::Uuid::new_v4()));
    let cfg_a = ServerConfig {
        hostname: "PicoKVM-NoIGD".into(),
        bind_addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
        advertise_ip: Some(Ipv4Addr::LOCALHOST),
        http_port: 0,
        https_port: 0,
        rtsp_port: 0,
        video_port: 0,
        control_port: 0,
        audio_port: 0,
        upnp: true,
        mdns_enabled: false,
        data_dir: tmp_dir_a.clone(),
        ..Default::default()
    };
    let opts_dead = UpnpOptions {
        ssdp_target: dead_addr,
        ssdp_bind_ip: Ipv4Addr::LOCALHOST,
        discovery_timeout: Duration::from_millis(120),
        http_timeout: Duration::from_millis(200),
        initial_retry_backoff: Duration::from_secs(5),
        ..UpnpOptions::default()
    };
    let handle_a =
        start_server_with_upnp_options(cfg_a, Arc::new(TestBackendFactory::default()), opts_dead)
            .await
            .unwrap();
    // LAN server responds immediately even while UPnP discovery fails in background
    let (st_a, xml_a) = http_get_with_host(handle_a.ports().http, "127.0.0.1", "/serverinfo").await;
    assert_eq!(st_a, 200);
    assert_eq!(extract_xml_tag(&xml_a, "hostname"), Some("PicoKVM-NoIGD"));
    tokio::time::sleep(Duration::from_millis(220)).await;
    assert_eq!(handle_a.state.upnp_status.snapshot().state, "retry_backoff");
    handle_a.shutdown().await;
    let _ = std::fs::remove_dir_all(&tmp_dir_a);

    // Part B: Router with WANPPPConnection:1 + 725 OnlyPermanentLeasesSupported + CGNAT IP
    let mock_ppp = MockIgdGateway::start(
        "100.64.55.1",
        "urn:schemas-upnp-org:service:WANPPPConnection:1",
        true,
    )
    .await;
    let tmp_dir_b = std::env::temp_dir().join(format!("gs_upnp_ppp_{}", uuid::Uuid::new_v4()));
    let cfg_b = ServerConfig {
        hostname: "PicoKVM-PPP".into(),
        bind_addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
        advertise_ip: Some(Ipv4Addr::LOCALHOST),
        http_port: 0,
        https_port: 0,
        rtsp_port: 0,
        video_port: 0,
        control_port: 0,
        audio_port: 0,
        upnp: true,
        mdns_enabled: false,
        data_dir: tmp_dir_b.clone(),
        ..Default::default()
    };
    let handle_b = start_server_with_upnp_options(
        cfg_b,
        Arc::new(TestBackendFactory::default()),
        mock_ppp.upnp_options(),
    )
    .await
    .unwrap();

    let dl = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < dl {
        if handle_b.state.upnp_status.snapshot().state == "mapped" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let snap_b = handle_b.state.upnp_status.snapshot();
    assert_eq!(snap_b.state, "mapped");
    assert!(snap_b.permanent_lease_fallback);
    assert_eq!(snap_b.lease_duration_secs, Some(0));
    assert_eq!(snap_b.wan_ip_kind, Some(WanIpKind::Cgnat));
    // CGNAT IP must NOT be advertised in /serverinfo <ExternalIP>
    let (_, xml_b) = http_get_with_host(handle_b.ports().http, "127.0.0.1", "/serverinfo").await;
    assert_eq!(extract_xml_tag(&xml_b, "ExternalIP"), None);

    handle_b.shutdown().await;
    assert!(mock_ppp.state.lock().unwrap().mappings.is_empty());
    mock_ppp.shutdown().await;
    let _ = std::fs::remove_dir_all(&tmp_dir_b);
}

#[tokio::test]
async fn upnp_multi_igd_prefers_public_main_router_over_fast_private_ap() {
    // Simulate a real home LAN with TWO IGDs responding to the same SSDP search:
    // 1. Secondary AP (RFC1918 WAN IP 192.168.1.153) replies immediately
    // 2. Main router (Public WAN IP 93.184.216.34) replies 40ms later
    let ssdp_sock = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let ssdp_addr = match ssdp_sock.local_addr().unwrap() {
        SocketAddr::V4(v4) => v4,
        _ => unreachable!(),
    };

    let ap_listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let ap_port = ap_listener.local_addr().unwrap().port();
    let main_listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let main_port = main_listener.local_addr().unwrap().port();

    let ap_state = Arc::new(StdMutex::new(MockIgdState {
        wan_ip: "192.168.1.153".into(),
        service_type: "urn:schemas-upnp-org:service:WANIPConnection:1".into(),
        ..Default::default()
    }));
    let main_state = Arc::new(StdMutex::new(MockIgdState {
        wan_ip: "93.184.216.34".into(),
        service_type: "urn:schemas-upnp-org:service:WANIPConnection:1".into(),
        ..Default::default()
    }));

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let mut tasks = Vec::new();

    // Dual-reply SSDP responder: fast bogus AP first, real main router 40ms later
    {
        let mut rx = shutdown_rx.clone();
        tasks.push(tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            loop {
                tokio::select! {
                    _ = rx.changed() => break,
                    res = ssdp_sock.recv_from(&mut buf) => {
                        let Ok((n, peer)) = res else { continue; };
                        let req = String::from_utf8_lossy(&buf[..n]);
                        if req.contains("M-SEARCH") {
                            let ap_reply = format!(
                                "HTTP/1.1 200 OK\r\nLOCATION: http://127.0.0.1:{ap_port}/rootDesc.xml\r\nST: urn:schemas-upnp-org:device:InternetGatewayDevice:1\r\n\r\n"
                            );
                            let _ = ssdp_sock.send_to(ap_reply.as_bytes(), peer).await;
                            tokio::time::sleep(Duration::from_millis(40)).await;
                            let main_reply = format!(
                                "HTTP/1.1 200 OK\r\nLOCATION: http://127.0.0.1:{main_port}/rootDesc.xml\r\nST: urn:schemas-upnp-org:device:InternetGatewayDevice:1\r\n\r\n"
                            );
                            let _ = ssdp_sock.send_to(main_reply.as_bytes(), peer).await;
                        }
                    }
                }
            }
        }));
    }

    for (listener, st_arc) in [
        (ap_listener, ap_state.clone()),
        (main_listener, main_state.clone()),
    ] {
        let mut rx = shutdown_rx.clone();
        tasks.push(tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = rx.changed() => break,
                    res = listener.accept() => {
                        let Ok((stream, _)) = res else { continue; };
                        let s = st_arc.clone();
                        tokio::spawn(async move {
                            let _ = handle_mock_igd_http(stream, s).await;
                        });
                    }
                }
            }
        }));
    }

    let tmp_dir = std::env::temp_dir().join(format!("gs_multi_igd_{}", uuid::Uuid::new_v4()));
    let cfg = ServerConfig {
        hostname: "PicoKVM-MultiIGD".into(),
        bind_addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
        advertise_ip: Some(Ipv4Addr::LOCALHOST),
        http_port: 0,
        https_port: 0,
        rtsp_port: 0,
        video_port: 0,
        control_port: 0,
        audio_port: 0,
        upnp: true,
        mdns_enabled: false,
        data_dir: tmp_dir.clone(),
        ..Default::default()
    };
    let opts = UpnpOptions {
        ssdp_target: ssdp_addr,
        ssdp_bind_ip: Ipv4Addr::LOCALHOST,
        discovery_timeout: Duration::from_millis(600),
        multi_gateway_collect_window: Duration::from_millis(200),
        preferred_gateway_ip: None,
        http_timeout: Duration::from_secs(2),
        lease_duration_secs: 60,
        verify_interval: Duration::from_secs(10),
        ..UpnpOptions::default()
    };

    let handle = start_server_with_upnp_options(cfg, Arc::new(TestBackendFactory::default()), opts)
        .await
        .unwrap();

    let dl = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < dl {
        if handle.state.upnp_status.snapshot().state == "mapped" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    let snap = handle.state.upnp_status.snapshot();
    assert_eq!(snap.state, "mapped");
    assert_eq!(snap.wan_ip.as_deref(), Some("93.184.216.34"));
    assert_eq!(snap.wan_ip_kind, Some(WanIpKind::Public));
    assert!(
        snap.gateway_control_url
            .as_deref()
            .unwrap_or("")
            .contains(&format!(":{main_port}/")),
        "expected main router port {main_port}, got {:?}",
        snap.gateway_control_url
    );
    // Secondary AP must NOT receive any port mappings
    assert_eq!(ap_state.lock().unwrap().add_calls, 0);
    assert!(ap_state.lock().unwrap().mappings.is_empty());
    // Main router must hold all 7 GameStream port mappings
    assert_eq!(main_state.lock().unwrap().mappings.len(), 7);

    let (_, xml) = http_get_with_host(handle.ports().http, "127.0.0.1", "/serverinfo").await;
    assert_eq!(extract_xml_tag(&xml, "ExternalIP"), Some("93.184.216.34"));

    handle.shutdown().await;
    assert!(main_state.lock().unwrap().mappings.is_empty());
    let _ = shutdown_tx.send(true);
    for t in tasks {
        let _ = t.await;
    }
    let _ = std::fs::remove_dir_all(&tmp_dir);
}
