//! Pre-encoded H.264 / H.265 looping video sources and synthetic Annex-B generator
//! with optional disconnect/recovery fault simulation.

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use bytes::{BufMut, Bytes, BytesMut};
use media_core::{
    AccessUnit, AnnexBParser, FrameType, VideoCodec, VideoConfig, VideoError, VideoFrame,
    VideoPayload, VideoSource,
};

/// Minimal standards-valid H.264 Baseline Profile 720p/1080p Annex-B SPS/PPS templates
/// (used when no external `.h264` fixture file is supplied).
const SYNTHETIC_H264_SPS_720P: &[u8] = &[
    0x67, 0x42, 0xC0, 0x1F, 0xD9, 0x00, 0x50, 0x05, 0xBB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10,
    0x00, 0x00, 0x03, 0x07, 0x80, 0xF1, 0x83, 0x19, 0x60,
];
const SYNTHETIC_H264_PPS: &[u8] = &[0x68, 0xCE, 0x3C, 0x80];

/// Minimal H.265 Main Profile VPS/SPS/PPS Annex-B NAL templates for protocol testing.
const SYNTHETIC_H265_VPS: &[u8] = &[
    0x40, 0x01, 0x0C, 0x01, 0xFF, 0xFF, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03,
    0x00, 0x00, 0x03, 0x00, 0x5D, 0x95, 0x98, 0x09,
];
const SYNTHETIC_H265_SPS: &[u8] = &[
    0x42, 0x01, 0x01, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03,
    0x00, 0x5D, 0xA0, 0x02, 0x80, 0x80, 0x2D, 0x16, 0x59, 0x59, 0xA4, 0x93, 0x2B, 0xC0, 0x40, 0x40,
];
const SYNTHETIC_H265_PPS: &[u8] = &[0x44, 0x01, 0xC1, 0x72, 0xB4, 0x62, 0x40];

/// Generates synthetic Annex-B H.264/H.265 Access Units at the configured FPS,
/// supporting on-demand IDR injection and simulated HDMI disconnect/recovery.
pub struct SyntheticVideoSource {
    config: VideoConfig,
    gop_length: u32,
    frame_counter: u32,
    force_idr: bool,
    start: Instant,
    paced: bool,
    /// Optional fault injection: disconnect every `disconnect_after_frames` frames for `recover_after` calls.
    disconnect_every: Option<u32>,
    disconnect_remaining: u32,
    last_fault_frame: Option<u32>,
    recovered_count: u32,
}

impl SyntheticVideoSource {
    pub fn new(config: VideoConfig) -> Self {
        Self {
            config,
            gop_length: config.fps.max(1) * 2,
            frame_counter: 0,
            force_idr: true,
            start: Instant::now(),
            paced: true,
            disconnect_every: None,
            disconnect_remaining: 0,
            last_fault_frame: None,
            recovered_count: 0,
        }
    }

    pub fn with_pacing(mut self, paced: bool) -> Self {
        self.paced = paced;
        self
    }

    /// Simulate HDMI source disconnect every `every_n_frames` frames.
    pub fn with_disconnect_fault(mut self, every_n_frames: u32) -> Self {
        self.disconnect_every = Some(every_n_frames.max(1));
        self
    }

    pub fn recovered_count(&self) -> u32 {
        self.recovered_count
    }

    fn build_synthetic_au(&self, is_idr: bool, frame_idx: u32) -> Bytes {
        // Approximate target payload size based on configured bitrate & fps (clamped for tests)
        let bytes_per_frame = ((self.config.bitrate_kbps as usize * 1000 / 8)
            / self.config.fps.max(1) as usize)
            .clamp(512, 32 * 1024);
        let slice_len = if is_idr {
            bytes_per_frame.min(16 * 1024)
        } else {
            (bytes_per_frame / 3).clamp(256, 6 * 1024)
        };

        let mut buf = BytesMut::with_capacity(slice_len + 128);
        match self.config.codec {
            VideoCodec::H264 => {
                if is_idr {
                    buf.put_slice(&[0, 0, 0, 1]);
                    buf.put_slice(SYNTHETIC_H264_SPS_720P);
                    buf.put_slice(&[0, 0, 0, 1]);
                    buf.put_slice(SYNTHETIC_H264_PPS);
                    buf.put_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84]); // IDR NAL
                } else {
                    buf.put_slice(&[0, 0, 0, 1, 0x41, 0x9A, 0x22]); // Non-IDR NAL
                }
            }
            VideoCodec::H265 => {
                if is_idr {
                    buf.put_slice(&[0, 0, 0, 1]);
                    buf.put_slice(SYNTHETIC_H265_VPS);
                    buf.put_slice(&[0, 0, 0, 1]);
                    buf.put_slice(SYNTHETIC_H265_SPS);
                    buf.put_slice(&[0, 0, 0, 1]);
                    buf.put_slice(SYNTHETIC_H265_PPS);
                    buf.put_slice(&[0, 0, 0, 1, 0x26, 0x01, 0xAF]); // IDR_W_RADL
                } else {
                    buf.put_slice(&[0, 0, 0, 1, 0x02, 0x01, 0xD0]); // TRAIL_R
                }
            }
        }

        // Fill payload deterministically avoiding accidental `0x00 0x00 0x01` start-code emulation
        let mut state = frame_idx.wrapping_mul(2654435761) ^ 0xA5A5_5A5A;
        while buf.len() < slice_len {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            let b = ((state >> 24) as u8) | 0x04; // never 0x00
            buf.put_u8(b);
        }
        buf.freeze()
    }
}

impl VideoSource for SyntheticVideoSource {
    fn name(&self) -> &'static str {
        "test-synthetic-video"
    }

    fn configure(&mut self, config: &VideoConfig) -> Result<(), VideoError> {
        self.config = *config;
        self.gop_length = config.fps.max(1) * 2;
        self.force_idr = true;
        Ok(())
    }

    fn request_idr(&mut self) {
        self.force_idr = true;
    }

    fn set_bitrate_kbps(&mut self, bitrate_kbps: u32) -> Result<(), VideoError> {
        self.config.bitrate_kbps = bitrate_kbps;
        Ok(())
    }

    fn next_frame(&mut self) -> Result<VideoFrame, VideoError> {
        if let Some(every) = self.disconnect_every {
            if self.disconnect_remaining > 0 {
                self.disconnect_remaining -= 1;
                return Err(VideoError::Disconnected);
            }
            if self.frame_counter > 0
                && self.frame_counter.is_multiple_of(every)
                && self.last_fault_frame != Some(self.frame_counter)
            {
                self.last_fault_frame = Some(self.frame_counter);
                self.disconnect_remaining = 1;
                return Err(VideoError::Disconnected);
            }
        }

        let t0 = Instant::now();
        let frame_idx = self.frame_counter;
        self.frame_counter = self.frame_counter.wrapping_add(1);

        if self.paced && frame_idx > 0 {
            let interval = Duration::from_secs_f64(1.0 / self.config.fps.max(1) as f64);
            let target = self.start + interval.mul_f64(frame_idx as f64);
            if let Some(sleep_dur) = target.checked_duration_since(Instant::now()) {
                std::thread::sleep(sleep_dur);
            }
        }

        let is_idr = self.force_idr || frame_idx.is_multiple_of(self.gop_length);
        self.force_idr = false;

        let data = self.build_synthetic_au(is_idr, frame_idx);
        let capture_us = t0.elapsed().as_micros() as u32;

        Ok(VideoFrame {
            frame_index: frame_idx,
            capture_pts_us: self.start.elapsed().as_micros() as u64,
            capture_duration_us: capture_us,
            encode_duration_us: 0,
            frame_type: if is_idr {
                FrameType::Idr
            } else {
                FrameType::PFrame
            },
            payload: VideoPayload::Encoded {
                codec: self.config.codec,
                data,
            },
        })
    }

    fn recover(&mut self) -> Result<(), VideoError> {
        self.disconnect_remaining = 0;
        self.force_idr = true;
        self.recovered_count += 1;
        Ok(())
    }
}

/// Loops a pre-encoded Annex-B `.h264` or `.h265` file, injecting cached parameter sets
/// and jumping to the nearest IDR frame when `request_idr()` is invoked.
pub struct FileVideoSource {
    config: VideoConfig,
    units: Vec<AccessUnit>,
    cursor: usize,
    frame_counter: u32,
    pending_idr: bool,
    start: Instant,
    paced: bool,
}

impl FileVideoSource {
    pub fn from_file(path: &Path, config: VideoConfig) -> Result<Self, VideoError> {
        let bytes = fs::read(path)
            .map_err(|e| VideoError::Io(format!("failed to read {}: {e}", path.display())))?;
        Self::from_bytes(&bytes, config)
    }

    pub fn from_bytes(bytes: &[u8], config: VideoConfig) -> Result<Self, VideoError> {
        let mut parser = AnnexBParser::new(config.codec);
        let units = parser.parse_stream(bytes);
        if units.is_empty() {
            return Err(VideoError::Unsupported(
                "no valid Annex-B Access Units found in input bitstream".into(),
            ));
        }
        Ok(Self {
            config,
            units,
            cursor: 0,
            frame_counter: 0,
            pending_idr: true,
            start: Instant::now(),
            paced: true,
        })
    }

    pub fn with_pacing(mut self, paced: bool) -> Self {
        self.paced = paced;
        self
    }

    pub fn access_unit_count(&self) -> usize {
        self.units.len()
    }

    fn seek_to_idr(&mut self) {
        // Find next IDR from current cursor, wrapping around to index 0
        for offset in 0..self.units.len() {
            let idx = (self.cursor + offset) % self.units.len();
            if self.units[idx].frame_type == FrameType::Idr {
                self.cursor = idx;
                return;
            }
        }
        self.cursor = 0;
    }
}

impl VideoSource for FileVideoSource {
    fn name(&self) -> &'static str {
        "test-file-video"
    }

    fn configure(&mut self, config: &VideoConfig) -> Result<(), VideoError> {
        if config.codec != self.config.codec {
            return Err(VideoError::Unsupported(format!(
                "file video source is {:?} but {:?} was requested",
                self.config.codec, config.codec
            )));
        }
        self.config.fps = config.fps;
        self.pending_idr = true;
        Ok(())
    }

    fn request_idr(&mut self) {
        self.pending_idr = true;
    }

    fn next_frame(&mut self) -> Result<VideoFrame, VideoError> {
        let t0 = Instant::now();
        if self.pending_idr {
            self.seek_to_idr();
            self.pending_idr = false;
        }

        let frame_idx = self.frame_counter;
        self.frame_counter = self.frame_counter.wrapping_add(1);

        if self.paced && frame_idx > 0 {
            let interval = Duration::from_secs_f64(1.0 / self.config.fps.max(1) as f64);
            let target = self.start + interval.mul_f64(frame_idx as f64);
            if let Some(sleep_dur) = target.checked_duration_since(Instant::now()) {
                std::thread::sleep(sleep_dur);
            }
        }

        let au = &self.units[self.cursor];
        self.cursor = (self.cursor + 1) % self.units.len();

        Ok(VideoFrame {
            frame_index: frame_idx,
            capture_pts_us: self.start.elapsed().as_micros() as u64,
            capture_duration_us: t0.elapsed().as_micros() as u32,
            encode_duration_us: 0,
            frame_type: au.frame_type,
            payload: VideoPayload::Encoded {
                codec: au.codec,
                data: au.annex_b.clone(),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_video_disconnect_and_recovery() {
        let mut src = SyntheticVideoSource::new(VideoConfig::default())
            .with_pacing(false)
            .with_disconnect_fault(2);
        let f0 = src.next_frame().unwrap();
        assert_eq!(f0.frame_type, FrameType::Idr);
        let f1 = src.next_frame().unwrap();
        assert_eq!(f1.frame_type, FrameType::PFrame);
        assert!(matches!(src.next_frame(), Err(VideoError::Disconnected)));
        src.recover().unwrap();
        assert_eq!(src.recovered_count(), 1);
        let f2 = src.next_frame().unwrap();
        assert_eq!(f2.frame_type, FrameType::Idr);
    }

    #[test]
    fn file_video_source_loops_and_seeks_idr() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&[0, 0, 0, 1]);
        raw.extend_from_slice(SYNTHETIC_H264_SPS_720P);
        raw.extend_from_slice(&[0, 0, 0, 1]);
        raw.extend_from_slice(SYNTHETIC_H264_PPS);
        raw.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x84, 0xAA]);
        raw.extend_from_slice(&[0, 0, 0, 1, 0x41, 0x9A, 0x01, 0xBB]);

        let mut src = FileVideoSource::from_bytes(&raw, VideoConfig::default())
            .unwrap()
            .with_pacing(false);
        assert_eq!(src.access_unit_count(), 2);
        assert_eq!(src.next_frame().unwrap().frame_type, FrameType::Idr);
        assert_eq!(src.next_frame().unwrap().frame_type, FrameType::PFrame);
        src.request_idr();
        assert_eq!(src.next_frame().unwrap().frame_type, FrameType::Idr);
    }
}
