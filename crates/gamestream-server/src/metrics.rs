//! Lock-free runtime observability metrics separating each server pipeline stage.
//!
//! Host processing timings (`capture_us`, `encode_us`, `packetize_and_fec_us`, `send_us`)
//! are tracked strictly per stage and are NEVER labeled as end-to-end streaming latency.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::Instant;

use serde::{Deserialize, Serialize};

/// Shared lock-free metrics counters updated on hot paths with `Ordering::Relaxed`.
pub struct RuntimeMetrics {
    started_at: Instant,
    video_frames_in: AtomicU64,
    video_frames_out: AtomicU64,
    video_frames_dropped: AtomicU64,
    video_bytes_sent: AtomicU64,
    video_packets_sent: AtomicU64,
    video_queue_depth: AtomicU32,

    // Last observed stage durations in microseconds (host-side only, NOT end-to-end latency)
    last_capture_us: AtomicU32,
    last_encode_us: AtomicU32,
    last_packetize_fec_us: AtomicU32,
    last_send_us: AtomicU32,

    audio_packets_sent: AtomicU64,
    audio_packets_dropped: AtomicU64,
    audio_queue_depth: AtomicU32,

    gamepad_events_total: AtomicU64,
    idr_requests_total: AtomicU64,
    client_reported_loss_total: AtomicU64,
    session_errors_total: AtomicU64,
    session_reconnects_total: AtomicU64,
}

impl Default for RuntimeMetrics {
    fn default() -> Self {
        Self::new()
    }
}

impl RuntimeMetrics {
    pub fn new() -> Self {
        Self {
            started_at: Instant::now(),
            video_frames_in: AtomicU64::new(0),
            video_frames_out: AtomicU64::new(0),
            video_frames_dropped: AtomicU64::new(0),
            video_bytes_sent: AtomicU64::new(0),
            video_packets_sent: AtomicU64::new(0),
            video_queue_depth: AtomicU32::new(0),
            last_capture_us: AtomicU32::new(0),
            last_encode_us: AtomicU32::new(0),
            last_packetize_fec_us: AtomicU32::new(0),
            last_send_us: AtomicU32::new(0),
            audio_packets_sent: AtomicU64::new(0),
            audio_packets_dropped: AtomicU64::new(0),
            audio_queue_depth: AtomicU32::new(0),
            gamepad_events_total: AtomicU64::new(0),
            idr_requests_total: AtomicU64::new(0),
            client_reported_loss_total: AtomicU64::new(0),
            session_errors_total: AtomicU64::new(0),
            session_reconnects_total: AtomicU64::new(0),
        }
    }

    #[inline]
    pub fn record_video_in(&self, capture_us: u32, encode_us: u32, queue_depth: u32) {
        self.video_frames_in.fetch_add(1, Ordering::Relaxed);
        self.last_capture_us.store(capture_us, Ordering::Relaxed);
        self.last_encode_us.store(encode_us, Ordering::Relaxed);
        self.video_queue_depth.store(queue_depth, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_video_drop(&self, count: u64, queue_depth: u32) {
        self.video_frames_dropped
            .fetch_add(count, Ordering::Relaxed);
        self.video_queue_depth.store(queue_depth, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_video_out(
        &self,
        bytes_sent: u64,
        packets_sent: u64,
        packetize_fec_us: u32,
        send_us: u32,
        queue_depth: u32,
    ) {
        self.video_frames_out.fetch_add(1, Ordering::Relaxed);
        self.video_bytes_sent
            .fetch_add(bytes_sent, Ordering::Relaxed);
        self.video_packets_sent
            .fetch_add(packets_sent, Ordering::Relaxed);
        self.last_packetize_fec_us
            .store(packetize_fec_us, Ordering::Relaxed);
        self.last_send_us.store(send_us, Ordering::Relaxed);
        self.video_queue_depth.store(queue_depth, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_audio_out(&self, packets: u64, queue_depth: u32) {
        self.audio_packets_sent
            .fetch_add(packets, Ordering::Relaxed);
        self.audio_queue_depth.store(queue_depth, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_audio_drop(&self, count: u64) {
        self.audio_packets_dropped
            .fetch_add(count, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_gamepad_event(&self) {
        self.gamepad_events_total.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_idr_request(&self) {
        self.idr_requests_total.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_client_loss(&self, lost: u64) {
        self.client_reported_loss_total
            .fetch_add(lost, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_session_error(&self) {
        self.session_errors_total.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub fn record_session_reconnect(&self) {
        self.session_reconnects_total
            .fetch_add(1, Ordering::Relaxed);
    }

    /// Capture an immutable point-in-time snapshot.
    pub fn snapshot(&self) -> MetricsSnapshot {
        let elapsed_secs = self.started_at.elapsed().as_secs_f64().max(0.001);
        let frames_in = self.video_frames_in.load(Ordering::Relaxed);
        let frames_out = self.video_frames_out.load(Ordering::Relaxed);
        let bytes_sent = self.video_bytes_sent.load(Ordering::Relaxed);
        let gamepad_events = self.gamepad_events_total.load(Ordering::Relaxed);

        MetricsSnapshot {
            uptime_secs: elapsed_secs,
            video_frames_in: frames_in,
            video_frames_out: frames_out,
            video_frames_dropped: self.video_frames_dropped.load(Ordering::Relaxed),
            video_avg_input_fps: frames_in as f64 / elapsed_secs,
            video_avg_output_fps: frames_out as f64 / elapsed_secs,
            video_avg_bitrate_kbps: (bytes_sent as f64 * 8.0 / 1000.0) / elapsed_secs,
            video_packets_sent: self.video_packets_sent.load(Ordering::Relaxed),
            video_queue_depth: self.video_queue_depth.load(Ordering::Relaxed),
            host_capture_stage_us: self.last_capture_us.load(Ordering::Relaxed),
            host_encode_stage_us: self.last_encode_us.load(Ordering::Relaxed),
            host_packetize_fec_stage_us: self.last_packetize_fec_us.load(Ordering::Relaxed),
            host_send_stage_us: self.last_send_us.load(Ordering::Relaxed),
            audio_packets_sent: self.audio_packets_sent.load(Ordering::Relaxed),
            audio_packets_dropped: self.audio_packets_dropped.load(Ordering::Relaxed),
            audio_queue_depth: self.audio_queue_depth.load(Ordering::Relaxed),
            gamepad_events_total: gamepad_events,
            gamepad_avg_rate_hz: gamepad_events as f64 / elapsed_secs,
            idr_requests_total: self.idr_requests_total.load(Ordering::Relaxed),
            client_reported_loss_total: self.client_reported_loss_total.load(Ordering::Relaxed),
            session_errors_total: self.session_errors_total.load(Ordering::Relaxed),
            session_reconnects_total: self.session_reconnects_total.load(Ordering::Relaxed),
            process_rss_kib: read_process_rss_kib(),
        }
    }
}

/// Point-in-time observability snapshot (serializable to JSON for the reserved management API).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricsSnapshot {
    pub uptime_secs: f64,
    pub video_frames_in: u64,
    pub video_frames_out: u64,
    pub video_frames_dropped: u64,
    pub video_avg_input_fps: f64,
    pub video_avg_output_fps: f64,
    pub video_avg_bitrate_kbps: f64,
    pub video_packets_sent: u64,
    pub video_queue_depth: u32,
    /// Host capture time only (does NOT include encode/network/client decode).
    pub host_capture_stage_us: u32,
    /// Host encode time only (`0` for pre-encoded passthrough).
    pub host_encode_stage_us: u32,
    /// Host RTP packetization + FEC + encryption time only.
    pub host_packetize_fec_stage_us: u32,
    /// Host UDP send/pacing time only.
    pub host_send_stage_us: u32,
    pub audio_packets_sent: u64,
    pub audio_packets_dropped: u64,
    pub audio_queue_depth: u32,
    pub gamepad_events_total: u64,
    pub gamepad_avg_rate_hz: f64,
    pub idr_requests_total: u64,
    pub client_reported_loss_total: u64,
    pub session_errors_total: u64,
    pub session_reconnects_total: u64,
    /// Resident set size in KiB on Linux (`/proc/self/statm`), `None` where unavailable.
    pub process_rss_kib: Option<u64>,
}

fn read_process_rss_kib() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
        let rss_pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
        Some(rss_pages * 4) // 4 KiB pages on ARMv7 / x86_64 Linux
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}
