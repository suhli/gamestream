//! Malformed input, boundary, and adversarial protocol parsing tests.

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use gamestream_protocol::audio_rtp::{recover_audio_block, AudioFecHeader};
use gamestream_protocol::control::ControlCodec;
use gamestream_protocol::crypto::{
    aes_128_cbc_decrypt, aes_128_ecb_decrypt, aes_128_ecb_encrypt, aes_128_gcm_decrypt,
    parse_cert_pem_to_der, ServerIdentity,
};
use gamestream_protocol::enet::EnetServer;
use gamestream_protocol::fec::ReedSolomonCodec;
use gamestream_protocol::mdns::{is_matching_query, MdnsServiceInfo};
use gamestream_protocol::pairing::PairingEngine;
use gamestream_protocol::rtsp::{
    parse_announce_sdp, HostRtspCapabilities, RtspRequest, SetupTrack,
};
use gamestream_protocol::video_rtp::{
    reconstruct_video_frame, NvVideoPacketHeader, RtpHeader, VideoShortFrameHeader,
};

#[test]
fn malformed_packets_never_panic_and_return_errors() {
    // Truncated / garbage RTP, NV_VIDEO_PACKET, short header, AUDIO_FEC_HEADER
    for len in 0..15 {
        let garbage = vec![0xFFu8; len];
        if len < 12 {
            assert!(RtpHeader::parse(&garbage).is_err());
            assert!(AudioFecHeader::parse(&garbage).is_err());
        }
        if len < 16 {
            assert!(NvVideoPacketHeader::parse(&garbage).is_err());
        }
        if len < 8 {
            assert!(VideoShortFrameHeader::parse(&garbage).is_err());
        }
    }

    assert!(reconstruct_video_frame(&[], None).is_err());
    assert!(reconstruct_video_frame(&[vec![0u8; 5]], None).is_err());
    assert!(recover_audio_block(&[], 0, None).is_err());

    // Invalid RS parameters
    assert!(ReedSolomonCodec::new(0, 2).is_err());
    assert!(ReedSolomonCodec::new(4, 0).is_err());
    assert!(ReedSolomonCodec::new(200, 100).is_err());

    // Malformed RTSP requests
    assert!(RtspRequest::parse(b"INVALID\r\n\r\n").is_err());
    assert!(RtspRequest::parse(b"UNKNOWN rtsp://x RTSP/1.0\r\n\r\n").is_err());
    assert!(RtspRequest::parse(b"OPTIONS rtsp://x RTSP/1.0\r\n")
        .unwrap()
        .is_none());
    assert!(SetupTrack::from_uri("rtsp://host/streamid=unknown").is_err());

    // Unsupported bitstream format in ANNOUNCE SDP
    let caps = HostRtspCapabilities::default();
    assert!(parse_announce_sdp("a=x-nv-vqos[0].bitStreamFormat:99\r\n", &caps).is_err());

    // Malformed ENet datagrams
    let mut enet = EnetServer::new(Duration::from_secs(5));
    let peer: SocketAddr = "127.0.0.1:40000".parse().unwrap();
    assert!(enet.handle_datagram(peer, &[]).is_err());
    assert!(enet.handle_datagram(peer, &[0x80, 0x00]).is_err()); // missing sent_time
    assert!(enet
        .handle_datagram(peer, &[0x80, 0x00, 0x00, 0x01, 0x82, 0xFF, 0x00, 0x01])
        .is_err()); // truncated CONNECT

    // Malformed control packets (both encrypted & plaintext)
    let mut ctrl = ControlCodec::new(Some([0x11u8; 16]));
    assert!(ctrl.decode_client_packet(&[0x01, 0x00]).is_err());
    assert!(ctrl
        .decode_client_packet(&[0x01, 0x00, 0x05, 0x00, 0, 0, 0, 0])
        .is_err());
    assert!(ctrl
        .decode_client_packet(&[
            0x01, 0x00, 0xFF, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0
        ])
        .is_err());

    // Malformed mDNS compression pointer loop (must not infinite-loop)
    let mdns_info = MdnsServiceInfo {
        instance_name: "Test".into(),
        host_label: "test".into(),
        ipv4: Ipv4Addr::LOCALHOST,
        http_port: 47989,
        ttl_secs: 60,
    };
    let loop_pkt = [
        0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, // 1 question
        0xC0, 0x0C, // self-referencing DNS pointer at offset 12
        0, 12, 0, 1,
    ];
    assert!(!is_matching_query(&loop_pkt, &mdns_info));

    // Malformed crypto inputs
    assert!(aes_128_ecb_encrypt(&[0u8; 16], &[1, 2, 3]).is_err());
    assert!(aes_128_ecb_decrypt(&[0u8; 16], &[]).is_err());
    assert!(aes_128_cbc_decrypt(&[0u8; 16], &[0u8; 16], &[1, 2, 3]).is_err());
    assert!(aes_128_gcm_decrypt(&[0u8; 16], &[0u8; 12], b"abc", &[0u8; 16]).is_err());
    assert!(parse_cert_pem_to_der(b"not a pem").is_err());
}

#[test]
fn pairing_rejects_malformed_hex_and_out_of_order_phases() {
    let server_id = ServerIdentity::generate_rsa2048("TestHost").unwrap();
    let mut engine = PairingEngine::new(server_id, Duration::from_secs(30));

    // Phase 2/3/4 without Phase 1 must fail
    assert!(engine
        .phase2_client_challenge("uid", "00".repeat(16).as_str())
        .is_err());
    assert!(engine
        .phase3_server_challenge_resp("uid", "00".repeat(32).as_str())
        .is_err());
    assert!(engine
        .phase4_client_pairing_secret("uid", "00".repeat(32).as_str())
        .is_err());

    // Bad salt length / bad hex
    assert!(engine
        .phase1_get_server_cert("uid", "dev", "abcd", "abcd", "1234")
        .is_err());
    assert!(engine
        .phase1_get_server_cert("uid", "dev", "zzzz", "abcd", "1234")
        .is_err());
}
