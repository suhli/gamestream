//! Video source and encoder traits with support for pre-encoded passthrough.

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Supported video codecs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodec {
    H264,
    H265,
}

impl VideoCodec {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::H265 => "h265",
        }
    }
}

/// Encoded frame classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FrameType {
    /// Instantaneous Decoder Refresh (keyframe / I-frame).
    Idr,
    /// Inter-predicted frame (P-frame).
    PFrame,
}

/// Negotiated / configured video stream parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub codec: VideoCodec,
    pub intra_refresh: bool,
}

impl Default for VideoConfig {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            fps: 60,
            bitrate_kbps: 10_000,
            codec: VideoCodec::H264,
            intra_refresh: false,
        }
    }
}

/// Video frame payload emitted by a [`VideoSource`].
#[derive(Debug, Clone)]
pub enum VideoPayload {
    /// Already encoded Annex-B bitstream (e.g., pre-encoded fixture or RKMPI VENC output).
    Encoded { codec: VideoCodec, data: Bytes },
    /// Uncompressed NV12/YUYV frame for encoders that take raw pixels.
    RawNv12 {
        width: u32,
        height: u32,
        data: Bytes,
    },
}

/// A single video frame moving through the pipeline.
#[derive(Debug, Clone)]
pub struct VideoFrame {
    pub frame_index: u32,
    /// Monotonic capture timestamp in microseconds.
    pub capture_pts_us: u64,
    /// Measured capture duration in microseconds (excluding transport).
    pub capture_duration_us: u32,
    /// Measured encode duration in microseconds (`0` for pre-encoded passthrough).
    pub encode_duration_us: u32,
    pub frame_type: FrameType,
    pub payload: VideoPayload,
}

impl VideoFrame {
    pub fn encoded_bytes(&self) -> Option<&[u8]> {
        match &self.payload {
            VideoPayload::Encoded { data, .. } => Some(data.as_ref()),
            VideoPayload::RawNv12 { .. } => None,
        }
    }

    pub fn encoded_codec(&self) -> Option<VideoCodec> {
        match &self.payload {
            VideoPayload::Encoded { codec, .. } => Some(*codec),
            VideoPayload::RawNv12 { .. } => None,
        }
    }
}

/// Video pipeline errors.
#[derive(Debug, Error)]
pub enum VideoError {
    #[error("video source disconnected")]
    Disconnected,
    #[error("video source end of stream")]
    EndOfStream,
    #[error("unsupported video format or codec: {0}")]
    Unsupported(String),
    #[error("encoder error: {0}")]
    Encoder(String),
    #[error("hardware backend unavailable: {0}")]
    HardwareUnavailable(String),
    #[error("video I/O error: {0}")]
    Io(String),
}

/// Source of video frames (pre-encoded file, synthetic generator, V4L2, RKMPI VI/VENC).
pub trait VideoSource: Send {
    fn name(&self) -> &'static str;

    /// Configure or reconfigure the video source before/during streaming.
    fn configure(&mut self, config: &VideoConfig) -> Result<(), VideoError>;

    /// Request that the next frame (if encoded by source) be an IDR keyframe.
    fn request_idr(&mut self) {}

    /// Update target bitrate if the source performs integrated hardware encoding.
    fn set_bitrate_kbps(&mut self, _bitrate_kbps: u32) -> Result<(), VideoError> {
        Ok(())
    }

    /// Acquire the next video frame (blocking or paced to source cadence).
    fn next_frame(&mut self) -> Result<VideoFrame, VideoError>;

    /// Attempt to recover after a transient disconnect (e.g., HDMI signal loss).
    fn recover(&mut self) -> Result<(), VideoError> {
        Ok(())
    }
}

/// Video encoder abstraction supporting both real encoders and zero-copy passthrough.
pub trait VideoEncoder: Send {
    fn name(&self) -> &'static str;

    fn configure(&mut self, config: &VideoConfig) -> Result<(), VideoError>;

    fn set_bitrate_kbps(&mut self, bitrate_kbps: u32) -> Result<(), VideoError>;

    fn request_idr(&mut self);

    fn encode(&mut self, input: VideoFrame) -> Result<VideoFrame, VideoError>;

    fn recover(&mut self) -> Result<(), VideoError> {
        Ok(())
    }
}

/// Zero-reencode passthrough encoder for pre-encoded sources and hardware VI+VENC pipelines.
#[derive(Debug, Default)]
pub struct PassthroughVideoEncoder {
    config: VideoConfig,
    pending_idr: bool,
}

impl PassthroughVideoEncoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn take_pending_idr(&mut self) -> bool {
        let was = self.pending_idr;
        self.pending_idr = false;
        was
    }
}

impl VideoEncoder for PassthroughVideoEncoder {
    fn name(&self) -> &'static str {
        "passthrough"
    }

    fn configure(&mut self, config: &VideoConfig) -> Result<(), VideoError> {
        self.config = *config;
        Ok(())
    }

    fn set_bitrate_kbps(&mut self, bitrate_kbps: u32) -> Result<(), VideoError> {
        self.config.bitrate_kbps = bitrate_kbps;
        Ok(())
    }

    fn request_idr(&mut self) {
        self.pending_idr = true;
    }

    fn encode(&mut self, input: VideoFrame) -> Result<VideoFrame, VideoError> {
        match &input.payload {
            VideoPayload::Encoded { .. } => Ok(input),
            VideoPayload::RawNv12 { .. } => Err(VideoError::Unsupported(
                "passthrough encoder requires pre-encoded VideoPayload::Encoded frames".into(),
            )),
        }
    }
}
