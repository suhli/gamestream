//! Low-latency browser HDMI Live Preview engine (fMP4 over WebSocket -> Browser MSE).

pub mod fmp4;
pub mod hub;

pub use hub::{HdmiSignalState, HdmiStatusSnapshot, PreviewHub, PreviewStreamFrame};
