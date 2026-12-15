//! Media pipeline core types, traits, Annex-B H.264/H.265 parser, and bounded queues.

pub mod annexb;
pub mod audio;
pub mod queue;
pub mod video;

pub use annexb::{AccessUnit, AnnexBParser, H264NalType, H265NalType, NalUnit, ParameterSetCache};
pub use audio::{
    AudioCodec, AudioConfig, AudioError, AudioFrame, AudioPayload, AudioSource, OpusEncoder,
    PassthroughOrSilenceOpusEncoder,
};
pub use queue::{BoundedFrameQueue, PushOutcome};
pub use video::{
    FrameType, PassthroughVideoEncoder, VideoCodec, VideoConfig, VideoEncoder, VideoError,
    VideoFrame, VideoPayload, VideoSource,
};
