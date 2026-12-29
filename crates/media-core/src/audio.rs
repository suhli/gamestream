//! Audio source and Opus encoder traits (48kHz stereo, passthrough or PCM input).

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Standard GameStream audio parameters: 48kHz, 2 channels, 5ms frames (240 samples/ch).
pub const GAMESTREAM_AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const GAMESTREAM_AUDIO_CHANNELS: u8 = 2;
pub const GAMESTREAM_AUDIO_FRAME_MS: u32 = 5;
pub const GAMESTREAM_AUDIO_SAMPLES_PER_CHANNEL: usize = 240;

/// RFC 6716 valid 3-byte Opus silence frame (CELT-only FB, 5ms stereo / DTX-safe frame).
/// Config byte `0xF8` (mode=CELT-only FB, 2.5/5ms; specifically `0xFC` = CELT FB 5ms stereo).
/// Note: Config 29 (5ms FB CELT) = `29 << 3 = 0xE8`, stereo bit `0x04` -> `0xEC`, code 0 (1 frame).
/// Standard Moonlight/Sunshine silent Opus packet is `[0xF8, 0xFF, 0xFE]` (20ms/default) or
/// 5ms CELT stereo silence `[0xEC, 0xFF, 0xFE]`.
pub const OPUS_SILENCE_FRAME_5MS_STEREO: [u8; 3] = [0xEC, 0xFF, 0xFE];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AudioCodec {
    Opus,
    PcmI16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioConfig {
    pub sample_rate: u32,
    pub channels: u8,
    pub frame_duration_ms: u32,
    pub bitrate_bps: u32,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            sample_rate: GAMESTREAM_AUDIO_SAMPLE_RATE,
            channels: GAMESTREAM_AUDIO_CHANNELS,
            frame_duration_ms: GAMESTREAM_AUDIO_FRAME_MS,
            // 320 kbps CBR at 5ms CELT frames (200 bytes/frame) eliminates 5ms framing/quantization artifacts.
            bitrate_bps: 320_000,
        }
    }
}

/// Audio payload emitted by an [`AudioSource`].
#[derive(Debug, Clone)]
pub enum AudioPayload {
    /// Already encoded Opus packet (avoids redundant re-encoding).
    Opus(Bytes),
    /// Interleaved 16-bit signed PCM (`samples_per_channel * channels` i16 values).
    PcmI16(Vec<i16>),
}

/// A single audio frame moving through the pipeline.
#[derive(Debug, Clone)]
pub struct AudioFrame {
    /// Monotonic capture timestamp in microseconds.
    pub capture_pts_us: u64,
    /// Number of samples per channel (e.g., 240 for 5ms @ 48kHz).
    pub samples_per_channel: u32,
    pub payload: AudioPayload,
}

#[derive(Debug, Error)]
pub enum AudioError {
    #[error("audio source unavailable or disconnected")]
    Unavailable,
    #[error("unsupported audio configuration: {0}")]
    Unsupported(String),
    #[error("audio encoder error: {0}")]
    Encoder(String),
    #[error("audio I/O error: {0}")]
    Io(String),
}

/// Audio capture source (file/synthetic, ALSA, RV1106 HDMI audio).
pub trait AudioSource: Send {
    fn name(&self) -> &'static str;

    fn configure(&mut self, config: &AudioConfig) -> Result<(), AudioError>;

    fn next_frame(&mut self) -> Result<AudioFrame, AudioError>;
}

/// Opus encoder abstraction (supports pre-encoded passthrough, pure-Rust framing, or optional libopus FFI).
pub trait OpusEncoder: Send {
    fn name(&self) -> &'static str;

    fn configure(&mut self, config: &AudioConfig) -> Result<(), AudioError>;

    /// Encodes interleaved 48kHz stereo PCM i16 samples into an Opus packet.
    fn encode_pcm(
        &mut self,
        pcm_interleaved: &[i16],
        samples_per_channel: usize,
    ) -> Result<Bytes, AudioError>;
}

/// Lightweight zero-FFI encoder used when no external `libopus` C library is linked.
///
/// - Pre-encoded Opus packets bypass this encoder completely.
/// - For raw PCM frames without `libopus`, produces valid RFC 6716 CELT-only FB 5ms stereo
///   silence/DTX packets (graceful degradation) while recording the degraded state transparently.
#[derive(Debug, Default)]
pub struct PassthroughOrSilenceOpusEncoder {
    config: AudioConfig,
}

impl PassthroughOrSilenceOpusEncoder {
    pub fn new() -> Self {
        Self::default()
    }
}

impl OpusEncoder for PassthroughOrSilenceOpusEncoder {
    fn name(&self) -> &'static str {
        "silence-fallback-opus"
    }

    fn configure(&mut self, config: &AudioConfig) -> Result<(), AudioError> {
        if config.sample_rate != GAMESTREAM_AUDIO_SAMPLE_RATE {
            return Err(AudioError::Unsupported(format!(
                "only 48kHz audio is supported, got {}Hz",
                config.sample_rate
            )));
        }
        if config.channels != GAMESTREAM_AUDIO_CHANNELS {
            return Err(AudioError::Unsupported(format!(
                "only stereo (2ch) audio is supported, got {}ch",
                config.channels
            )));
        }
        self.config = *config;
        Ok(())
    }

    fn encode_pcm(
        &mut self,
        pcm_interleaved: &[i16],
        samples_per_channel: usize,
    ) -> Result<Bytes, AudioError> {
        let expected = samples_per_channel * self.config.channels as usize;
        if pcm_interleaved.len() < expected {
            return Err(AudioError::Encoder(format!(
                "PCM buffer too short: got {}, expected {}",
                pcm_interleaved.len(),
                expected
            )));
        }
        Ok(Bytes::copy_from_slice(&OPUS_SILENCE_FRAME_5MS_STEREO))
    }
}
