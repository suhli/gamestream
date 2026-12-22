//! Integration tests for `StreamBackendFactory` and the RV1106 dual-process backend:
//! - Verifies no silent fallback to synthetic video when RV1106 hardware/binary is unavailable.
//! - On Unix, verifies end-to-end `streamd` server + mock `stream-capture` subprocess IPC,
//!   IDR/bitrate propagation, and clean resource teardown on session stop/shutdown.

#[cfg(all(unix, feature = "backend-rv1106"))]
use std::sync::Arc;

use gamestream_server::{BackendFactory, ServerConfig, StreamBackendFactory};

#[cfg(not(feature = "backend-rv1106"))]
#[test]
fn rv1106_source_rejected_when_feature_disabled() {
    let mut cfg = ServerConfig::default();
    cfg.video.source = "rv1106".into();
    let factory = StreamBackendFactory::default();
    let err = factory.create_video_source(&cfg).err().unwrap();
    assert!(
        err.contains("backend-rv1106"),
        "expected feature-disabled RV1106 error, got: {err}"
    );
}

#[cfg(feature = "backend-rv1106")]
#[test]
fn rv1106_backend_never_falls_back_to_test_video_on_failure() {
    let mut cfg = ServerConfig::default();
    cfg.video.source = "rv1106".into();
    cfg.rv1106.capture_binary = "/nonexistent/path/stream-capture".into();

    let factory = StreamBackendFactory::default();
    let err = factory.create_video_source(&cfg).err().unwrap();
    assert!(
        err.contains("RV1106"),
        "expected explicit RV1106 error, got: {err}"
    );
}

#[cfg(feature = "backend-rv1106")]
#[test]
fn rv1106_config_toml_section_roundtrips() {
    let toml_text = r#"
[video]
source = "rv1106"
encoder = "passthrough"
codec = "h264"
width = 1920
height = 1080
fps = 60
bitrate_kbps = 15000
max_queue_frames = 2

[rv1106]
capture_binary = "./stream-capture"
video_device = "/dev/video0"
subdev_device = "/dev/v4l-subdev2"
capture_buffers = 3
encoder_buffers = 3
gop = 60
low_latency = true
"#;
    let cfg: ServerConfig = toml::from_str(toml_text).expect("valid PicoKVM TOML config");
    assert_eq!(cfg.video.source, "rv1106");
    assert_eq!(cfg.video.width, 1920);
    assert_eq!(cfg.video.height, 1080);
    assert_eq!(cfg.video.fps, 60);
    assert_eq!(cfg.video.bitrate_kbps, 15_000);
    assert_eq!(cfg.video.max_queue_frames, 2);
    assert_eq!(cfg.rv1106.capture_binary, "./stream-capture");
    assert_eq!(cfg.rv1106.video_device, "/dev/video0");
    assert_eq!(cfg.rv1106.subdev_device, "/dev/v4l-subdev2");
    assert_eq!(cfg.rv1106.capture_buffers, 3);
    assert_eq!(cfg.rv1106.encoder_buffers, 3);
    assert_eq!(cfg.rv1106.gop, 60);
    assert!(cfg.rv1106.low_latency);
}

#[cfg(feature = "backend-rv1106")]
#[tokio::test]
async fn rv1106_hevc_capability_is_consistent_across_serverinfo_and_rtsp() {
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::Arc;

    let tmp_dir = std::env::temp_dir().join(format!("gs-server-hevc-caps-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();

    let mut cfg = ServerConfig {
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
    cfg.video.source = "rv1106".into();
    cfg.video.width = 1280;
    cfg.video.height = 720;
    cfg.video.fps = 30;
    cfg.video.enable_h265 = false;
    cfg.rv1106.enable_h265 = true;

    let handle = gamestream_server::start_server(cfg, Arc::new(StreamBackendFactory::default()))
        .await
        .unwrap();
    let caps = handle.state.effective_rtsp_capabilities();
    assert!(caps.hevc_supported);
    assert_eq!(caps.max_width, 1280);
    assert_eq!(caps.max_height, 720);
    assert_eq!(caps.max_fps, 30);

    let modes = handle.state.effective_display_modes();
    assert!(modes
        .iter()
        .all(|m| m.width <= 1280 && m.height <= 720 && m.refresh_rate <= 30));

    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[cfg(all(unix, feature = "backend-rv1106"))]
#[tokio::test]
async fn rv1106_pipeline_starts_streams_handles_control_and_stops_cleanly() {
    use std::net::{IpAddr, Ipv4Addr};
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    use gamestream_server::start_server;

    let tmp_dir =
        std::env::temp_dir().join(format!("gs-server-rv1106-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();

    let log_file = tmp_dir.join("child_events.log");
    let mock_bin = tmp_dir.join("mock-stream-capture.py");
    let script = r#"#!/usr/bin/env python3
import os, socket, struct, sys, time

MAGIC = 0x56525347
VER = 1
CMD_START = 0x0001
CMD_CONFIGURE = 0x0003
CMD_REQUEST_IDR = 0x0004
CMD_SET_BITRATE = 0x0005
CMD_SHUTDOWN = 0x0007
MSG_ACK = 0x0101
MSG_VIDEO_FRAME = 0x0301

args = sys.argv[1:]
ctrl_sock = args[args.index('--ctrl-sock') + 1]
data_sock = args[args.index('--data-sock') + 1]
log_file = os.environ['MOCK_SERVER_LOG']

def log(s):
    with open(log_file, 'a') as f:
        f.write(s + '\n')

def send_msg(sock, mtype, seq, payload):
    sock.sendall(struct.pack('<IHHII', MAGIC, VER, mtype, seq, len(payload)) + payload)

def recv_exact(sock, n):
    buf = bytearray()
    while len(buf) < n:
        c = sock.recv(n - len(buf))
        if not c:
            raise EOFError()
        buf.extend(c)
    return bytes(buf)

ctrl = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
ctrl.connect(ctrl_sock)
data = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
data.connect(data_sock)
ctrl.settimeout(0.05)

started = False
seq_out = 0
idr_pending = True

while True:
    try:
        raw_hdr = recv_exact(ctrl, 16)
        _, _, mtype, seq, plen = struct.unpack('<IHHII', raw_hdr)
        body = recv_exact(ctrl, plen) if plen else b''
        if mtype == CMD_CONFIGURE:
            log('CONFIGURE')
            send_msg(ctrl, MSG_ACK, seq, struct.pack('<iI', 0, 2) + b'ok')
        elif mtype == CMD_START:
            started = True
            log('START')
            send_msg(ctrl, MSG_ACK, seq, struct.pack('<iI', 0, 2) + b'ok')
        elif mtype == CMD_REQUEST_IDR:
            idr_pending = True
            log('IDR')
            send_msg(ctrl, MSG_ACK, seq, struct.pack('<iI', 0, 3) + b'idr')
        elif mtype == CMD_SET_BITRATE:
            br = struct.unpack_from('<I', body, 0)[0]
            log(f'BITRATE:{br}')
            send_msg(ctrl, MSG_ACK, seq, struct.pack('<iI', 0, 2) + b'br')
        elif mtype == CMD_SHUTDOWN:
            log('SHUTDOWN')
            send_msg(ctrl, MSG_ACK, seq, struct.pack('<iI', 0, 3) + b'bye')
            break
    except socket.timeout:
        pass
    except EOFError:
        break

    if started:
        seq_out += 1
        is_key = 1 if idr_pending else 0
        idr_pending = False
        annexb = b'\x00\x00\x00\x01\x67\x42\x00\x1f\x00\x00\x00\x01\x68\xce\x3c\x80\x00\x00\x00\x01\x65\x88' if is_key else b'\x00\x00\x00\x01\x41\x9a\x01\x02'
        meta = struct.pack('<IBBHIIIIQIIII',
            seq_out, 1, is_key, 1, 1920, 1080, 60000, 0,
            int(time.monotonic() * 1_000_000), 200, 1800, len(annexb), 0)
        send_msg(data, MSG_VIDEO_FRAME, seq_out, meta + annexb)
        time.sleep(0.01)
"#;
    std::fs::write(&mock_bin, script).unwrap();
    let mut perms = std::fs::metadata(&mock_bin).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&mock_bin, perms).unwrap();
    std::env::set_var("MOCK_SERVER_LOG", &log_file);

    let mut cfg = ServerConfig {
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
    cfg.video.source = "rv1106".into();
    cfg.video.encoder = "passthrough".into();
    cfg.video.width = 1920;
    cfg.video.height = 1080;
    cfg.video.fps = 60;
    cfg.video.bitrate_kbps = 15_000;
    cfg.video.max_queue_frames = 2;
    cfg.rv1106.capture_binary = mock_bin.to_string_lossy().into_owned();
    cfg.rv1106.ipc_timeout_ms = 2_000;
    cfg.rv1106.frame_read_timeout_ms = 200;

    let handle = start_server(cfg, Arc::new(StreamBackendFactory::default()))
        .await
        .unwrap();

    // Launch a session and start the pipeline
    let (session, _) = handle
        .state
        .sessions
        .lock()
        .await
        .launch_or_resume(
            "client-1".into(),
            "fp-1".into(),
            1,
            "00112233445566778899AABBCCDDEEFF",
            1,
            1920,
            1080,
            60,
            false,
        )
        .unwrap();
    let _ = session;
    let streaming_session = handle.state.sessions.lock().await.mark_streaming().unwrap();
    handle
        .state
        .start_pipeline(streaming_session)
        .await
        .unwrap();

    // Allow frames to flow and dispatch dynamic IDR + bitrate updates
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(handle.state.request_video_idr().await);
    assert!(handle.state.set_video_bitrate_kbps(11_500).await);
    tokio::time::sleep(Duration::from_millis(120)).await;

    let snap = handle.state.metrics.snapshot();
    assert!(
        snap.video_frames_in >= 3,
        "expected frames from mock RV1106 capture process, got {}",
        snap.video_frames_in
    );

    // Graceful shutdown must cleanly terminate mock stream-capture
    handle.shutdown().await;

    let log_contents = std::fs::read_to_string(&log_file).unwrap_or_default();
    assert!(log_contents.contains("CONFIGURE"));
    assert!(log_contents.contains("START"));
    assert!(log_contents.contains("IDR"));
    assert!(log_contents.contains("BITRATE:11500"));
    assert!(log_contents.contains("SHUTDOWN"));

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

/// H3 + H4 regression: concurrent control first-peer timeout and stop_active_pipeline() must never
/// deadlock, and a superseded session's failed start_pipeline must never erase the replacement session.
#[tokio::test]
async fn h3_and_h4_stop_timeout_no_deadlock_and_replacement_session_preserved() {
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::Arc;
    use std::time::Duration;

    let tmp_dir = std::env::temp_dir().join(format!("gs-server-h3h4-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();

    let mut cfg = ServerConfig {
        bind_addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
        advertise_ip: Some(Ipv4Addr::LOCALHOST),
        http_port: 0,
        https_port: 0,
        rtsp_port: 0,
        video_port: 0,
        control_port: 0,
        audio_port: 0,
        mdns_enabled: false,
        session_timeout_secs: 1,
        data_dir: tmp_dir.join("data"),
        ..Default::default()
    };
    cfg.video.source = "test-synthetic".into();

    let handle = gamestream_server::start_server(
        cfg,
        Arc::new(StreamBackendFactory::default().with_pacing(false)),
    )
    .await
    .unwrap();

    let (s1, _) = handle
        .state
        .sessions
        .lock()
        .await
        .launch_or_resume(
            "client-1".into(),
            "fp-1".into(),
            1,
            "00112233445566778899AABBCCDDEEFF",
            1,
            1280,
            720,
            30,
            false,
        )
        .unwrap();
    let s1_stream = handle.state.sessions.lock().await.mark_streaming().unwrap();
    handle.state.start_pipeline(s1_stream).await.unwrap();

    // H3: Hold sessions lock past first-peer timeout (1s), then call stop_active_pipeline concurrently
    let sm_guard = handle.state.sessions.lock().await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let state_clone = handle.state.clone();
    let stop_task = tokio::spawn(async move {
        state_clone.stop_active_pipeline().await;
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(sm_guard);
    tokio::time::timeout(Duration::from_secs(3), stop_task)
        .await
        .expect("stop_active_pipeline deadlocked against control timeout")
        .unwrap();

    // H4: Launch replacement session s2; stale s1 start_pipeline MUST fail WITHOUT erasing s2
    let (s2, _) = handle
        .state
        .sessions
        .lock()
        .await
        .launch_or_resume(
            "client-1".into(),
            "fp-1".into(),
            1,
            "00112233445566778899AABBCCDDEEFF",
            2,
            1280,
            720,
            30,
            true,
        )
        .unwrap();
    assert_ne!(s1.session_id, s2.session_id);
    assert!(handle.state.start_pipeline(s1).await.is_err());
    let cur = handle.state.sessions.lock().await.active().cloned();
    assert_eq!(
        cur.as_ref().map(|s| s.session_id.as_str()),
        Some(s2.session_id.as_str()),
        "stale start_pipeline must never erase replacement session"
    );

    handle.shutdown().await;
    let _ = std::fs::remove_dir_all(&tmp_dir);
}

/// H5 & H6 regression:
/// - H5: Cancelling during restart backoff exits promptly and never spawns a second child.
/// - H6: Capture child stuck in RECOVERING with signal_locked=true exhausts restart budget
///   and tears down session instead of producing an endless blank session.
#[cfg(all(unix, feature = "backend-rv1106"))]
#[tokio::test]
async fn h5_cancel_during_backoff_and_h6_stuck_recovering_budget() {
    use std::net::{IpAddr, Ipv4Addr};
    use std::os::unix::fs::PermissionsExt;
    use std::time::{Duration, Instant};

    let tmp_dir = std::env::temp_dir().join(format!("gs-server-h5h6-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();

    // Mock 1 (H5): accepts CONFIGURE & START then immediately exits so source enters 1200ms backoff
    let log_h5 = tmp_dir.join("h5.log");
    let mock_h5 = tmp_dir.join("mock_h5.py");
    let script_h5 = format!(
        r#"#!/usr/bin/env python3
import socket, struct, sys
ctrl_p = data_p = None
i = 1
while i < len(sys.argv):
    if sys.argv[i] == "--ctrl-sock": ctrl_p = sys.argv[i+1]; i += 2
    elif sys.argv[i] == "--data-sock": data_p = sys.argv[i+1]; i += 2
    else: i += 1
cs = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); cs.connect(ctrl_p)
ds = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); ds.connect(data_p)
def rx(s, n):
    b = b""
    while len(b) < n:
        c = s.recv(n - len(b))
        if not c: raise EOFError()
        b += c
    return b
def ack(seq):
    p = struct.pack("<iI", 0, 2) + b"ok"
    cs.sendall(struct.pack("<IHHII", 0x56525347, 1, 0x0101, seq, len(p)) + p)
with open(r"{}", "a") as lf:
    lf.write("LAUNCH\n"); lf.flush()
    for _ in range(2):
        h = rx(cs, 16)
        _, _, mt, seq, plen = struct.unpack("<IHHII", h)
        if plen: rx(cs, plen)
        ack(seq)
        if mt == 0x0001:
            break
cs.close(); ds.close()
"#,
        log_h5.display()
    );
    std::fs::write(&mock_h5, script_h5).unwrap();
    let mut perms = std::fs::metadata(&mock_h5).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&mock_h5, perms).unwrap();

    let mut cfg = ServerConfig {
        bind_addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
        advertise_ip: Some(Ipv4Addr::LOCALHOST),
        http_port: 0,
        https_port: 0,
        rtsp_port: 0,
        video_port: 0,
        control_port: 0,
        audio_port: 0,
        mdns_enabled: false,
        data_dir: tmp_dir.join("data-h5"),
        ..Default::default()
    };
    cfg.video.source = "rv1106".into();
    cfg.rv1106.capture_binary = mock_h5.to_string_lossy().into_owned();
    cfg.rv1106.max_restart_attempts = 3;
    cfg.rv1106.restart_base_backoff_ms = 1_200;
    cfg.rv1106.restart_max_backoff_ms = 1_200;
    cfg.rv1106.frame_read_timeout_ms = 100;

    let handle = gamestream_server::start_server(cfg, Arc::new(StreamBackendFactory::default()))
        .await
        .unwrap();
    let _ = handle
        .state
        .sessions
        .lock()
        .await
        .launch_or_resume(
            "c1".into(),
            "fp1".into(),
            1,
            "00112233445566778899AABBCCDDEEFF",
            1,
            1280,
            720,
            60,
            false,
        )
        .unwrap();
    let ss = handle.state.sessions.lock().await.mark_streaming().unwrap();
    handle.state.start_pipeline(ss).await.unwrap();

    // Wait 150ms so child exits and producer enters 1200ms backoff, then cancel via shutdown
    tokio::time::sleep(Duration::from_millis(150)).await;
    let t0 = Instant::now();
    handle.shutdown().await;
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_millis(600),
        "cancellation during 1200ms backoff took too long: {elapsed:?}"
    );
    let launches = std::fs::read_to_string(&log_h5)
        .unwrap_or_default()
        .lines()
        .filter(|l| *l == "LAUNCH")
        .count();
    assert_eq!(launches, 1, "must NOT spawn a second child after cancel");

    // Mock 2 (H6): stays alive answering RECOVERING (state=3, signal_locked=1) with zero frames
    let mock_h6 = tmp_dir.join("mock_h6.py");
    let script_h6 = r#"#!/usr/bin/env python3
import socket, struct, sys
ctrl_p = data_p = None
i = 1
while i < len(sys.argv):
    if sys.argv[i] == "--ctrl-sock": ctrl_p = sys.argv[i+1]; i += 2
    elif sys.argv[i] == "--data-sock": data_p = sys.argv[i+1]; i += 2
    else: i += 1
cs = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); cs.connect(ctrl_p)
ds = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); ds.connect(data_p)
def rx(s, n):
    b = b""
    while len(b) < n:
        c = s.recv(n - len(b))
        if not c: raise EOFError()
        b += c
    return b
try:
    while True:
        h = rx(cs, 16)
        _, _, mt, seq, plen = struct.unpack("<IHHII", h)
        if plen: rx(cs, plen)
        if mt == 0x0006: # QUERY_STATUS -> state=3 (RECOVERING), signal_locked=1
            st = struct.pack("<BBBBIIIIIIIQQQQIIQIi", 3, 1, 1, 0, 1920, 1080, 60000, 1920, 1080, 15000, 0, 0, 0, 0, 0, 0, 0, 0, 0, -5)
            cs.sendall(struct.pack("<IHHII", 0x56525347, 1, 0x0102, seq, len(st)) + st)
        else:
            p = struct.pack("<iI", 0, 2) + b"ok"
            cs.sendall(struct.pack("<IHHII", 0x56525347, 1, 0x0101, seq, len(p)) + p)
            if mt == 0x0007:
                break
except Exception:
    pass
"#;
    std::fs::write(&mock_h6, script_h6).unwrap();
    let mut perms2 = std::fs::metadata(&mock_h6).unwrap().permissions();
    perms2.set_mode(0o755);
    std::fs::set_permissions(&mock_h6, perms2).unwrap();

    let mut cfg6 = ServerConfig {
        bind_addr: IpAddr::V4(Ipv4Addr::LOCALHOST),
        advertise_ip: Some(Ipv4Addr::LOCALHOST),
        http_port: 0,
        https_port: 0,
        rtsp_port: 0,
        video_port: 0,
        control_port: 0,
        audio_port: 0,
        mdns_enabled: false,
        data_dir: tmp_dir.join("data-h6"),
        ..Default::default()
    };
    cfg6.video.source = "rv1106".into();
    cfg6.rv1106.capture_binary = mock_h6.to_string_lossy().into_owned();
    cfg6.rv1106.max_restart_attempts = 1;
    cfg6.rv1106.restart_base_backoff_ms = 20;
    cfg6.rv1106.restart_max_backoff_ms = 20;
    cfg6.rv1106.frame_read_timeout_ms = 100;
    cfg6.rv1106.streaming_stall_timeouts = 2;

    let handle6 = gamestream_server::start_server(cfg6, Arc::new(StreamBackendFactory::default()))
        .await
        .unwrap();
    let _ = handle6
        .state
        .sessions
        .lock()
        .await
        .launch_or_resume(
            "c1".into(),
            "fp1".into(),
            1,
            "00112233445566778899AABBCCDDEEFF",
            1,
            1280,
            720,
            60,
            false,
        )
        .unwrap();
    let ss6 = handle6
        .state
        .sessions
        .lock()
        .await
        .mark_streaming()
        .unwrap();
    handle6.state.start_pipeline(ss6).await.unwrap();

    // Must exhaust the 1-restart budget and auto-terminate the blank session within 3s
    let wait_end = Instant::now() + Duration::from_secs(3);
    while Instant::now() < wait_end {
        if handle6.state.sessions.lock().await.active().is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        handle6.state.sessions.lock().await.active().is_none(),
        "stuck RECOVERING capture must exhaust restart budget and terminate session"
    );

    handle6.shutdown().await;
    let _ = std::fs::remove_dir_all(&tmp_dir);
}
