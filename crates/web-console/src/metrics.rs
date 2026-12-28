//! Lightweight lazy 1 Hz system, pipeline, network, and hardware metrics collector.
//!
//! Design principles:
//! - Strictly distinguishes `measured`, `estimated`, and `unavailable` values — never fabricates
//!   temperature, voltage, current, power, or client RTT data.
//! - Uses a bounded in-memory ring buffer (default 3600 samples = 1 hour @ 1 Hz); zero disk I/O.
//! - Lazy sampling: when no dashboard/SSE subscriber is connected, background polling pauses so
//!   Web Console adds near-zero CPU load to single-core RV1106 streaming.
//! - Exposes an extensible [`HardwareSensorProvider`] trait for future PCB INA219/INA226 power sensors.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gamestream_server::ServerState;
use serde::Serialize;

/// Explicit provenance for every metric value so UI never confuses estimates with measurements.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MetricProvenance {
    Measured,
    Estimated,
    Unavailable,
}

#[derive(Debug, Clone, Serialize)]
pub struct MetricDatum<T: Serialize> {
    pub value: Option<T>,
    pub provenance: MetricProvenance,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl<T: Serialize> MetricDatum<T> {
    pub fn measured(value: T, unit: &'static str) -> Self {
        Self {
            value: Some(value),
            provenance: MetricProvenance::Measured,
            unit: Some(unit),
            note: None,
        }
    }

    pub fn estimated(value: T, unit: &'static str, note: impl Into<String>) -> Self {
        Self {
            value: Some(value),
            provenance: MetricProvenance::Estimated,
            unit: Some(unit),
            note: Some(note.into()),
        }
    }

    pub fn unavailable(unit: &'static str, note: impl Into<String>) -> Self {
        Self {
            value: None,
            provenance: MetricProvenance::Unavailable,
            unit: Some(unit),
            note: Some(note.into()),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct HardwareSensorsSnapshot {
    pub soc_temp_c: MetricDatum<f64>,
    pub voltage_v: MetricDatum<f64>,
    pub current_a: MetricDatum<f64>,
    pub power_w: MetricDatum<f64>,
    pub provider: String,
}

/// Extensible hardware sensor abstraction (reserved for future PCB voltage/current/power sensors).
pub trait HardwareSensorProvider: Send + Sync {
    fn name(&self) -> &'static str;
    fn read_sensors(&self) -> HardwareSensorsSnapshot;
}

/// Default Linux `/sys/class/thermal` + `/sys/class/hwmon` sensor provider.
pub struct LinuxSysfsHardwareSensors;

impl HardwareSensorProvider for LinuxSysfsHardwareSensors {
    fn name(&self) -> &'static str {
        "linux-sysfs"
    }

    fn read_sensors(&self) -> HardwareSensorsSnapshot {
        #[cfg(target_os = "linux")]
        {
            let soc_temp_c = read_linux_thermal_c()
                .map(|c| MetricDatum::measured(c, "°C"))
                .unwrap_or_else(|| {
                    MetricDatum::unavailable("°C", "No /sys/class/thermal sensor readable")
                });
            let (voltage_v, current_a, power_w) = read_linux_hwmon_power();
            HardwareSensorsSnapshot {
                soc_temp_c,
                voltage_v,
                current_a,
                power_w,
                provider: self.name().to_string(),
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            HardwareSensorsSnapshot {
                soc_temp_c: MetricDatum::unavailable(
                    "°C",
                    "Linux thermal sysfs unavailable on host OS",
                ),
                voltage_v: MetricDatum::unavailable("V", "No PCB voltage sensor detected"),
                current_a: MetricDatum::unavailable("A", "No PCB current sensor detected"),
                power_w: MetricDatum::unavailable("W", "No PCB power sensor detected"),
                provider: self.name().to_string(),
            }
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ProcessMetric {
    pub name: String,
    pub pid: Option<u32>,
    pub running: bool,
    pub cpu_pct: MetricDatum<f64>,
    pub rss_kib: MetricDatum<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StorageMetric {
    pub mount: String,
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub available_bytes: u64,
    pub used_pct: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct NetIfaceMetric {
    pub name: String,
    pub operstate: String,
    pub is_virtual: bool,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub rx_kbps: f64,
    pub tx_kbps: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct SystemMetricsSnapshot {
    pub cpu_usage_pct: MetricDatum<f64>,
    pub cpu_freq_mhz: MetricDatum<f64>,
    pub load_avg: MetricDatum<[f64; 3]>,
    pub mem_total_kib: MetricDatum<u64>,
    pub mem_used_kib: MetricDatum<u64>,
    pub mem_available_kib: MetricDatum<u64>,
    pub swap_total_kib: MetricDatum<u64>,
    pub swap_used_kib: MetricDatum<u64>,
    pub cma_total_kib: MetricDatum<u64>,
    pub cma_free_kib: MetricDatum<u64>,
    pub system_uptime_secs: MetricDatum<u64>,
    pub storage: Vec<StorageMetric>,
    pub processes: Vec<ProcessMetric>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PipelineMetricsSnapshot {
    pub streaming: bool,
    pub codec: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub target_fps: Option<u32>,
    pub capture_fps: f64,
    pub encode_fps: f64,
    pub bitrate_kbps: f64,
    pub capture_latency_ms: f64,
    pub encode_latency_ms: f64,
    pub packetize_fec_latency_ms: f64,
    pub send_latency_ms: f64,
    pub server_pipeline_latency_note: &'static str,
    pub video_queue_depth: u32,
    pub audio_queue_depth: u32,
    pub video_frames_in: u64,
    pub video_frames_out: u64,
    pub video_frames_dropped: u64,
    pub audio_packets_sent: u64,
    pub audio_packets_dropped: u64,
    pub idr_requests_total: u64,
    pub client_reported_loss_total: u64,
    pub session_errors_total: u64,
    pub session_reconnects_total: u64,
    pub fec_enabled: bool,
    pub fec_percentage: u8,
    pub client_rtt_ms: MetricDatum<f64>,
    pub client_loss_rate_pct: MetricDatum<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MetricsSample {
    pub ts_ms: u64,
    pub system: SystemMetricsSnapshot,
    pub pipeline: PipelineMetricsSnapshot,
    pub network: Vec<NetIfaceMetric>,
    pub total_rx_kbps: f64,
    pub total_tx_kbps: f64,
    pub hardware: HardwareSensorsSnapshot,
}

/// Compact time-series point stored in the bounded ring buffer and returned to uPlot charts.
#[derive(Debug, Clone, Serialize)]
pub struct HistoryPoint {
    pub ts_s: u64,
    pub cpu_pct: Option<f64>,
    pub mem_used_mb: Option<f64>,
    pub soc_temp_c: Option<f64>,
    pub capture_fps: f64,
    pub encode_fps: f64,
    pub bitrate_kbps: f64,
    pub capture_ms: f64,
    pub encode_ms: f64,
    pub send_ms: f64,
    pub dropped_delta: u64,
    pub rx_kbps: f64,
    pub tx_kbps: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct HistoryResponse {
    pub range: String,
    pub interval_secs: u64,
    pub points: Vec<HistoryPoint>,
}

#[derive(Default)]
struct DeltaTracker {
    last_sample_at: Option<Instant>,
    last_frames_in: u64,
    last_frames_out: u64,
    last_frames_dropped: u64,
    last_video_bytes: u64,
    last_cpu_total: u64,
    last_cpu_idle: u64,
    last_net_bytes: HashMap<String, (u64, u64)>,
    last_proc_jiffies: HashMap<u32, u64>,
}

/// Shared lazy metrics collector with bounded in-memory ring buffer.
pub struct MetricsCollector {
    server_state: Arc<ServerState>,
    hardware: Arc<dyn HardwareSensorProvider>,
    capacity: usize,
    active_watchers: AtomicUsize,
    latest: Mutex<Option<MetricsSample>>,
    history: Mutex<VecDeque<HistoryPoint>>,
    tracker: Mutex<DeltaTracker>,
}

impl MetricsCollector {
    pub fn new(
        server_state: Arc<ServerState>,
        capacity: usize,
        hardware: Option<Arc<dyn HardwareSensorProvider>>,
    ) -> Arc<Self> {
        let cap = capacity.clamp(60, 7_200);
        Arc::new(Self {
            server_state,
            hardware: hardware.unwrap_or_else(|| Arc::new(LinuxSysfsHardwareSensors)),
            capacity: cap,
            active_watchers: AtomicUsize::new(0),
            latest: Mutex::new(None),
            history: Mutex::new(VecDeque::with_capacity(cap.min(600))),
            tracker: Mutex::new(DeltaTracker::default()),
        })
    }

    pub fn add_watcher(&self) {
        self.active_watchers.fetch_add(1, Ordering::Relaxed);
    }

    pub fn remove_watcher(&self) {
        let mut cur = self.active_watchers.load(Ordering::Relaxed);
        while let Err(next) = self.active_watchers.compare_exchange_weak(
            cur,
            cur.saturating_sub(1),
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            cur = next;
        }
    }

    pub fn watcher_count(&self) -> usize {
        self.active_watchers.load(Ordering::Relaxed)
    }

    /// Take one metrics sample, updating the latest snapshot and bounded ring buffer.
    pub async fn sample_once(&self) -> MetricsSample {
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let now = Instant::now();

        let snap = self.server_state.metrics.snapshot();
        let session_details = self.server_state.sessions.lock().await.active_details();
        let streaming = session_details
            .as_ref()
            .is_some_and(|s| matches!(s.phase, gamestream_server::SessionPhase::Streaming));

        let hardware = self.hardware.read_sensors();
        let raw_net = read_net_interfaces();
        let raw_cpu = read_linux_cpu_ticks();
        let raw_procs = read_key_processes();

        let mut tracker = self.tracker.lock().unwrap();
        let dt_secs = tracker
            .last_sample_at
            .map(|prev| now.duration_since(prev).as_secs_f64())
            .filter(|&d| d >= 0.05)
            .unwrap_or(0.0);

        let (capture_fps, encode_fps, bitrate_kbps, dropped_delta) = if dt_secs > 0.0 {
            let d_in = snap.video_frames_in.saturating_sub(tracker.last_frames_in);
            let d_out = snap
                .video_frames_out
                .saturating_sub(tracker.last_frames_out);
            let d_drop = snap
                .video_frames_dropped
                .saturating_sub(tracker.last_frames_dropped);
            let approx_bytes =
                ((snap.video_avg_bitrate_kbps * 1000.0 / 8.0) * snap.uptime_secs) as u64;
            let d_bytes = approx_bytes.saturating_sub(tracker.last_video_bytes);
            tracker.last_video_bytes = approx_bytes;
            (
                d_in as f64 / dt_secs,
                d_out as f64 / dt_secs,
                (d_bytes as f64 * 8.0 / 1000.0) / dt_secs,
                d_drop,
            )
        } else {
            let approx_bytes =
                ((snap.video_avg_bitrate_kbps * 1000.0 / 8.0) * snap.uptime_secs) as u64;
            tracker.last_video_bytes = approx_bytes;
            (0.0, 0.0, 0.0, 0)
        };
        tracker.last_frames_in = snap.video_frames_in;
        tracker.last_frames_out = snap.video_frames_out;
        tracker.last_frames_dropped = snap.video_frames_dropped;

        // CPU usage % from /proc/stat ticks delta
        let (cpu_usage_pct, cpu_total_delta) = match raw_cpu {
            Some((total, idle)) => {
                let dt_total = total.saturating_sub(tracker.last_cpu_total);
                let dt_idle = idle.saturating_sub(tracker.last_cpu_idle);
                let prev_valid = tracker.last_cpu_total > 0 && dt_total > 0;
                tracker.last_cpu_total = total;
                tracker.last_cpu_idle = idle;
                if prev_valid {
                    let busy = dt_total.saturating_sub(dt_idle) as f64;
                    (
                        MetricDatum::measured(
                            ((busy / dt_total as f64) * 100.0).clamp(0.0, 100.0),
                            "%",
                        ),
                        dt_total,
                    )
                } else {
                    (
                        MetricDatum::unavailable("%", "Awaiting second CPU sample"),
                        0,
                    )
                }
            }
            None => (
                MetricDatum::unavailable("%", "/proc/stat unavailable on this OS"),
                0,
            ),
        };

        // Per-process CPU & RSS
        let mut processes = Vec::with_capacity(raw_procs.len());
        for p in raw_procs {
            let cpu_datum = match (p.pid, p.proc_jiffies) {
                (Some(pid), Some(jiffies)) => {
                    let prev = tracker.last_proc_jiffies.insert(pid, jiffies);
                    if let Some(prev_j) = prev {
                        if cpu_total_delta > 0 {
                            let dj = jiffies.saturating_sub(prev_j) as f64;
                            MetricDatum::measured(
                                ((dj / cpu_total_delta as f64) * 100.0).clamp(0.0, 100.0),
                                "%",
                            )
                        } else {
                            MetricDatum::unavailable("%", "Awaiting CPU delta")
                        }
                    } else {
                        MetricDatum::unavailable("%", "Awaiting second process sample")
                    }
                }
                _ => MetricDatum::unavailable("%", "Process not running or /proc unavailable"),
            };
            let rss_datum = match p.rss_kib {
                Some(kib) => MetricDatum::measured(kib, "KiB"),
                None => MetricDatum::unavailable("KiB", "Process RSS unavailable"),
            };
            processes.push(ProcessMetric {
                name: p.name,
                pid: p.pid,
                running: p.running,
                cpu_pct: cpu_datum,
                rss_kib: rss_datum,
            });
        }

        // Network interface rates
        let mut network = Vec::with_capacity(raw_net.len());
        let mut total_rx_kbps = 0.0f64;
        let mut total_tx_kbps = 0.0f64;
        for iface in raw_net {
            let prev = tracker
                .last_net_bytes
                .insert(iface.name.clone(), (iface.rx_bytes, iface.tx_bytes));
            let (rx_kbps, tx_kbps) = if let (Some((prx, ptx)), true) = (prev, dt_secs > 0.0) {
                let drx = iface.rx_bytes.saturating_sub(prx) as f64;
                let dtx = iface.tx_bytes.saturating_sub(ptx) as f64;
                (drx * 8.0 / 1000.0 / dt_secs, dtx * 8.0 / 1000.0 / dt_secs)
            } else {
                (0.0, 0.0)
            };
            if iface.name != "lo" && !iface.is_virtual {
                total_rx_kbps += rx_kbps;
                total_tx_kbps += tx_kbps;
            }
            network.push(NetIfaceMetric {
                name: iface.name,
                operstate: iface.operstate,
                is_virtual: iface.is_virtual,
                rx_bytes: iface.rx_bytes,
                tx_bytes: iface.tx_bytes,
                rx_kbps,
                tx_kbps,
            });
        }
        tracker.last_sample_at = Some(now);
        drop(tracker);

        let system = build_system_metrics(cpu_usage_pct, processes);

        let (codec, width, height, target_fps, fec_enabled, fec_percentage) = match &session_details
        {
            Some(s) => match &s.negotiated {
                Some(n) => (
                    Some(n.codec.clone()),
                    Some(n.width),
                    Some(n.height),
                    Some(n.fps),
                    n.fec_enabled,
                    n.fec_percentage,
                ),
                None => (
                    None,
                    Some(s.requested_width),
                    Some(s.requested_height),
                    Some(s.requested_fps),
                    self.server_state.config.video.fec_percentage > 0,
                    self.server_state.config.video.fec_percentage,
                ),
            },
            None => (
                None,
                None,
                None,
                None,
                self.server_state.config.video.fec_percentage > 0,
                self.server_state.config.video.fec_percentage,
            ),
        };

        let client_loss_rate_pct = if streaming && snap.video_packets_sent > 0 {
            let pct =
                (snap.client_reported_loss_total as f64 / snap.video_packets_sent as f64) * 100.0;
            MetricDatum::estimated(
                pct.clamp(0.0, 100.0),
                "%",
                "Cumulative client-reported packet loss divided by sent video packets",
            )
        } else {
            MetricDatum::unavailable("%", "Available only during active streaming session")
        };

        let pipeline = PipelineMetricsSnapshot {
            streaming,
            codec,
            width,
            height,
            target_fps,
            capture_fps,
            encode_fps,
            bitrate_kbps,
            capture_latency_ms: snap.host_capture_stage_us as f64 / 1000.0,
            encode_latency_ms: snap.host_encode_stage_us as f64 / 1000.0,
            packetize_fec_latency_ms: snap.host_packetize_fec_stage_us as f64 / 1000.0,
            send_latency_ms: snap.host_send_stage_us as f64 / 1000.0,
            server_pipeline_latency_note:
                "Host-side stage timings only; does NOT represent full end-to-end client display latency",
            video_queue_depth: snap.video_queue_depth,
            audio_queue_depth: snap.audio_queue_depth,
            video_frames_in: snap.video_frames_in,
            video_frames_out: snap.video_frames_out,
            video_frames_dropped: snap.video_frames_dropped,
            audio_packets_sent: snap.audio_packets_sent,
            audio_packets_dropped: snap.audio_packets_dropped,
            idr_requests_total: snap.idr_requests_total,
            client_reported_loss_total: snap.client_reported_loss_total,
            session_errors_total: snap.session_errors_total,
            session_reconnects_total: snap.session_reconnects_total,
            fec_enabled,
            fec_percentage,
            client_rtt_ms: MetricDatum::unavailable(
                "ms",
                "ENet control RTT telemetry not reported by current GameStream client protocol",
            ),
            client_loss_rate_pct,
        };

        let sample = MetricsSample {
            ts_ms,
            system,
            pipeline,
            network,
            total_rx_kbps,
            total_tx_kbps,
            hardware,
        };

        let hist_pt = HistoryPoint {
            ts_s: ts_ms / 1000,
            cpu_pct: sample.system.cpu_usage_pct.value,
            mem_used_mb: sample.system.mem_used_kib.value.map(|k| k as f64 / 1024.0),
            soc_temp_c: sample.hardware.soc_temp_c.value,
            capture_fps: sample.pipeline.capture_fps,
            encode_fps: sample.pipeline.encode_fps,
            bitrate_kbps: sample.pipeline.bitrate_kbps,
            capture_ms: sample.pipeline.capture_latency_ms,
            encode_ms: sample.pipeline.encode_latency_ms,
            send_ms: sample.pipeline.send_latency_ms,
            dropped_delta,
            rx_kbps: sample.total_rx_kbps,
            tx_kbps: sample.total_tx_kbps,
        };

        if let Ok(mut h) = self.history.lock() {
            if h.len() >= self.capacity {
                h.pop_front();
            }
            h.push_back(hist_pt);
        }
        if let Ok(mut l) = self.latest.lock() {
            *l = Some(sample.clone());
        }
        sample
    }

    /// Return the latest cached sample or compute a fresh on-demand sample if stale (> 2s).
    pub async fn current(&self) -> MetricsSample {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        if let Ok(guard) = self.latest.lock() {
            if let Some(s) = guard.as_ref() {
                if now_ms.saturating_sub(s.ts_ms) <= 1_500 {
                    return s.clone();
                }
            }
        }
        self.sample_once().await
    }

    /// Query bounded historical metrics with downsampling for wider time ranges.
    pub fn history(&self, range: &str) -> HistoryResponse {
        let (window_secs, bucket_secs, label) = match range {
            "5m" => (300u64, 2u64, "5m"),
            "15m" => (900u64, 5u64, "15m"),
            "1h" => (3600u64, 15u64, "1h"),
            _ => (60u64, 1u64, "1m"),
        };

        let now_s = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let cutoff = now_s.saturating_sub(window_secs);

        let raw: Vec<HistoryPoint> = self
            .history
            .lock()
            .map(|h| h.iter().filter(|p| p.ts_s >= cutoff).cloned().collect())
            .unwrap_or_default();

        let points = if bucket_secs <= 1 || raw.len() <= 120 {
            raw
        } else {
            downsample_points(&raw, bucket_secs)
        };

        HistoryResponse {
            range: label.to_string(),
            interval_secs: bucket_secs,
            points,
        }
    }

    /// Run the lazy sampling loop (samples every `interval` ONLY while `watcher_count() > 0`).
    pub async fn run_background_loop(
        self: Arc<Self>,
        interval: Duration,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) {
        let period = interval.max(Duration::from_millis(500));
        let mut ticker = tokio::time::interval(period);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = ticker.tick() => {
                    if self.watcher_count() > 0 {
                        let _ = self.sample_once().await;
                    }
                }
            }
        }
    }
}

fn downsample_points(raw: &[HistoryPoint], bucket_secs: u64) -> Vec<HistoryPoint> {
    let mut out = Vec::new();
    let mut idx = 0usize;
    while idx < raw.len() {
        let bucket_key = raw[idx].ts_s / bucket_secs;
        let start = idx;
        while idx < raw.len() && raw[idx].ts_s / bucket_secs == bucket_key {
            idx += 1;
        }
        let slice = &raw[start..idx];
        let n = slice.len() as f64;
        let avg_opt = |f: fn(&HistoryPoint) -> Option<f64>| -> Option<f64> {
            let mut sum = 0.0;
            let mut cnt = 0usize;
            for p in slice {
                if let Some(v) = f(p) {
                    sum += v;
                    cnt += 1;
                }
            }
            if cnt > 0 {
                Some(sum / cnt as f64)
            } else {
                None
            }
        };
        out.push(HistoryPoint {
            ts_s: slice.last().unwrap().ts_s,
            cpu_pct: avg_opt(|p| p.cpu_pct),
            mem_used_mb: avg_opt(|p| p.mem_used_mb),
            soc_temp_c: avg_opt(|p| p.soc_temp_c),
            capture_fps: slice.iter().map(|p| p.capture_fps).sum::<f64>() / n,
            encode_fps: slice.iter().map(|p| p.encode_fps).sum::<f64>() / n,
            bitrate_kbps: slice.iter().map(|p| p.bitrate_kbps).sum::<f64>() / n,
            capture_ms: slice.iter().map(|p| p.capture_ms).sum::<f64>() / n,
            encode_ms: slice.iter().map(|p| p.encode_ms).sum::<f64>() / n,
            send_ms: slice.iter().map(|p| p.send_ms).sum::<f64>() / n,
            dropped_delta: slice.iter().map(|p| p.dropped_delta).sum(),
            rx_kbps: slice.iter().map(|p| p.rx_kbps).sum::<f64>() / n,
            tx_kbps: slice.iter().map(|p| p.tx_kbps).sum::<f64>() / n,
        });
    }
    out
}

// ============================================================================
// Platform readers (real Linux /proc & /sys; honest Unavailable on non-Linux)
// ============================================================================

struct RawProcSample {
    name: String,
    pid: Option<u32>,
    running: bool,
    proc_jiffies: Option<u64>,
    rss_kib: Option<u64>,
}

struct RawNetSample {
    name: String,
    operstate: String,
    is_virtual: bool,
    rx_bytes: u64,
    tx_bytes: u64,
}

fn build_system_metrics(
    cpu_usage_pct: MetricDatum<f64>,
    processes: Vec<ProcessMetric>,
) -> SystemMetricsSnapshot {
    #[cfg(target_os = "linux")]
    {
        let cpu_freq_mhz = read_linux_cpu_freq_mhz()
            .map(|f| MetricDatum::measured(f, "MHz"))
            .unwrap_or_else(|| MetricDatum::unavailable("MHz", "cpufreq sysfs unavailable"));
        let load_avg = read_linux_loadavg()
            .map(|l| MetricDatum::measured(l, "load"))
            .unwrap_or_else(|| MetricDatum::unavailable("load", "/proc/loadavg unavailable"));
        let mem = read_linux_meminfo();
        let uptime = read_linux_uptime_secs()
            .map(|u| MetricDatum::measured(u, "s"))
            .unwrap_or_else(|| MetricDatum::unavailable("s", "/proc/uptime unavailable"));
        let storage = read_linux_storage();

        SystemMetricsSnapshot {
            cpu_usage_pct,
            cpu_freq_mhz,
            load_avg,
            mem_total_kib: mem.total,
            mem_used_kib: mem.used,
            mem_available_kib: mem.available,
            swap_total_kib: mem.swap_total,
            swap_used_kib: mem.swap_used,
            cma_total_kib: mem.cma_total,
            cma_free_kib: mem.cma_free,
            system_uptime_secs: uptime,
            storage,
            processes,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        SystemMetricsSnapshot {
            cpu_usage_pct,
            cpu_freq_mhz: MetricDatum::unavailable("MHz", "Linux cpufreq unavailable on host OS"),
            load_avg: MetricDatum::unavailable(
                "load",
                "Linux /proc/loadavg unavailable on host OS",
            ),
            mem_total_kib: MetricDatum::unavailable("KiB", "Linux /proc/meminfo unavailable"),
            mem_used_kib: MetricDatum::unavailable("KiB", "Linux /proc/meminfo unavailable"),
            mem_available_kib: MetricDatum::unavailable("KiB", "Linux /proc/meminfo unavailable"),
            swap_total_kib: MetricDatum::unavailable("KiB", "Linux /proc/meminfo unavailable"),
            swap_used_kib: MetricDatum::unavailable("KiB", "Linux /proc/meminfo unavailable"),
            cma_total_kib: MetricDatum::unavailable(
                "KiB",
                "CMA metrics require Linux /proc/meminfo",
            ),
            cma_free_kib: MetricDatum::unavailable(
                "KiB",
                "CMA metrics require Linux /proc/meminfo",
            ),
            system_uptime_secs: MetricDatum::unavailable("s", "Linux /proc/uptime unavailable"),
            storage: Vec::new(),
            processes,
        }
    }
}

#[cfg(target_os = "linux")]
struct LinuxMemInfo {
    total: MetricDatum<u64>,
    used: MetricDatum<u64>,
    available: MetricDatum<u64>,
    swap_total: MetricDatum<u64>,
    swap_used: MetricDatum<u64>,
    cma_total: MetricDatum<u64>,
    cma_free: MetricDatum<u64>,
}

#[cfg(target_os = "linux")]
fn read_linux_meminfo() -> LinuxMemInfo {
    let text = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let mut vals: HashMap<&str, u64> = HashMap::new();
    for line in text.lines() {
        if let Some((k, rest)) = line.split_once(':') {
            if let Some(num) = rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse::<u64>().ok())
            {
                vals.insert(k.trim(), num);
            }
        }
    }
    let total = vals.get("MemTotal").copied();
    let avail = vals.get("MemAvailable").copied().or_else(|| {
        let free = vals.get("MemFree").copied()?;
        let buffers = vals.get("Buffers").copied().unwrap_or(0);
        let cached = vals.get("Cached").copied().unwrap_or(0);
        Some(free + buffers + cached)
    });
    let used = match (total, avail) {
        (Some(t), Some(a)) => Some(t.saturating_sub(a)),
        _ => None,
    };
    let swap_total = vals.get("SwapTotal").copied();
    let swap_free = vals.get("SwapFree").copied();
    let swap_used = match (swap_total, swap_free) {
        (Some(t), Some(f)) => Some(t.saturating_sub(f)),
        _ => None,
    };
    let cma_total = vals.get("CmaTotal").copied();
    let cma_free = vals.get("CmaFree").copied();

    LinuxMemInfo {
        total: total
            .map(|v| MetricDatum::measured(v, "KiB"))
            .unwrap_or_else(|| MetricDatum::unavailable("KiB", "MemTotal missing")),
        used: used
            .map(|v| MetricDatum::measured(v, "KiB"))
            .unwrap_or_else(|| MetricDatum::unavailable("KiB", "MemUsed unavailable")),
        available: avail
            .map(|v| MetricDatum::measured(v, "KiB"))
            .unwrap_or_else(|| MetricDatum::unavailable("KiB", "MemAvailable missing")),
        swap_total: swap_total
            .map(|v| MetricDatum::measured(v, "KiB"))
            .unwrap_or_else(|| MetricDatum::unavailable("KiB", "SwapTotal missing")),
        swap_used: swap_used
            .map(|v| MetricDatum::measured(v, "KiB"))
            .unwrap_or_else(|| MetricDatum::unavailable("KiB", "SwapFree missing")),
        cma_total: cma_total
            .map(|v| MetricDatum::measured(v, "KiB"))
            .unwrap_or_else(|| MetricDatum::unavailable("KiB", "CmaTotal not exposed by kernel")),
        cma_free: cma_free
            .map(|v| MetricDatum::measured(v, "KiB"))
            .unwrap_or_else(|| MetricDatum::unavailable("KiB", "CmaFree not exposed by kernel")),
    }
}

#[cfg(target_os = "linux")]
fn read_linux_cpu_ticks() -> Option<(u64, u64)> {
    let text = std::fs::read_to_string("/proc/stat").ok()?;
    let line = text.lines().next()?;
    let parts: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .filter_map(|s| s.parse::<u64>().ok())
        .collect();
    if parts.len() < 4 {
        return None;
    }
    let total: u64 = parts.iter().sum();
    let idle = parts[3] + parts.get(4).copied().unwrap_or(0);
    Some((total, idle))
}

#[cfg(not(target_os = "linux"))]
fn read_linux_cpu_ticks() -> Option<(u64, u64)> {
    None
}

#[cfg(target_os = "linux")]
fn read_linux_cpu_freq_mhz() -> Option<f64> {
    let raw = std::fs::read_to_string("/sys/devices/system/cpu/cpu0/cpufreq/scaling_cur_freq")
        .or_else(|_| {
            std::fs::read_to_string("/sys/devices/system/cpu/cpu0/cpufreq/cpuinfo_cur_freq")
        })
        .ok()?;
    let khz: f64 = raw.trim().parse().ok()?;
    Some(khz / 1000.0)
}

#[cfg(target_os = "linux")]
fn read_linux_loadavg() -> Option<[f64; 3]> {
    let text = std::fs::read_to_string("/proc/loadavg").ok()?;
    let mut parts = text.split_whitespace();
    let l1 = parts.next()?.parse().ok()?;
    let l5 = parts.next()?.parse().ok()?;
    let l15 = parts.next()?.parse().ok()?;
    Some([l1, l5, l15])
}

#[cfg(target_os = "linux")]
fn read_linux_uptime_secs() -> Option<u64> {
    let text = std::fs::read_to_string("/proc/uptime").ok()?;
    let secs: f64 = text.split_whitespace().next()?.parse().ok()?;
    Some(secs as u64)
}

#[cfg(target_os = "linux")]
fn read_linux_thermal_c() -> Option<f64> {
    let entries = std::fs::read_dir("/sys/class/thermal").ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("thermal_zone") {
            continue;
        }
        let temp_path = entry.path().join("temp");
        if let Ok(raw) = std::fs::read_to_string(temp_path) {
            if let Ok(val) = raw.trim().parse::<f64>() {
                let c = if val > 1000.0 { val / 1000.0 } else { val };
                if (-40.0..=150.0).contains(&c) {
                    return Some(c);
                }
            }
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn read_linux_hwmon_power() -> (MetricDatum<f64>, MetricDatum<f64>, MetricDatum<f64>) {
    let mut voltage: Option<f64> = None;
    let mut current: Option<f64> = None;
    let mut power: Option<f64> = None;

    if let Ok(entries) = std::fs::read_dir("/sys/class/hwmon") {
        for entry in entries.flatten() {
            let dir = entry.path();
            if voltage.is_none() {
                if let Ok(s) = std::fs::read_to_string(dir.join("in1_input"))
                    .or_else(|_| std::fs::read_to_string(dir.join("in0_input")))
                {
                    if let Ok(mv) = s.trim().parse::<f64>() {
                        voltage = Some(mv / 1000.0);
                    }
                }
            }
            if current.is_none() {
                if let Ok(s) = std::fs::read_to_string(dir.join("curr1_input")) {
                    if let Ok(ma) = s.trim().parse::<f64>() {
                        current = Some(ma / 1000.0);
                    }
                }
            }
            if power.is_none() {
                if let Ok(s) = std::fs::read_to_string(dir.join("power1_input")) {
                    if let Ok(uw) = s.trim().parse::<f64>() {
                        power = Some(uw / 1_000_000.0);
                    }
                }
            }
        }
    }

    let v_datum = voltage
        .map(|v| MetricDatum::measured(v, "V"))
        .unwrap_or_else(|| {
            MetricDatum::unavailable(
                "V",
                "No hwmon voltage sensor (reserved for future PCB sensor)",
            )
        });
    let c_datum = current
        .map(|c| MetricDatum::measured(c, "A"))
        .unwrap_or_else(|| {
            MetricDatum::unavailable(
                "A",
                "No hwmon current sensor (reserved for future PCB sensor)",
            )
        });
    let p_datum = match power {
        Some(p) => MetricDatum::measured(p, "W"),
        None => match (voltage, current) {
            (Some(v), Some(c)) => {
                MetricDatum::estimated(v * c, "W", "Derived from measured voltage * current")
            }
            _ => MetricDatum::unavailable(
                "W",
                "No hwmon power sensor (reserved for future PCB sensor)",
            ),
        },
    };
    (v_datum, c_datum, p_datum)
}

#[cfg(target_os = "linux")]
fn read_linux_storage() -> Vec<StorageMetric> {
    let mut out = Vec::new();
    for mount in ["/", "/userdata"] {
        if !std::path::Path::new(mount).exists() {
            continue;
        }
        if let Ok(output) = std::process::Command::new("df")
            .args(["-k", "-P", mount])
            .output()
        {
            if output.status.success() {
                let text = String::from_utf8_lossy(&output.stdout);
                if let Some(line) = text.lines().nth(1) {
                    let cols: Vec<&str> = line.split_whitespace().collect();
                    if cols.len() >= 5 {
                        if let (Ok(tot_k), Ok(used_k), Ok(avail_k)) = (
                            cols[1].parse::<u64>(),
                            cols[2].parse::<u64>(),
                            cols[3].parse::<u64>(),
                        ) {
                            let total = tot_k * 1024;
                            let used = used_k * 1024;
                            let avail = avail_k * 1024;
                            let pct = if total > 0 {
                                (used as f64 / total as f64) * 100.0
                            } else {
                                0.0
                            };
                            out.push(StorageMetric {
                                mount: mount.to_string(),
                                total_bytes: total,
                                used_bytes: used,
                                available_bytes: avail,
                                used_pct: pct,
                            });
                        }
                    }
                }
            }
        }
    }
    out
}

fn read_net_interfaces() -> Vec<RawNetSample> {
    #[cfg(target_os = "linux")]
    {
        let mut out = Vec::new();
        let Ok(text) = std::fs::read_to_string("/proc/net/dev") else {
            return out;
        };
        for line in text.lines().skip(2) {
            let Some((iface_raw, rest)) = line.split_once(':') else {
                continue;
            };
            let name = iface_raw.trim().to_string();
            let cols: Vec<u64> = rest
                .split_whitespace()
                .filter_map(|s| s.parse::<u64>().ok())
                .collect();
            if cols.len() < 9 {
                continue;
            }
            let operstate = std::fs::read_to_string(format!("/sys/class/net/{name}/operstate"))
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|_| "unknown".to_string());
            let is_virtual = name == "lo"
                || name.starts_with("tailscale")
                || name.starts_with("tun")
                || name.starts_with("usb")
                || name.starts_with("docker")
                || name.starts_with("veth");
            out.push(RawNetSample {
                name,
                operstate,
                is_virtual,
                rx_bytes: cols[0],
                tx_bytes: cols[8],
            });
        }
        out
    }
    #[cfg(not(target_os = "linux"))]
    {
        Vec::new()
    }
}

fn read_key_processes() -> Vec<RawProcSample> {
    let targets = ["streamd", "stream-capture", "tailscaled"];
    #[cfg(target_os = "linux")]
    {
        let mut found: HashMap<&str, (u32, Option<u64>, Option<u64>)> = HashMap::new();
        if let Ok(entries) = std::fs::read_dir("/proc") {
            for entry in entries.flatten() {
                let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                    continue;
                };
                let Ok(comm) = std::fs::read_to_string(entry.path().join("comm")) else {
                    continue;
                };
                let comm_trim = comm.trim();
                for &target in &targets {
                    if comm_trim == target && !found.contains_key(target) {
                        let rss = std::fs::read_to_string(entry.path().join("statm"))
                            .ok()
                            .and_then(|s| s.split_whitespace().nth(1)?.parse::<u64>().ok())
                            .map(|pages| pages * 4);
                        let jiffies = std::fs::read_to_string(entry.path().join("stat"))
                            .ok()
                            .and_then(|s| {
                                let after = s.rsplit_once(") ")?.1;
                                let fields: Vec<&str> = after.split_whitespace().collect();
                                let utime: u64 = fields.get(11)?.parse().ok()?;
                                let stime: u64 = fields.get(12)?.parse().ok()?;
                                Some(utime + stime)
                            });
                        found.insert(target, (pid, jiffies, rss));
                    }
                }
            }
        }
        targets
            .iter()
            .map(|&name| match found.get(name) {
                Some(&(pid, jiffies, rss)) => RawProcSample {
                    name: name.to_string(),
                    pid: Some(pid),
                    running: true,
                    proc_jiffies: jiffies,
                    rss_kib: rss,
                },
                None => RawProcSample {
                    name: name.to_string(),
                    pid: None,
                    running: false,
                    proc_jiffies: None,
                    rss_kib: None,
                },
            })
            .collect()
    }
    #[cfg(not(target_os = "linux"))]
    {
        targets
            .iter()
            .map(|&name| RawProcSample {
                name: name.to_string(),
                pid: if name == "streamd" {
                    Some(std::process::id())
                } else {
                    None
                },
                running: name == "streamd",
                proc_jiffies: None,
                rss_kib: None,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downsampling_aggregates_buckets_accurately() {
        let mut pts = Vec::new();
        for i in 0..10u64 {
            pts.push(HistoryPoint {
                ts_s: 1000 + i,
                cpu_pct: Some(20.0 + i as f64),
                mem_used_mb: Some(64.0),
                soc_temp_c: Some(45.0),
                capture_fps: 60.0,
                encode_fps: 60.0,
                bitrate_kbps: 15000.0,
                capture_ms: 1.0,
                encode_ms: 3.0,
                send_ms: 0.5,
                dropped_delta: 1,
                rx_kbps: 100.0,
                tx_kbps: 15000.0,
            });
        }
        let down = downsample_points(&pts, 5);
        assert_eq!(down.len(), 2);
        assert_eq!(down[0].dropped_delta, 5);
        assert!((down[0].cpu_pct.unwrap() - 22.0).abs() < 0.01);
        assert!((down[1].cpu_pct.unwrap() - 27.0).abs() < 0.01);
    }
}
