/* SPDX-License-Identifier: MIT OR Apache-2.0 */
#ifndef GS_RV1106_METRICS_H
#define GS_RV1106_METRICS_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#define GS_LATENCY_RING_CAP 4096u

typedef struct gs_metrics {
    uint64_t start_us;
    uint64_t end_us;

    uint64_t frames_captured;
    uint64_t frames_encoded;
    uint64_t frames_dropped;
    uint64_t idr_frames;
    uint64_t total_bytes;

    /* Per-second window peak bitrate calculation */
    uint64_t window_start_us;
    uint64_t window_bytes;
    double   peak_bitrate_kbps;

    /* IDR interval tracking (frames between IDRs) */
    uint64_t last_idr_frame_no;
    uint64_t idr_interval_sum;
    uint64_t idr_interval_samples;

    /* Explicit latency boundary rings (microseconds):
     * - capture_us: V4L2 DQBUF -> VENC SendFrame return (excludes sensor/HDMI wire & client decode)
     * - encode_us:  VENC SendFrame -> VENC GetStream ready (pure hardware VENC + RGA if enabled)
     * - pipe_us:    V4L2 DQBUF -> VENC GetStream ready (capture + encode local host pipeline only) */
    uint32_t capture_samples[GS_LATENCY_RING_CAP];
    uint32_t encode_samples[GS_LATENCY_RING_CAP];
    uint32_t pipe_samples[GS_LATENCY_RING_CAP];
    uint32_t sample_count;
    uint32_t sample_head;
    uint64_t timing_misses;
    uint64_t capture_sum_us;
    uint64_t encode_sum_us;

    /* Process CPU/RSS snapshot */
    uint64_t cpu_start_ticks;
    uint64_t cpu_end_ticks;
    uint64_t rss_kib;
} gs_metrics_t;

typedef struct gs_percentile_us {
    uint32_t p50;
    uint32_t p95;
    uint32_t p99;
    uint32_t max;
    double   avg;
} gs_percentile_us_t;

void gs_metrics_init(gs_metrics_t *m);
void gs_metrics_record_frame(gs_metrics_t *m, bool timing_valid,
                             uint32_t capture_us, uint32_t encode_us,
                             uint32_t local_pipe_us, size_t encoded_bytes, bool is_idr,
                             uint64_t now_us);
void gs_metrics_record_drop(gs_metrics_t *m);
void gs_metrics_finish(gs_metrics_t *m, uint64_t now_us);

gs_percentile_us_t gs_metrics_percentiles(const uint32_t *samples, uint32_t count);
double gs_metrics_cpu_percent(const gs_metrics_t *m);
uint64_t gs_read_process_rss_kib(void);

void gs_metrics_print_report(const gs_metrics_t *m, const char *mode_label,
                             uint32_t in_w, uint32_t in_h, uint32_t in_fps_milli,
                             uint32_t out_w, uint32_t out_h, const char *pixfmt_str,
                             const char *codec_str, bool dmabuf_ok, bool venc_ok,
                             bool hw_scaled);

#endif /* GS_RV1106_METRICS_H */
