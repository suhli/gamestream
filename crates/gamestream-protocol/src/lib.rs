//! Clean-room Rust implementation of the GameStream / Sunshine protocol compatible with Moonlight.

pub mod audio_rtp;
pub mod control;
pub mod crypto;
pub mod enet;
pub mod fec;
pub mod mdns;
pub mod pairing;
pub mod rtsp;
pub mod video_rtp;
pub mod xml;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Sunshine / GameStream Gen 7 compatibility version reported in `/serverinfo`.
pub const APP_VERSION: &str = "7.1.431.-1";
/// GeForce Experience compatibility version string expected by Moonlight clients.
pub const GFE_VERSION: &str = "3.23.0.74";
/// Fixed application ID for the single HDMI Input entry.
pub const HDMI_APP_ID: u32 = 1;
/// Fixed application title for the single HDMI Input entry.
pub const HDMI_APP_TITLE: &str = "HDMI Input";

/// Default GameStream ports (matching Sunshine / NVIDIA GameStream).
pub const DEFAULT_HTTP_PORT: u16 = 47989;
pub const DEFAULT_HTTPS_PORT: u16 = 47984;
pub const DEFAULT_RTSP_PORT: u16 = 48010;
pub const DEFAULT_VIDEO_PORT: u16 = 47998;
pub const DEFAULT_CONTROL_PORT: u16 = 47999;
pub const DEFAULT_AUDIO_PORT: u16 = 48000;

/// Bitmask constants for `<ServerCodecModeSupport>` (matches `moonlight-common-c` `SCM_*`).
pub mod codec_support {
    pub const H264: u32 = 0x0000_0001;
    pub const HEVC: u32 = 0x0000_0100;
    pub const HEVC_MAIN10: u32 = 0x0000_0200;
    pub const AV1_MAIN8: u32 = 0x0001_0000;
    pub const AV1_MAIN10: u32 = 0x0002_0000;
}

/// Bitmask constants for Sunshine stream encryption negotiation (`SS_ENC_*`).
pub mod encryption_flags {
    pub const NONE: u32 = 0x00;
    pub const CONTROL_V2: u32 = 0x01;
    pub const VIDEO: u32 = 0x02;
    pub const AUDIO: u32 = 0x04;
    pub const ALL_SUPPORTED: u32 = CONTROL_V2 | VIDEO | AUDIO;
}

/// Display mode advertised in `/serverinfo`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayMode {
    pub width: u32,
    pub height: u32,
    pub refresh_rate: u32,
}

/// Phase 1 supported SDR display modes.
pub const SUPPORTED_DISPLAY_MODES: [DisplayMode; 4] = [
    DisplayMode {
        width: 1280,
        height: 720,
        refresh_rate: 30,
    },
    DisplayMode {
        width: 1280,
        height: 720,
        refresh_rate: 60,
    },
    DisplayMode {
        width: 1920,
        height: 1080,
        refresh_rate: 30,
    },
    DisplayMode {
        width: 1920,
        height: 1080,
        refresh_rate: 60,
    },
];

/// Common protocol error type.
#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("crypto error: {0}")]
    Crypto(String),
    #[error("invalid certificate: {0}")]
    Certificate(String),
    #[error("pairing error: {0}")]
    Pairing(String),
    #[error("malformed packet: {0}")]
    MalformedPacket(String),
    #[error("rtsp protocol error: {0}")]
    Rtsp(String),
    #[error("fec error: {0}")]
    Fec(String),
    #[error("replay or invalid sequence number: {0}")]
    ReplayDetected(u32),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}
