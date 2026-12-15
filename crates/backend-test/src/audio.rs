//! Test audio source producing 48kHz stereo Opus packets (passthrough) or PCM sine wave.

use std::f32::consts::TAU;
use std::time::{Duration, Instant};

use bytes::Bytes;
use media_core::audio::{
    GAMESTREAM_AUDIO_CHANNELS, GAMESTREAM_AUDIO_SAMPLES_PER_CHANNEL, GAMESTREAM_AUDIO_SAMPLE_RATE,
    OPUS_SILENCE_FRAME_5MS_STEREO,
};
use media_core::{AudioConfig, AudioError, AudioFrame, AudioPayload, AudioSource};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioTestMode {
    /// Emits pre-encoded RFC 6716 Opus silence/DTX frames (zero re-encoding).
    OpusPassthroughSilence,
    /// Emits 48kHz stereo 16-bit PCM sine wave at `freq_hz`.
    PcmSine { freq_hz: u32 },
    /// Simulates a missing/disconnected audio device for testing graceful degradation.
    Unavailable,
}

pub struct SyntheticAudioSource {
    config: AudioConfig,
    mode: AudioTestMode,
    frame_counter: u64,
    phase: f32,
    start: Instant,
    paced: bool,
}

impl SyntheticAudioSource {
    pub fn new(mode: AudioTestMode) -> Self {
        Self {
            config: AudioConfig::default(),
            mode,
            frame_counter: 0,
            phase: 0.0,
            start: Instant::now(),
            paced: true,
        }
    }

    pub fn with_pacing(mut self, paced: bool) -> Self {
        self.paced = paced;
        self
    }
}

impl AudioSource for SyntheticAudioSource {
    fn name(&self) -> &'static str {
        "test-synthetic-audio"
    }

    fn configure(&mut self, config: &AudioConfig) -> Result<(), AudioError> {
        self.config = *config;
        self.start = Instant::now();
        self.frame_counter = 0;
        Ok(())
    }

    fn next_frame(&mut self) -> Result<AudioFrame, AudioError> {
        if self.mode == AudioTestMode::Unavailable {
            return Err(AudioError::Unavailable);
        }

        let idx = self.frame_counter;
        self.frame_counter += 1;

        let samples_per_ch =
            (self.config.sample_rate * self.config.frame_duration_ms / 1000).max(240) as usize;

        if self.paced && idx > 0 {
            let interval = Duration::from_millis(self.config.frame_duration_ms as u64);
            let target = self.start + interval * (idx as u32);
            if let Some(sleep_dur) = target.checked_duration_since(Instant::now()) {
                std::thread::sleep(sleep_dur);
            }
        }

        let payload = match self.mode {
            AudioTestMode::OpusPassthroughSilence => {
                AudioPayload::Opus(Bytes::from_static(&OPUS_SILENCE_FRAME_5MS_STEREO))
            }
            AudioTestMode::PcmSine { freq_hz } => {
                let mut pcm =
                    Vec::with_capacity(samples_per_ch * GAMESTREAM_AUDIO_CHANNELS as usize);
                let step = TAU * (freq_hz as f32) / (GAMESTREAM_AUDIO_SAMPLE_RATE as f32);
                for _ in 0..samples_per_ch {
                    let s = (self.phase.sin() * 8000.0) as i16;
                    pcm.push(s);
                    pcm.push(s);
                    self.phase = (self.phase + step) % TAU;
                }
                AudioPayload::PcmI16(pcm)
            }
            AudioTestMode::Unavailable => unreachable!(),
        };

        Ok(AudioFrame {
            capture_pts_us: idx * (self.config.frame_duration_ms as u64) * 1000,
            samples_per_channel: samples_per_ch.max(GAMESTREAM_AUDIO_SAMPLES_PER_CHANNEL) as u32,
            payload,
        })
    }
}
