//! Rockchip RV1106 (Luckfox PicoKVM Base) hardware video backend.
//!
//! Uses a dual-process architecture:
//! - Rust `streamd` (static ARMv7 musl) supervises the native C `stream-capture` binary
//!   (compiled against Luckfox uClibc + RKMPI `librockit.so` / `librockchip_mpp.so` / `librga.so`).
//! - Encoded H.264/H.265 Annex-B frames and control commands flow over split local Unix Domain
//!   Sockets using a versioned binary protocol (`ipc` module), keeping raw YUYV/NV12 frames
//!   strictly inside hardware DMA-BUF memory.

pub mod ipc;
pub mod source;

use media_core::{
    AudioConfig, AudioError, AudioFrame, AudioSource, VideoCodec, VideoConfig, VideoEncoder,
    VideoError, VideoFrame, VideoPayload,
};
use serde::{Deserialize, Serialize};

pub use ipc::{CaptureStatus, SignalEvent};
pub use source::Rv1106VideoSource;

/// Configuration for the RV1106 dual-process HDMI capture & RKMPI VENC backend (`[rv1106]`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Rv1106Config {
    /// Path to the native uClibc `stream-capture` binary.
    pub capture_binary: String,
    /// V4L2 MPLANE video capture node (default `/dev/video0`).
    pub video_device: String,
    /// V4L2 HDMI receiver subdev node (default `/dev/v4l-subdev2`).
    pub subdev_device: String,
    /// Optional debugfs HDMI status file (default `/sys/kernel/debug/4-0050/hdmirx/status`).
    pub hdmi_status_file: String,
    /// ALSA capture device reserved for future HDMI I2S audio capture.
    pub hdmi_audio_device: String,
    /// V4L2 DMA-BUF capture buffer count (default 3).
    pub capture_buffers: u32,
    /// RKMPI VENC output stream buffer count (default 3).
    pub encoder_buffers: u32,
    /// GOP length in frames (default 60).
    pub gop: u32,
    /// Prefer low-latency rate-control tuning (zero B-frames, low re-encode limit).
    pub low_latency: bool,
    /// Rate control mode: `"cbr"` (default) or `"vbr"`.
    pub rc_mode: String,
    /// Allow RGA2 hardware scaling when client resolution differs from HDMI input.
    /// Never falls back to CPU software scaling.
    pub allow_hw_scale: bool,
    /// RKMPI VENC channel index (default 0).
    pub venc_channel: u32,
    /// Enable H.265 hardware encoding capability advertisement.
    pub enable_h265: bool,
    /// Maximum automatic subprocess restart attempts before failing permanently.
    pub max_restart_attempts: u32,
    /// Base exponential backoff (ms) before restarting a crashed `stream-capture` child.
    pub restart_base_backoff_ms: u64,
    /// Maximum exponential backoff (ms).
    pub restart_max_backoff_ms: u64,
    /// Minimum continuous uptime (secs) before resetting the crash restart budget.
    pub healthy_reset_secs: u64,
    /// Minimum continuous encoded frames before resetting the crash restart budget.
    pub healthy_reset_frames: u32,
    /// Consecutive frame read timeouts while `STREAMING && signal_locked` before triggering recovery.
    pub streaming_stall_timeouts: u32,
    /// Control IPC connect/command timeout (ms).
    pub ipc_timeout_ms: u64,
    /// Data socket read timeout (ms) before checking process/signal health.
    pub frame_read_timeout_ms: u64,
}

impl Default for Rv1106Config {
    fn default() -> Self {
        Self {
            capture_binary: "./stream-capture".to_string(),
            video_device: "/dev/video0".to_string(),
            subdev_device: "/dev/v4l-subdev2".to_string(),
            hdmi_status_file: "/sys/kernel/debug/4-0050/hdmirx/status".to_string(),
            hdmi_audio_device: "hw:0,0".to_string(),
            capture_buffers: 3,
            encoder_buffers: 3,
            gop: 60,
            low_latency: true,
            rc_mode: "cbr".to_string(),
            allow_hw_scale: false,
            venc_channel: 0,
            enable_h265: false,
            max_restart_attempts: 5,
            restart_base_backoff_ms: 250,
            restart_max_backoff_ms: 4_000,
            healthy_reset_secs: 5,
            healthy_reset_frames: 30,
            streaming_stall_timeouts: 6,
            ipc_timeout_ms: 2_000,
            frame_read_timeout_ms: 500,
        }
    }
}

impl Rv1106Config {
    pub fn supported_codecs(&self) -> Vec<VideoCodec> {
        let mut codecs = vec![VideoCodec::H264];
        if self.enable_h265 {
            codecs.push(VideoCodec::H265);
        }
        codecs
    }
}

/// Passthrough encoder adapter for RV1106 (encoding is performed in hardware inside `stream-capture`).
#[derive(Debug, Default)]
pub struct Rv1106VideoEncoder {
    config: VideoConfig,
}

impl VideoEncoder for Rv1106VideoEncoder {
    fn name(&self) -> &'static str {
        "rv1106-passthrough"
    }

    fn configure(&mut self, config: &VideoConfig) -> Result<(), VideoError> {
        self.config = *config;
        Ok(())
    }

    fn set_bitrate_kbps(&mut self, bitrate_kbps: u32) -> Result<(), VideoError> {
        self.config.bitrate_kbps = bitrate_kbps;
        Ok(())
    }

    fn request_idr(&mut self) {}

    fn encode(&mut self, input: VideoFrame) -> Result<VideoFrame, VideoError> {
        match &input.payload {
            VideoPayload::Encoded { .. } => Ok(input),
            VideoPayload::RawNv12 { .. } => Err(VideoError::Unsupported(
                "RV1106 hardware encoding runs inside stream-capture; raw frames must not traverse Rust IPC"
                    .into(),
            )),
        }
    }
}

/// Reserved placeholder for future RV1106 HDMI I2S ALSA audio capture.
pub struct Rv1106AudioSource;

impl AudioSource for Rv1106AudioSource {
    fn name(&self) -> &'static str {
        "rv1106-hdmi-audio"
    }

    fn configure(&mut self, _config: &AudioConfig) -> Result<(), AudioError> {
        Err(AudioError::Unavailable)
    }

    fn next_frame(&mut self) -> Result<AudioFrame, AudioError> {
        Err(AudioError::Unavailable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rv1106_source_reports_hardware_unavailable() {
        let cfg = Rv1106Config {
            capture_binary: "/nonexistent/path/stream-capture-missing".into(),
            ..Default::default()
        };
        let err = Rv1106VideoSource::new(cfg).err().unwrap();
        assert!(matches!(err, VideoError::HardwareUnavailable(_)));
    }

    #[test]
    fn rv1106_encoder_accepts_encoded_and_rejects_raw() {
        let mut enc = Rv1106VideoEncoder::default();
        let raw = VideoFrame {
            frame_index: 1,
            capture_pts_us: 0,
            capture_duration_us: 0,
            encode_duration_us: 0,
            frame_type: media_core::FrameType::Idr,
            payload: VideoPayload::RawNv12 {
                width: 1280,
                height: 720,
                data: bytes::Bytes::from_static(&[0u8; 4]),
            },
        };
        assert!(matches!(enc.encode(raw), Err(VideoError::Unsupported(_))));

        let encoded = VideoFrame {
            frame_index: 2,
            capture_pts_us: 16_666,
            capture_duration_us: 200,
            encode_duration_us: 3000,
            frame_type: media_core::FrameType::Idr,
            payload: VideoPayload::Encoded {
                codec: VideoCodec::H264,
                data: bytes::Bytes::from_static(&[0, 0, 0, 1, 0x65, 0x88]),
            },
        };
        assert!(enc.encode(encoded).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn rv1106_mock_subprocess_streaming_fragmented_ctrl_and_restart_budget() {
        use media_core::VideoSource;
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("gs-rv1106-mock-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let state_file = dir.join("runs.txt");
        let mock_script = dir.join("mock_capture.py");
        let script = r#"#!/usr/bin/env python3
import os, socket, struct, sys, time

MAGIC = 0x56525347
VER = 1
CMD_START = 0x0001
CMD_CONFIGURE = 0x0003
CMD_REQUEST_IDR = 0x0004
CMD_SET_BITRATE = 0x0005
CMD_QUERY_STATUS = 0x0006
CMD_SHUTDOWN = 0x0007
MSG_ACK = 0x0101
MSG_STATUS = 0x0102
MSG_EVT_SIGNAL = 0x0201
MSG_VIDEO_FRAME = 0x0301

args = sys.argv[1:]
ctrl_sock = args[args.index('--ctrl-sock') + 1]
data_sock = args[args.index('--data-sock') + 1]
state_file = os.environ['MOCK_STATE_FILE']
crash_runs = int(os.environ.get('MOCK_CRASH_RUNS', '0'))
stall_mode = os.environ.get('MOCK_STALL', '0') == '1'
fragment_evt = os.environ.get('MOCK_FRAGMENT_EVT', '0') == '1'

run_no = 0
if os.path.exists(state_file):
    run_no = int(open(state_file).read().strip() or '0')
run_no += 1
open(state_file, 'w').write(str(run_no))

def send_msg(sock, mtype, seq, payload):
    hdr = struct.pack('<IHHII', MAGIC, VER, mtype, seq, len(payload))
    sock.sendall(hdr + payload)

def recv_exact(sock, n):
    buf = bytearray()
    while len(buf) < n:
        chunk = sock.recv(n - len(buf))
        if not chunk:
            raise EOFError()
        buf.extend(chunk)
    return bytes(buf)

ctrl = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
ctrl.connect(ctrl_sock)
data = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
data.connect(data_sock)

codec = 1
bitrate = 15000
idr_next = True
frames_sent = 0
started = False
frag_sent = False

ctrl.settimeout(0.05)

while True:
    try:
        raw_hdr = recv_exact(ctrl, 16)
        _, _, mtype, seq, plen = struct.unpack('<IHHII', raw_hdr)
        body = recv_exact(ctrl, plen) if plen else b''
        if mtype == CMD_CONFIGURE:
            codec = body[0]
            bitrate = struct.unpack_from('<I', body, 16)[0]
            send_msg(ctrl, MSG_ACK, seq, struct.pack('<iI', 0, 2) + b'ok')
        elif mtype == CMD_START:
            started = True
            send_msg(ctrl, MSG_ACK, seq, struct.pack('<iI', 0, 2) + b'ok')
        elif mtype == CMD_REQUEST_IDR:
            idr_next = True
            send_msg(ctrl, MSG_ACK, seq, struct.pack('<iI', 0, 3) + b'idr')
        elif mtype == CMD_SET_BITRATE:
            bitrate = struct.unpack_from('<I', body, 0)[0]
            send_msg(ctrl, MSG_ACK, seq, struct.pack('<iI', 0, 2) + b'br')
        elif mtype == CMD_QUERY_STATUS:
            st = struct.pack('<BBBBIIIIIIIQQQQIIQIi',
                2, 1, codec, 1, 1920, 1080, 60000, 1920, 1080, bitrate, 60000,
                frames_sent, frames_sent, 0, 1, 300, 2500, 0, 1, 0)
            send_msg(ctrl, MSG_STATUS, seq, st)
        elif mtype == CMD_SHUTDOWN:
            try:
                send_msg(ctrl, MSG_ACK, seq, struct.pack('<iI', 0, 3) + b'bye')
            except BrokenPipeError:
                pass
            break
    except socket.timeout:
        pass
    except EOFError:
        break

    if started and fragment_evt and not frag_sent:
        frag_sent = True
        sig_payload = struct.pack('<BBHIIIII', 1, 0, 0, 1920, 1080, 60000, 0x56595559, 0)
        hdr = struct.pack('<IHHII', MAGIC, VER, MSG_EVT_SIGNAL, 1, len(sig_payload))
        # Split header and payload across a 60ms delay to test stateful partial read retention
        ctrl.sendall(hdr)
        time.sleep(0.06)
        ctrl.sendall(sig_payload)

    if started and not stall_mode:
        if run_no <= crash_runs and frames_sent >= 1:
            os._exit(42)
        frames_sent += 1
        is_key = 1 if (idr_next or frames_sent == 1) else 0
        idr_next = False
        annexb = b'\x00\x00\x00\x01\x67\x42\x00\x1f\x00\x00\x00\x01\x68\xce\x3c\x80\x00\x00\x00\x01\x65\x88' if is_key else b'\x00\x00\x00\x01\x41\x9a\x01\x02'
        meta = struct.pack('<IBBHIIIIQIIII',
            frames_sent, codec, is_key, 1, 1920, 1080, 60000, 0,
            int(time.monotonic() * 1_000_000), 250, 2100, len(annexb), 0)
        send_msg(data, MSG_VIDEO_FRAME, frames_sent, meta + annexb)
        time.sleep(0.005)
"#;
        std::fs::write(&mock_script, script).unwrap();
        let mut perms = std::fs::metadata(&mock_script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&mock_script, perms).unwrap();

        let vcfg = VideoConfig {
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 15_000,
            codec: VideoCodec::H264,
            intra_refresh: false,
        };

        // 1. Fragmented control event + IDR + SetBitrate + QueryStatus
        std::env::set_var("MOCK_STATE_FILE", &state_file);
        std::env::set_var("MOCK_CRASH_RUNS", "0");
        std::env::set_var("MOCK_STALL", "0");
        std::env::set_var("MOCK_FRAGMENT_EVT", "1");

        let cfg = Rv1106Config {
            capture_binary: mock_script.to_string_lossy().into_owned(),
            max_restart_attempts: 2,
            restart_base_backoff_ms: 15,
            restart_max_backoff_ms: 50,
            ipc_timeout_ms: 2_000,
            frame_read_timeout_ms: 250,
            ..Default::default()
        };
        let mut src = Rv1106VideoSource::new(cfg).unwrap();
        src.configure(&vcfg).unwrap();
        let f1 = src.next_frame().unwrap();
        assert_eq!(f1.frame_type, media_core::FrameType::Idr);
        src.set_bitrate_kbps(12_000).unwrap();
        let st = src.query_status().unwrap();
        assert_eq!(st.bitrate_kbps, 12_000);
        src.request_idr();
        let mut saw_idr = false;
        for _ in 0..8 {
            if src.next_frame().unwrap().frame_type == media_core::FrameType::Idr {
                saw_idr = true;
                break;
            }
        }
        assert!(saw_idr);
        drop(src);

        // 2. Restart budget enforcement: crashing after 1 frame MUST NOT reset budget!
        let _ = std::fs::remove_file(&state_file);
        std::env::set_var("MOCK_CRASH_RUNS", "5");
        std::env::set_var("MOCK_FRAGMENT_EVT", "0");
        let budget_cfg = Rv1106Config {
            capture_binary: mock_script.to_string_lossy().into_owned(),
            max_restart_attempts: 1,
            restart_base_backoff_ms: 10,
            restart_max_backoff_ms: 20,
            healthy_reset_secs: 5,
            healthy_reset_frames: 30,
            ipc_timeout_ms: 1_000,
            frame_read_timeout_ms: 200,
            ..Default::default()
        };
        let mut bsrc = Rv1106VideoSource::new(budget_cfg).unwrap();
        bsrc.configure(&vcfg).unwrap();
        // Run 1 produces 1 frame then crashes
        assert!(bsrc.next_frame().is_ok());
        assert!(matches!(bsrc.next_frame(), Err(VideoError::Disconnected)));
        // Restart #1 allowed (uses budget 1/1)
        bsrc.recover().unwrap();
        // Run 2 produces 1 frame then crashes -> budget must NOT have reset!
        assert!(bsrc.next_frame().is_ok());
        assert!(matches!(bsrc.next_frame(), Err(VideoError::Disconnected)));
        // Restart #2 must be rejected with HardwareUnavailable
        assert!(matches!(
            bsrc.recover(),
            Err(VideoError::HardwareUnavailable(_))
        ));
        drop(bsrc);

        // 3. Wedged live streaming child triggers bounded recovery via liveness status check
        let _ = std::fs::remove_file(&state_file);
        std::env::set_var("MOCK_CRASH_RUNS", "0");
        std::env::set_var("MOCK_STALL", "1");
        let stall_cfg = Rv1106Config {
            capture_binary: mock_script.to_string_lossy().into_owned(),
            max_restart_attempts: 1,
            restart_base_backoff_ms: 10,
            restart_max_backoff_ms: 20,
            streaming_stall_timeouts: 2,
            ipc_timeout_ms: 1_000,
            frame_read_timeout_ms: 100,
            ..Default::default()
        };
        let mut stall_src = Rv1106VideoSource::new(stall_cfg).unwrap();
        stall_src.configure(&vcfg).unwrap();
        assert!(matches!(stall_src.next_frame(), Err(VideoError::Io(_))));
        // Second timeout reaches streaming_stall_timeouts -> queries status (STREAMING+locked) -> Disconnected
        assert!(matches!(
            stall_src.next_frame(),
            Err(VideoError::Disconnected)
        ));
        drop(stall_src);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
