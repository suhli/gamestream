/* SPDX-License-Identifier: MIT OR Apache-2.0 */
#define _POSIX_C_SOURCE 200809L

#include "metrics.h"
#include "capture_config.h"

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static uint64_t read_process_cpu_ticks(void) {
    FILE *fp = fopen("/proc/self/stat", "r");
    if (!fp) {
        return 0;
    }
    char buf[1024];
    size_t n = fread(buf, 1, sizeof(buf) - 1, fp);
    fclose(fp);
    buf[n] = '\0';

    /* Fields after closing ')' of comm: state is field 3, utime=14, stime=15 */
    char *rparen = strrchr(buf, ')');
    if (!rparen) {
        return 0;
    }
    char *p = rparen + 1;
    unsigned long utime = 0;
    unsigned long stime = 0;
    int field = 3;
    while (*p) {
        while (*p == ' ') p++;
        if (!*p) break;
        if (field == 14) {
            utime = strtoul(p, NULL, 10);
        } else if (field == 15) {
            stime = strtoul(p, NULL, 10);
            break;
        }
        while (*p && *p != ' ') p++;
        field++;
    }
    return (uint64_t)utime + (uint64_t)stime;
}

uint64_t gs_read_process_rss_kib(void) {
    FILE *fp = fopen("/proc/self/status", "r");
    if (!fp) {
        return 0;
    }
    char line[256];
    uint64_t rss = 0;
    while (fgets(line, sizeof(line), fp)) {
        if (strncmp(line, "VmRSS:", 6) == 0) {
            unsigned long val = 0;
            if (sscanf(line + 6, "%lu", &val) == 1) {
                rss = (uint64_t)val;
            }
            break;
        }
    }
    fclose(fp);
    return rss;
}

void gs_metrics_init(gs_metrics_t *m) {
    memset(m, 0, sizeof(*m));
    uint64_t now = gs_monotonic_us();
    m->start_us = now;
    m->window_start_us = now;
    m->cpu_start_ticks = read_process_cpu_ticks();
}

void gs_metrics_record_frame(gs_metrics_t *m, bool timing_valid,
                             uint32_t capture_us, uint32_t encode_us,
                             uint32_t local_pipe_us, size_t encoded_bytes, bool is_idr,
                             uint64_t now_us) {
    m->frames_encoded++;
    m->total_bytes += (uint64_t)encoded_bytes;
    m->window_bytes += (uint64_t)encoded_bytes;

    if (now_us >= m->window_start_us + 1000000u) {
        double dt_s = (double)(now_us - m->window_start_us) / 1000000.0;
        if (dt_s > 0.0) {
            double kbps = ((double)m->window_bytes * 8.0) / (dt_s * 1000.0);
            if (kbps > m->peak_bitrate_kbps) {
                m->peak_bitrate_kbps = kbps;
            }
        }
        m->window_start_us = now_us;
        m->window_bytes = 0;
    }

    if (is_idr) {
        m->idr_frames++;
        if (m->last_idr_frame_no > 0u && m->frames_encoded > m->last_idr_frame_no) {
            m->idr_interval_sum += (m->frames_encoded - m->last_idr_frame_no);
            m->idr_interval_samples++;
        }
        m->last_idr_frame_no = m->frames_encoded;
    }

    /* Exclude unmatched PTS entries from latency percentiles so missing samples never inject zeroes. */
    if (!timing_valid) {
        m->timing_misses++;
        return;
    }

    uint32_t pipe_us = (local_pipe_us > 0u) ? local_pipe_us : (capture_us + encode_us);
    m->capture_sum_us += capture_us;
    m->encode_sum_us += encode_us;

    uint32_t idx = m->sample_head;
    m->capture_samples[idx] = capture_us;
    m->encode_samples[idx] = encode_us;
    m->pipe_samples[idx] = pipe_us;
    m->sample_head = (idx + 1u) % GS_LATENCY_RING_CAP;
    if (m->sample_count < GS_LATENCY_RING_CAP) {
        m->sample_count++;
    }
}

void gs_metrics_record_drop(gs_metrics_t *m) {
    m->frames_dropped++;
}

void gs_metrics_finish(gs_metrics_t *m, uint64_t now_us) {
    m->end_us = now_us;
    if (m->window_bytes > 0u && now_us > m->window_start_us + 200000u) {
        double dt_s = (double)(now_us - m->window_start_us) / 1000000.0;
        double kbps = ((double)m->window_bytes * 8.0) / (dt_s * 1000.0);
        if (kbps > m->peak_bitrate_kbps) {
            m->peak_bitrate_kbps = kbps;
        }
    }
    m->cpu_end_ticks = read_process_cpu_ticks();
    m->rss_kib = gs_read_process_rss_kib();
}

static int cmp_u32(const void *a, const void *b) {
    uint32_t va = *(const uint32_t *)a;
    uint32_t vb = *(const uint32_t *)b;
    return (va > vb) - (va < vb);
}

gs_percentile_us_t gs_metrics_percentiles(const uint32_t *samples, uint32_t count) {
    gs_percentile_us_t out;
    memset(&out, 0, sizeof(out));
    if (!samples || count == 0u) {
        return out;
    }
    if (count > GS_LATENCY_RING_CAP) {
        count = GS_LATENCY_RING_CAP;
    }
    uint32_t *tmp = (uint32_t *)malloc(count * sizeof(uint32_t));
    if (!tmp) {
        return out;
    }
    uint64_t sum = 0;
    for (uint32_t i = 0; i < count; i++) {
        tmp[i] = samples[i];
        sum += samples[i];
    }
    qsort(tmp, count, sizeof(uint32_t), cmp_u32);

    uint32_t i50 = (uint32_t)(((uint64_t)(count - 1u) * 50u) / 100u);
    uint32_t i95 = (uint32_t)(((uint64_t)(count - 1u) * 95u) / 100u);
    uint32_t i99 = (uint32_t)(((uint64_t)(count - 1u) * 99u) / 100u);

    out.p50 = tmp[i50];
    out.p95 = tmp[i95];
    out.p99 = tmp[i99];
    out.max = tmp[count - 1u];
    out.avg = (double)sum / (double)count;
    free(tmp);
    return out;
}

double gs_metrics_cpu_percent(const gs_metrics_t *m) {
    long clk_tck = sysconf(_SC_CLK_TCK);
    if (clk_tck <= 0 || m->end_us <= m->start_us) {
        return 0.0;
    }
    double wall_s = (double)(m->end_us - m->start_us) / 1000000.0;
    double cpu_s = (double)(m->cpu_end_ticks - m->cpu_start_ticks) / (double)clk_tck;
    return (cpu_s / wall_s) * 100.0;
}

void gs_metrics_print_report(const gs_metrics_t *m, const char *mode_label,
                             uint32_t in_w, uint32_t in_h, uint32_t in_fps_milli,
                             uint32_t out_w, uint32_t out_h, const char *pixfmt_str,
                             const char *codec_str, bool dmabuf_ok, bool venc_ok,
                             bool hw_scaled) {
    double elapsed_s = (m->end_us > m->start_us)
        ? (double)(m->end_us - m->start_us) / 1000000.0
        : 0.0;
    double actual_fps = elapsed_s > 0.0 ? (double)m->frames_encoded / elapsed_s : 0.0;
    double avg_bitrate_kbps = elapsed_s > 0.0
        ? ((double)m->total_bytes * 8.0) / (elapsed_s * 1000.0)
        : 0.0;
    double avg_idr_interval = m->idr_interval_samples > 0u
        ? (double)m->idr_interval_sum / (double)m->idr_interval_samples
        : 0.0;

    gs_percentile_us_t cap_p  = gs_metrics_percentiles(m->capture_samples, m->sample_count);
    gs_percentile_us_t enc_p  = gs_metrics_percentiles(m->encode_samples, m->sample_count);
    gs_percentile_us_t pipe_p = gs_metrics_percentiles(m->pipe_samples, m->sample_count);
    double cpu_pct = gs_metrics_cpu_percent(m);

    printf("\n=== stream-capture %s report ===\n", mode_label);
    printf("HDMI input          : %ux%u @ %.2f fps (pixel_format=%s)\n",
           in_w, in_h, (double)in_fps_milli / 1000.0, pixfmt_str ? pixfmt_str : "unknown");
    printf("VENC output         : %ux%u codec=%s hw_scale=%s\n",
           out_w, out_h, codec_str ? codec_str : "unknown", hw_scaled ? "rga-nv12" : "direct-dmabuf");
    printf("DMA-BUF / VENC      : dmabuf=%s venc=%s\n",
           dmabuf_ok ? "OK" : "FAIL", venc_ok ? "OK" : "FAIL");
    printf("Duration            : %.2f s\n", elapsed_s);
    printf("Encoded frames      : %llu (actual FPS=%.2f, dropped=%llu, IDR=%llu, avg_idr_interval=%.1f frames)\n",
           (unsigned long long)m->frames_encoded, actual_fps,
           (unsigned long long)m->frames_dropped, (unsigned long long)m->idr_frames,
           avg_idr_interval);
    printf("Bitrate             : avg=%.1f kbps, peak_1s=%.1f kbps, bytes=%llu\n",
           avg_bitrate_kbps, m->peak_bitrate_kbps, (unsigned long long)m->total_bytes);
    printf("Latency [capture_submit_us]  (host V4L2 DQBUF -> VENC SendFrame return, incl. RGA if scaled; NOT end-to-end):\n");
    printf("  samples=%u misses=%llu avg=%.1f us  P50=%u us  P95=%u us  P99=%u us  max=%u us\n",
           m->sample_count, (unsigned long long)m->timing_misses,
           cap_p.avg, cap_p.p50, cap_p.p95, cap_p.p99, cap_p.max);
    printf("Latency [host_encode_us]     (host-observed VENC SendFrame return -> GetStream return; includes queuing/scheduling):\n");
    printf("  avg=%.1f us  P50=%u us  P95=%u us  P99=%u us  max=%u us\n",
           enc_p.avg, enc_p.p50, enc_p.p95, enc_p.p99, enc_p.max);
    printf("Latency [local_capture_encode_us] (host V4L2 DQBUF -> Annex-B copy/scan ready, measured directly per PTS; excludes HDMI wire, RTP/network, client decode):\n");
    printf("  avg=%.1f us  P50=%u us  P95=%u us  P99=%u us  max=%u us\n",
           pipe_p.avg, pipe_p.p50, pipe_p.p95, pipe_p.p99, pipe_p.max);
    printf("Process resources   : cpu=%.1f%%  rss=%llu KiB\n",
           cpu_pct, (unsigned long long)m->rss_kib);
    printf("========================================\n");
    fflush(stdout);
}
