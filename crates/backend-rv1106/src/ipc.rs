//! Versioned binary IPC v1 wire protocol between Rust `streamd` and native C `stream-capture`.
//!
//! Layout matches `native/rv1106-capture/include/ipc_proto.h` byte-for-byte in little-endian.
//! Video frames are transferred as raw Annex-B bytes preceded by a 48-byte binary metadata header
//! (never JSON or Base64).

use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

use bytes::Bytes;
use media_core::{FrameType, VideoCodec};

/// Magic bytes `'G', 'S', 'R', 'V'` in little-endian (`0x56525347`).
pub const IPC_MAGIC: u32 = 0x5652_5347;
pub const IPC_VERSION: u16 = 1;
pub const IPC_HEADER_SIZE: usize = 16;
pub const IPC_MAX_CTRL_PAYLOAD: usize = 4096;
pub const IPC_MAX_DATA_PAYLOAD: usize = 4 * 1024 * 1024;

pub const IPC_CONFIG_SIZE: usize = 44;
pub const IPC_STATUS_SIZE: usize = 88;
pub const IPC_SIGNAL_SIZE: usize = 24;
pub const IPC_FRAME_META_SIZE: usize = 48;
pub const IPC_AUDIO_META_SIZE: usize = 16;

pub const CODEC_H264: u8 = 1;
pub const CODEC_H265: u8 = 2;

pub const RC_CBR: u8 = 1;
pub const RC_VBR: u8 = 2;

pub const STATE_IDLE: u8 = 0;
pub const STATE_WAITING_SIGNAL: u8 = 1;
pub const STATE_STREAMING: u8 = 2;
pub const STATE_RECOVERING: u8 = 3;
pub const STATE_ERROR: u8 = 4;

pub const FRAME_FLAG_HAS_PARAM_SETS: u16 = 1 << 0;
pub const FRAME_FLAG_RECOVERY_IDR: u16 = 1 << 1;
pub const FRAME_FLAG_HW_SCALED: u16 = 1 << 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum MsgType {
    CmdStart = 0x0001,
    CmdStop = 0x0002,
    CmdConfigure = 0x0003,
    CmdRequestIdr = 0x0004,
    CmdSetBitrate = 0x0005,
    CmdQueryStatus = 0x0006,
    CmdShutdown = 0x0007,

    Ack = 0x0101,
    Status = 0x0102,

    EvtSignal = 0x0201,
    EvtError = 0x0202,
    EvtStats = 0x0203,

    VideoFrame = 0x0301,
    AudioFrame = 0x0302,
}

impl MsgType {
    pub fn from_u16(v: u16) -> Option<Self> {
        match v {
            0x0001 => Some(Self::CmdStart),
            0x0002 => Some(Self::CmdStop),
            0x0003 => Some(Self::CmdConfigure),
            0x0004 => Some(Self::CmdRequestIdr),
            0x0005 => Some(Self::CmdSetBitrate),
            0x0006 => Some(Self::CmdQueryStatus),
            0x0007 => Some(Self::CmdShutdown),
            0x0101 => Some(Self::Ack),
            0x0102 => Some(Self::Status),
            0x0201 => Some(Self::EvtSignal),
            0x0202 => Some(Self::EvtError),
            0x0203 => Some(Self::EvtStats),
            0x0301 => Some(Self::VideoFrame),
            0x0302 => Some(Self::AudioFrame),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IpcHeader {
    pub magic: u32,
    pub version: u16,
    pub msg_type: u16,
    pub seq: u32,
    pub payload_len: u32,
}

impl IpcHeader {
    pub fn new(msg_type: MsgType, seq: u32, payload_len: u32) -> Self {
        Self {
            magic: IPC_MAGIC,
            version: IPC_VERSION,
            msg_type: msg_type as u16,
            seq,
            payload_len,
        }
    }

    pub fn encode(&self) -> [u8; IPC_HEADER_SIZE] {
        let mut out = [0u8; IPC_HEADER_SIZE];
        out[0..4].copy_from_slice(&self.magic.to_le_bytes());
        out[4..6].copy_from_slice(&self.version.to_le_bytes());
        out[6..8].copy_from_slice(&self.msg_type.to_le_bytes());
        out[8..12].copy_from_slice(&self.seq.to_le_bytes());
        out[12..16].copy_from_slice(&self.payload_len.to_le_bytes());
        out
    }

    pub fn decode(buf: &[u8; IPC_HEADER_SIZE], max_payload: usize) -> io::Result<Self> {
        let magic = u32::from_le_bytes(buf[0..4].try_into().unwrap());
        let version = u16::from_le_bytes(buf[4..6].try_into().unwrap());
        let msg_type = u16::from_le_bytes(buf[6..8].try_into().unwrap());
        let seq = u32::from_le_bytes(buf[8..12].try_into().unwrap());
        let payload_len = u32::from_le_bytes(buf[12..16].try_into().unwrap());

        if magic != IPC_MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid IPC magic: 0x{magic:08x}"),
            ));
        }
        if version != IPC_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported IPC protocol version: {version}"),
            ));
        }
        if (payload_len as usize) > max_payload {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("IPC payload length {payload_len} exceeds limit {max_payload}"),
            ));
        }

        Ok(Self {
            magic,
            version,
            msg_type,
            seq,
            payload_len,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfigurePayload {
    pub codec: VideoCodec,
    pub rc_mode: u8,
    pub low_latency: bool,
    pub allow_hw_scale: bool,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub max_bitrate_kbps: u32,
    pub gop: u32,
    pub capture_buffers: u32,
    pub encoder_buffers: u32,
    pub venc_channel: u32,
}

impl ConfigurePayload {
    pub fn encode(&self) -> [u8; IPC_CONFIG_SIZE] {
        let mut out = [0u8; IPC_CONFIG_SIZE];
        out[0] = match self.codec {
            VideoCodec::H264 => CODEC_H264,
            VideoCodec::H265 => CODEC_H265,
        };
        out[1] = self.rc_mode;
        out[2] = u8::from(self.low_latency);
        out[3] = u8::from(self.allow_hw_scale);
        out[4..8].copy_from_slice(&self.width.to_le_bytes());
        out[8..12].copy_from_slice(&self.height.to_le_bytes());
        out[12..16].copy_from_slice(&self.fps.to_le_bytes());
        out[16..20].copy_from_slice(&self.bitrate_kbps.to_le_bytes());
        out[20..24].copy_from_slice(&self.max_bitrate_kbps.to_le_bytes());
        out[24..28].copy_from_slice(&self.gop.to_le_bytes());
        out[28..32].copy_from_slice(&self.capture_buffers.to_le_bytes());
        out[32..36].copy_from_slice(&self.encoder_buffers.to_le_bytes());
        out[36..40].copy_from_slice(&self.venc_channel.to_le_bytes());
        out[40..44].copy_from_slice(&0u32.to_le_bytes());
        out
    }

    pub fn decode(buf: &[u8]) -> io::Result<Self> {
        if buf.len() < IPC_CONFIG_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "configure payload too short",
            ));
        }
        let codec = match buf[0] {
            CODEC_H264 => VideoCodec::H264,
            CODEC_H265 => VideoCodec::H265,
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unknown codec id {other}"),
                ))
            }
        };
        Ok(Self {
            codec,
            rc_mode: buf[1],
            low_latency: buf[2] != 0,
            allow_hw_scale: buf[3] != 0,
            width: u32::from_le_bytes(buf[4..8].try_into().unwrap()),
            height: u32::from_le_bytes(buf[8..12].try_into().unwrap()),
            fps: u32::from_le_bytes(buf[12..16].try_into().unwrap()),
            bitrate_kbps: u32::from_le_bytes(buf[16..20].try_into().unwrap()),
            max_bitrate_kbps: u32::from_le_bytes(buf[20..24].try_into().unwrap()),
            gop: u32::from_le_bytes(buf[24..28].try_into().unwrap()),
            capture_buffers: u32::from_le_bytes(buf[28..32].try_into().unwrap()),
            encoder_buffers: u32::from_le_bytes(buf[32..36].try_into().unwrap()),
            venc_channel: u32::from_le_bytes(buf[36..40].try_into().unwrap()),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AckPayload {
    pub status_code: i32,
    pub detail: String,
}

impl AckPayload {
    pub fn decode(buf: &[u8]) -> io::Result<Self> {
        let Some(rest) = buf.get(8..) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ack payload too short",
            ));
        };
        let status_code = i32::from_le_bytes(buf[0..4].try_into().unwrap());
        let dlen = u32::from_le_bytes(buf[4..8].try_into().unwrap()) as usize;
        let Some(detail_bytes) = rest.get(..dlen) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ack detail truncated",
            ));
        };
        let detail = String::from_utf8_lossy(detail_bytes).into_owned();
        Ok(Self {
            status_code,
            detail,
        })
    }

    pub fn encode(&self) -> Vec<u8> {
        let bytes = self.detail.as_bytes();
        let mut out = Vec::with_capacity(8 + bytes.len());
        out.extend_from_slice(&self.status_code.to_le_bytes());
        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(bytes);
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CaptureStatus {
    pub state: u8,
    pub signal_locked: bool,
    pub codec: u8,
    pub rc_mode: u8,
    pub input_width: u32,
    pub input_height: u32,
    pub input_fps_milli: u32,
    pub output_width: u32,
    pub output_height: u32,
    pub bitrate_kbps: u32,
    pub actual_fps_milli: u32,
    pub frames_captured: u64,
    pub frames_encoded: u64,
    pub frames_dropped: u64,
    pub idr_count: u64,
    pub capture_avg_us: u32,
    pub encode_avg_us: u32,
    pub ipc_send_drops: u64,
    pub pipeline_rebuilds: u32,
    pub last_error_code: i32,
}

impl CaptureStatus {
    pub fn encode(&self) -> [u8; IPC_STATUS_SIZE] {
        let mut out = [0u8; IPC_STATUS_SIZE];
        out[0] = self.state;
        out[1] = u8::from(self.signal_locked);
        out[2] = self.codec;
        out[3] = self.rc_mode;
        out[4..8].copy_from_slice(&self.input_width.to_le_bytes());
        out[8..12].copy_from_slice(&self.input_height.to_le_bytes());
        out[12..16].copy_from_slice(&self.input_fps_milli.to_le_bytes());
        out[16..20].copy_from_slice(&self.output_width.to_le_bytes());
        out[20..24].copy_from_slice(&self.output_height.to_le_bytes());
        out[24..28].copy_from_slice(&self.bitrate_kbps.to_le_bytes());
        out[28..32].copy_from_slice(&self.actual_fps_milli.to_le_bytes());
        out[32..40].copy_from_slice(&self.frames_captured.to_le_bytes());
        out[40..48].copy_from_slice(&self.frames_encoded.to_le_bytes());
        out[48..56].copy_from_slice(&self.frames_dropped.to_le_bytes());
        out[56..64].copy_from_slice(&self.idr_count.to_le_bytes());
        out[64..68].copy_from_slice(&self.capture_avg_us.to_le_bytes());
        out[68..72].copy_from_slice(&self.encode_avg_us.to_le_bytes());
        out[72..80].copy_from_slice(&self.ipc_send_drops.to_le_bytes());
        out[80..84].copy_from_slice(&self.pipeline_rebuilds.to_le_bytes());
        out[84..88].copy_from_slice(&self.last_error_code.to_le_bytes());
        out
    }

    pub fn decode(buf: &[u8]) -> io::Result<Self> {
        if buf.len() < IPC_STATUS_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "status payload too short",
            ));
        }
        Ok(Self {
            state: buf[0],
            signal_locked: buf[1] != 0,
            codec: buf[2],
            rc_mode: buf[3],
            input_width: u32::from_le_bytes(buf[4..8].try_into().unwrap()),
            input_height: u32::from_le_bytes(buf[8..12].try_into().unwrap()),
            input_fps_milli: u32::from_le_bytes(buf[12..16].try_into().unwrap()),
            output_width: u32::from_le_bytes(buf[16..20].try_into().unwrap()),
            output_height: u32::from_le_bytes(buf[20..24].try_into().unwrap()),
            bitrate_kbps: u32::from_le_bytes(buf[24..28].try_into().unwrap()),
            actual_fps_milli: u32::from_le_bytes(buf[28..32].try_into().unwrap()),
            frames_captured: u64::from_le_bytes(buf[32..40].try_into().unwrap()),
            frames_encoded: u64::from_le_bytes(buf[40..48].try_into().unwrap()),
            frames_dropped: u64::from_le_bytes(buf[48..56].try_into().unwrap()),
            idr_count: u64::from_le_bytes(buf[56..64].try_into().unwrap()),
            capture_avg_us: u32::from_le_bytes(buf[64..68].try_into().unwrap()),
            encode_avg_us: u32::from_le_bytes(buf[68..72].try_into().unwrap()),
            ipc_send_drops: u64::from_le_bytes(buf[72..80].try_into().unwrap()),
            pipeline_rebuilds: u32::from_le_bytes(buf[80..84].try_into().unwrap()),
            last_error_code: i32::from_le_bytes(buf[84..88].try_into().unwrap()),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SignalEvent {
    pub locked: bool,
    pub reason: u8,
    pub width: u32,
    pub height: u32,
    pub fps_milli: u32,
    pub pixel_format_fourcc: u32,
}

impl SignalEvent {
    pub fn decode(buf: &[u8]) -> io::Result<Self> {
        if buf.len() < IPC_SIGNAL_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "signal event payload too short",
            ));
        }
        Ok(Self {
            locked: buf[0] != 0,
            reason: buf[1],
            width: u32::from_le_bytes(buf[4..8].try_into().unwrap()),
            height: u32::from_le_bytes(buf[8..12].try_into().unwrap()),
            fps_milli: u32::from_le_bytes(buf[12..16].try_into().unwrap()),
            pixel_format_fourcc: u32::from_le_bytes(buf[16..20].try_into().unwrap()),
        })
    }

    pub fn encode(&self) -> [u8; IPC_SIGNAL_SIZE] {
        let mut out = [0u8; IPC_SIGNAL_SIZE];
        out[0] = u8::from(self.locked);
        out[1] = self.reason;
        out[4..8].copy_from_slice(&self.width.to_le_bytes());
        out[8..12].copy_from_slice(&self.height.to_le_bytes());
        out[12..16].copy_from_slice(&self.fps_milli.to_le_bytes());
        out[16..20].copy_from_slice(&self.pixel_format_fourcc.to_le_bytes());
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorEvent {
    pub error_code: i32,
    pub fatal: bool,
    pub message: String,
}

impl ErrorEvent {
    pub fn decode(buf: &[u8]) -> io::Result<Self> {
        let Some(rest) = buf.get(12..) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "error event payload too short",
            ));
        };
        let error_code = i32::from_le_bytes(buf[0..4].try_into().unwrap());
        let fatal = buf[4] != 0;
        let mlen = u32::from_le_bytes(buf[8..12].try_into().unwrap()) as usize;
        let Some(msg_bytes) = rest.get(..mlen) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "error event message truncated",
            ));
        };
        let message = String::from_utf8_lossy(msg_bytes).into_owned();
        Ok(Self {
            error_code,
            fatal,
            message,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoFrameMeta {
    pub frame_seq: u32,
    pub codec: VideoCodec,
    pub frame_type: FrameType,
    pub flags: u16,
    pub width: u32,
    pub height: u32,
    pub fps_milli: u32,
    pub pts_us: u64,
    pub capture_us: u32,
    pub encode_us: u32,
    pub data_len: u32,
}

impl VideoFrameMeta {
    pub fn encode(&self) -> [u8; IPC_FRAME_META_SIZE] {
        let mut out = [0u8; IPC_FRAME_META_SIZE];
        out[0..4].copy_from_slice(&self.frame_seq.to_le_bytes());
        out[4] = match self.codec {
            VideoCodec::H264 => CODEC_H264,
            VideoCodec::H265 => CODEC_H265,
        };
        out[5] = u8::from(self.frame_type == FrameType::Idr);
        out[6..8].copy_from_slice(&self.flags.to_le_bytes());
        out[8..12].copy_from_slice(&self.width.to_le_bytes());
        out[12..16].copy_from_slice(&self.height.to_le_bytes());
        out[16..20].copy_from_slice(&self.fps_milli.to_le_bytes());
        out[20..24].copy_from_slice(&0u32.to_le_bytes());
        out[24..32].copy_from_slice(&self.pts_us.to_le_bytes());
        out[32..36].copy_from_slice(&self.capture_us.to_le_bytes());
        out[36..40].copy_from_slice(&self.encode_us.to_le_bytes());
        out[40..44].copy_from_slice(&self.data_len.to_le_bytes());
        out[44..48].copy_from_slice(&0u32.to_le_bytes());
        out
    }

    pub fn decode(buf: &[u8]) -> io::Result<Self> {
        if buf.len() < IPC_FRAME_META_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "video frame meta too short",
            ));
        }
        let codec = match buf[4] {
            CODEC_H264 => VideoCodec::H264,
            CODEC_H265 => VideoCodec::H265,
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unknown frame codec {other}"),
                ))
            }
        };
        Ok(Self {
            frame_seq: u32::from_le_bytes(buf[0..4].try_into().unwrap()),
            codec,
            frame_type: if buf[5] != 0 {
                FrameType::Idr
            } else {
                FrameType::PFrame
            },
            flags: u16::from_le_bytes(buf[6..8].try_into().unwrap()),
            width: u32::from_le_bytes(buf[8..12].try_into().unwrap()),
            height: u32::from_le_bytes(buf[12..16].try_into().unwrap()),
            fps_milli: u32::from_le_bytes(buf[16..20].try_into().unwrap()),
            pts_us: u64::from_le_bytes(buf[24..32].try_into().unwrap()),
            capture_us: u32::from_le_bytes(buf[32..36].try_into().unwrap()),
            encode_us: u32::from_le_bytes(buf[36..40].try_into().unwrap()),
            data_len: u32::from_le_bytes(buf[40..44].try_into().unwrap()),
        })
    }
}

/// Persistent stateful stream frame decoder that retains partial header/body progress across
/// `WouldBlock`/`TimedOut` boundaries so fragmented messages are never desynchronized.
#[derive(Debug)]
pub struct StreamFrameReader {
    max_payload: usize,
    hdr_buf: [u8; IPC_HEADER_SIZE],
    hdr_read: usize,
    current_hdr: Option<IpcHeader>,
    body_buf: Vec<u8>,
    body_read: usize,
    partial_started_at: Option<Instant>,
}

impl StreamFrameReader {
    pub fn new(max_payload: usize) -> Self {
        Self {
            max_payload,
            hdr_buf: [0u8; IPC_HEADER_SIZE],
            hdr_read: 0,
            current_hdr: None,
            body_buf: Vec::new(),
            body_read: 0,
            partial_started_at: None,
        }
    }

    /// True if at least one byte of an incomplete frame is currently buffered.
    pub fn is_in_progress(&self) -> bool {
        self.hdr_read > 0 || self.current_hdr.is_some()
    }

    /// Attempt to advance reading one complete message.
    /// - Returns `Ok(Some((hdr, body)))` when a complete message is assembled.
    /// - Returns `Ok(None)` when the underlying reader returned `WouldBlock`/`TimedOut`
    ///   without exceeding `partial_deadline` for an in-progress message.
    /// - Returns `Err(_)` on EOF, protocol violation, I/O error, or stalled partial message.
    pub fn poll_next<R: Read>(
        &mut self,
        reader: &mut R,
        partial_deadline: Duration,
    ) -> io::Result<Option<(IpcHeader, Vec<u8>)>> {
        loop {
            // Check absolute deadline on every iteration (including after short reads or EINTR)
            // so a slow trickle sender cannot bypass `partial_deadline`.
            if let Some(started) = self.partial_started_at {
                if started.elapsed() >= partial_deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "stalled or slow mid-message IPC read exceeded deadline",
                    ));
                }
            }
            if let Some(hdr) = self.current_hdr {
                let target = hdr.payload_len as usize;
                if self.body_read == target {
                    let body = std::mem::take(&mut self.body_buf);
                    self.current_hdr = None;
                    self.hdr_read = 0;
                    self.body_read = 0;
                    self.partial_started_at = None;
                    return Ok(Some((hdr, body)));
                }
                match reader.read(&mut self.body_buf[self.body_read..target]) {
                    Ok(0) => {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "IPC peer closed connection mid-payload",
                        ))
                    }
                    Ok(n) => {
                        self.body_read += n;
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e)
                        if e.kind() == io::ErrorKind::WouldBlock
                            || e.kind() == io::ErrorKind::TimedOut =>
                    {
                        if let Some(started) = self.partial_started_at {
                            if started.elapsed() >= partial_deadline {
                                return Err(io::Error::new(
                                    io::ErrorKind::TimedOut,
                                    "stalled mid-message IPC payload read",
                                ));
                            }
                        }
                        return Ok(None);
                    }
                    Err(e) => return Err(e),
                }
            } else {
                match reader.read(&mut self.hdr_buf[self.hdr_read..IPC_HEADER_SIZE]) {
                    Ok(0) => {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "IPC peer closed connection",
                        ))
                    }
                    Ok(n) => {
                        if self.hdr_read == 0 {
                            self.partial_started_at = Some(Instant::now());
                        }
                        self.hdr_read += n;
                        if self.hdr_read == IPC_HEADER_SIZE {
                            let hdr = IpcHeader::decode(&self.hdr_buf, self.max_payload)?;
                            let target = hdr.payload_len as usize;
                            self.body_buf = vec![0u8; target];
                            self.body_read = 0;
                            self.current_hdr = Some(hdr);
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e)
                        if e.kind() == io::ErrorKind::WouldBlock
                            || e.kind() == io::ErrorKind::TimedOut =>
                    {
                        if self.hdr_read > 0 {
                            if let Some(started) = self.partial_started_at {
                                if started.elapsed() >= partial_deadline {
                                    return Err(io::Error::new(
                                        io::ErrorKind::TimedOut,
                                        "stalled mid-message IPC header read",
                                    ));
                                }
                            }
                        }
                        return Ok(None);
                    }
                    Err(e) => return Err(e),
                }
            }
        }
    }
}

/// Audio frame metadata matching `gs_ipc_audio_meta_t` (16 bytes LE).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFrameMeta {
    pub pts_us: u64,
    pub samples_per_ch: u32,
    pub data_len: u32,
}

impl AudioFrameMeta {
    pub fn decode(buf: &[u8]) -> io::Result<Self> {
        if buf.len() < IPC_AUDIO_META_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "audio frame meta too short",
            ));
        }
        Ok(Self {
            pts_us: u64::from_le_bytes(buf[0..8].try_into().unwrap()),
            samples_per_ch: u32::from_le_bytes(buf[8..12].try_into().unwrap()),
            data_len: u32::from_le_bytes(buf[12..16].try_into().unwrap()),
        })
    }
}

/// Decode a complete `AudioFrame` message payload into metadata + raw Opus bytes.
pub fn decode_audio_frame_message(
    hdr: &IpcHeader,
    body: Vec<u8>,
) -> io::Result<(AudioFrameMeta, Bytes)> {
    if hdr.msg_type != MsgType::AudioFrame as u16 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected audio channel msg_type 0x{:04x}", hdr.msg_type),
        ));
    }
    if body.len() < IPC_AUDIO_META_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "audio frame payload shorter than metadata header",
        ));
    }
    let meta = AudioFrameMeta::decode(&body[..IPC_AUDIO_META_SIZE])?;
    let expected_data_len = body.len() - IPC_AUDIO_META_SIZE;
    if meta.data_len as usize != expected_data_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "audio frame data_len {} mismatches envelope {}",
                meta.data_len, expected_data_len
            ),
        ));
    }
    let payload = Bytes::from(body).slice(IPC_AUDIO_META_SIZE..);
    Ok((meta, payload))
}

/// Decode a complete `VideoFrame` message payload into metadata + raw Annex-B bytes.
pub fn decode_video_frame_message(
    hdr: &IpcHeader,
    body: Vec<u8>,
) -> io::Result<(VideoFrameMeta, Bytes)> {
    if hdr.msg_type != MsgType::VideoFrame as u16 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected data channel msg_type 0x{:04x}", hdr.msg_type),
        ));
    }
    if body.len() < IPC_FRAME_META_SIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "video frame payload shorter than metadata header",
        ));
    }
    let meta = VideoFrameMeta::decode(&body[..IPC_FRAME_META_SIZE])?;
    let expected_data_len = body.len() - IPC_FRAME_META_SIZE;
    if meta.data_len as usize != expected_data_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "video frame data_len {} mismatches envelope {}",
                meta.data_len, expected_data_len
            ),
        ));
    }
    let payload = Bytes::from(body).slice(IPC_FRAME_META_SIZE..);
    Ok((meta, payload))
}

/// Write all bytes handling `Interrupted` (`EINTR`) and short writes.
pub fn write_all_retry<W: Write>(writer: &mut W, mut buf: &[u8]) -> io::Result<()> {
    while !buf.is_empty() {
        match writer.write(buf) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "IPC zero-byte write",
                ))
            }
            Ok(n) => buf = &buf[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Send one framed IPC message (16-byte header + payload).
pub fn write_ipc_message<W: Write>(
    writer: &mut W,
    msg_type: MsgType,
    seq: u32,
    payload: &[u8],
) -> io::Result<()> {
    let hdr = IpcHeader::new(msg_type, seq, payload.len() as u32);
    write_all_retry(writer, &hdr.encode())?;
    if !payload.is_empty() {
        write_all_retry(writer, payload)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn ipc_header_and_payload_roundtrip() {
        let cfg = ConfigurePayload {
            codec: VideoCodec::H265,
            rc_mode: RC_VBR,
            low_latency: true,
            allow_hw_scale: false,
            width: 1920,
            height: 1080,
            fps: 60,
            bitrate_kbps: 15_000,
            max_bitrate_kbps: 20_000,
            gop: 60,
            capture_buffers: 3,
            encoder_buffers: 3,
            venc_channel: 0,
        };
        let mut wire = Vec::new();
        write_ipc_message(&mut wire, MsgType::CmdConfigure, 7, &cfg.encode()).unwrap();

        let mut cursor = Cursor::new(wire);
        let mut reader = StreamFrameReader::new(IPC_MAX_CTRL_PAYLOAD);
        let (hdr, payload) = reader
            .poll_next(&mut cursor, Duration::from_secs(1))
            .unwrap()
            .unwrap();
        assert_eq!(hdr.seq, 7);
        assert_eq!(hdr.msg_type, MsgType::CmdConfigure as u16);
        let decoded = ConfigurePayload::decode(&payload).unwrap();
        assert_eq!(decoded, cfg);
    }

    #[test]
    fn ipc_rejects_oversized_corrupt_and_u32_max_nested_lengths() {
        let bad = IpcHeader::new(MsgType::VideoFrame, 1, (IPC_MAX_DATA_PAYLOAD + 1) as u32);
        assert!(IpcHeader::decode(&bad.encode(), IPC_MAX_DATA_PAYLOAD).is_err());

        let mut corrupt = IpcHeader::new(MsgType::CmdStart, 1, 0).encode();
        corrupt[0] ^= 0xFF;
        assert!(IpcHeader::decode(&corrupt, IPC_MAX_CTRL_PAYLOAD).is_err());

        let mut bad_ver = IpcHeader::new(MsgType::CmdStart, 1, 0).encode();
        bad_ver[4] = 99;
        assert!(IpcHeader::decode(&bad_ver, IPC_MAX_CTRL_PAYLOAD).is_err());

        // 32-bit overflow regression test: u32::MAX nested lengths must return Err, never wrap/panic
        let mut ack_overflow = [0u8; 16];
        ack_overflow[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(AckPayload::decode(&ack_overflow).is_err());

        let mut err_overflow = [0u8; 16];
        err_overflow[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(ErrorEvent::decode(&err_overflow).is_err());
    }

    #[test]
    fn stateful_reader_preserves_fragmented_frames_across_wouldblock() {
        struct FragmentedReader {
            data: Vec<u8>,
            pos: usize,
            yield_block: bool,
        }
        impl Read for FragmentedReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.pos >= self.data.len() {
                    return Ok(0);
                }
                if self.yield_block {
                    self.yield_block = false;
                    return Err(io::Error::new(io::ErrorKind::WouldBlock, "fragment pause"));
                }
                self.yield_block = true;
                let n = buf.len().min(3).min(self.data.len() - self.pos);
                buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
                self.pos += n;
                Ok(n)
            }
        }

        let sig = SignalEvent {
            locked: true,
            reason: 0,
            width: 1920,
            height: 1080,
            fps_milli: 60_000,
            pixel_format_fourcc: 0x5659_5559,
        };
        let mut wire = Vec::new();
        write_ipc_message(&mut wire, MsgType::EvtSignal, 5, &sig.encode()).unwrap();

        let mut src = FragmentedReader {
            data: wire,
            pos: 0,
            yield_block: false,
        };
        let mut decoder = StreamFrameReader::new(IPC_MAX_CTRL_PAYLOAD);
        let mut got = None;
        for _ in 0..50 {
            if let Some(msg) = decoder.poll_next(&mut src, Duration::from_secs(2)).unwrap() {
                got = Some(msg);
                break;
            }
        }
        let (hdr, body) = got.expect("fragmented message must reassemble cleanly");
        assert_eq!(hdr.seq, 5);
        assert_eq!(SignalEvent::decode(&body).unwrap(), sig);
    }

    #[test]
    fn large_idr_video_frame_roundtrip() {
        let large_idr = vec![0x65u8; 512 * 1024];
        let meta = VideoFrameMeta {
            frame_seq: 99,
            codec: VideoCodec::H264,
            frame_type: FrameType::Idr,
            flags: FRAME_FLAG_HAS_PARAM_SETS,
            width: 1920,
            height: 1080,
            fps_milli: 60_000,
            pts_us: 123_456_789,
            capture_us: 420,
            encode_us: 3_100,
            data_len: large_idr.len() as u32,
        };
        let mut wire = Vec::new();
        let hdr = IpcHeader::new(
            MsgType::VideoFrame,
            99,
            (IPC_FRAME_META_SIZE + large_idr.len()) as u32,
        );
        wire.extend_from_slice(&hdr.encode());
        wire.extend_from_slice(&meta.encode());
        wire.extend_from_slice(&large_idr);

        let mut cursor = Cursor::new(wire);
        let mut reader = StreamFrameReader::new(IPC_MAX_DATA_PAYLOAD);
        let (out_hdr, out_body) = reader
            .poll_next(&mut cursor, Duration::from_secs(1))
            .unwrap()
            .unwrap();
        let (out_meta, out_data) = decode_video_frame_message(&out_hdr, out_body).unwrap();
        assert_eq!(out_meta, meta);
        assert_eq!(out_data.len(), 512 * 1024);
    }
}
