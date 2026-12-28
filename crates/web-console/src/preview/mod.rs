//! Low-latency browser HDMI Live Preview engines (WebRTC H.264/Opus + fMP4/MSE fallback).

pub mod fmp4;
pub mod hub;
pub mod webrtc;

pub use hub::{
    HdmiSignalState, HdmiStatusSnapshot, PreviewHub, PreviewStreamFrame, RawPreviewPacket,
};
pub use webrtc::{WebRtcOfferAnswer, WebRtcOfferError, WebRtcPreviewManager};
