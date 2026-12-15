//! Rockchip RV1106 (Luckfox PicoKVM Base) hardware backend boundary.
//!
//! # Hardware Status
//! Hardware and the official RV1106 RKMPI C SDK (`rk_mpi_vi.h`, `rk_mpi_vpss.h`, `rk_mpi_venc.h`,
//! `librockit.so`) are not yet connected. This crate intentionally defines only the configuration,
//! capability descriptors, and trait boundaries without fabricating runnable hardware drivers.

use media_core::{
    AudioConfig, AudioError, AudioFrame, AudioSource, VideoCodec, VideoConfig, VideoEncoder,
    VideoError, VideoFrame, VideoSource,
};
use serde::{Deserialize, Serialize};

/// Configuration for future Rockchip RV1106 VI -> VPSS -> VENC + HDMI audio capture.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Rv1106Config {
    /// V4L2/CSI device path for TC358743 HDMI-IN bridge (e.g., `/dev/video0`).
    pub hdmi_video_device: String,
    /// ALSA capture device for HDMI I2S audio (e.g., `hw:0,0`).
    pub hdmi_audio_device: String,
    /// Enable DMA-BUF zero-copy handoff between VI/VPSS/VENC.
    pub use_dma_buf: bool,
    /// RKMPI VENC channel index.
    pub venc_channel: u32,
    /// Enable H.265 hardware encoding capability advertisement.
    pub enable_h265: bool,
}

impl Default for Rv1106Config {
    fn default() -> Self {
        Self {
            hdmi_video_device: "/dev/video0".to_string(),
            hdmi_audio_device: "hw:0,0".to_string(),
            use_dma_buf: true,
            venc_channel: 0,
            enable_h265: false,
        }
    }
}

/// Placeholder for RV1106 RKMPI VI+VENC video source.
///
/// Returns [`VideoError::HardwareUnavailable`] until real hardware and RKMPI SDK FFI are integrated.
pub struct Rv1106VideoSource {
    config: Rv1106Config,
}

impl Rv1106VideoSource {
    pub fn new(config: Rv1106Config) -> Result<Self, VideoError> {
        #[cfg(not(feature = "rkmpi-ffi"))]
        {
            let _ = config;
            Err(VideoError::HardwareUnavailable(
                "backend-rv1106 built without rkmpi-ffi feature; RV1106 hardware/SDK not yet integrated".into(),
            ))
        }
        #[cfg(feature = "rkmpi-ffi")]
        {
            Err(VideoError::HardwareUnavailable(format!(
                "RV1106 RKMPI FFI bindings for {} are awaiting hardware bring-up and vendor SDK headers",
                config.hdmi_video_device
            )))
        }
    }

    pub fn supported_codecs(&self) -> Vec<VideoCodec> {
        let mut codecs = vec![VideoCodec::H264];
        if self.config.enable_h265 {
            codecs.push(VideoCodec::H265);
        }
        codecs
    }
}

impl VideoSource for Rv1106VideoSource {
    fn name(&self) -> &'static str {
        "rv1106-rkmpi"
    }

    fn configure(&mut self, _config: &VideoConfig) -> Result<(), VideoError> {
        Err(VideoError::HardwareUnavailable(
            "RV1106 RKMPI VI/VENC not yet bound to hardware SDK".into(),
        ))
    }

    fn next_frame(&mut self) -> Result<VideoFrame, VideoError> {
        Err(VideoError::HardwareUnavailable(
            "RV1106 RKMPI VI/VENC not yet bound to hardware SDK".into(),
        ))
    }
}

/// Placeholder for RV1106 VENC hardware encoder control.
pub struct Rv1106VideoEncoder;

impl VideoEncoder for Rv1106VideoEncoder {
    fn name(&self) -> &'static str {
        "rv1106-venc"
    }

    fn configure(&mut self, _config: &VideoConfig) -> Result<(), VideoError> {
        Err(VideoError::HardwareUnavailable(
            "RV1106 VENC requires hardware SDK bring-up".into(),
        ))
    }

    fn set_bitrate_kbps(&mut self, _bitrate_kbps: u32) -> Result<(), VideoError> {
        Err(VideoError::HardwareUnavailable(
            "RV1106 VENC requires hardware SDK bring-up".into(),
        ))
    }

    fn request_idr(&mut self) {}

    fn encode(&mut self, _input: VideoFrame) -> Result<VideoFrame, VideoError> {
        Err(VideoError::HardwareUnavailable(
            "RV1106 VENC requires hardware SDK bring-up".into(),
        ))
    }
}

/// Placeholder for RV1106 HDMI ALSA audio capture source.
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
        let err = Rv1106VideoSource::new(Rv1106Config::default())
            .err()
            .unwrap();
        assert!(matches!(err, VideoError::HardwareUnavailable(_)));
    }
}
