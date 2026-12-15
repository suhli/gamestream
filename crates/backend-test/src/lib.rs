//! Development and automated testing backends (no PicoKVM hardware required).
//!
//! Includes:
//! - [`SyntheticVideoSource`] and [`FileVideoSource`] for looping pre-encoded H.264 / H.265 streams
//! - [`SyntheticAudioSource`] for 48kHz stereo Opus or PCM test audio (plus WAV loader)
//! - [`LogInputSink`] and [`AssertInputSink`] for gamepad verification
//! - [`NetworkFaultProfile`] for simulating packet loss, latency, and jitter

pub mod audio;
pub mod fault;
pub mod input;
pub mod video;

pub use audio::{AudioTestMode, SyntheticAudioSource};
pub use fault::NetworkFaultProfile;
pub use input::{AssertInputSink, LogInputSink, RecordedInputEvent};
pub use video::{FileVideoSource, SyntheticVideoSource};
