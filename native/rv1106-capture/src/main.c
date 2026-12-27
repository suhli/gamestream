/* SPDX-License-Identifier: MIT OR Apache-2.0 */
#define _POSIX_C_SOURCE 200809L

#include "alsa_opus.h"
#include "capture_config.h"
#include "ipc_client.h"
#include "ipc_proto.h"
#include "metrics.h"
#include "rkmpi_venc.h"
#include "v4l2_hdmi.h"

#include <errno.h>
#include <fcntl.h>
#include <getopt.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <time.h>
#include <unistd.h>

static atomic_bool g_stop_requested = false;
static int g_wakeup_pipe[2] = {-1, -1}; /* Config/state change wakeups */
static int g_stop_pipe[2]   = {-1, -1}; /* Stop-only cancellation pipe for IPC sends/reads */

uint64_t gs_monotonic_us(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000u + (uint64_t)ts.tv_nsec / 1000u;
}

void gs_capture_config_defaults(gs_capture_config_t *cfg) {
    memset(cfg, 0, sizeof(*cfg));
    cfg->mode = GS_MODE_DAEMON;
    snprintf(cfg->video_device, sizeof(cfg->video_device), "%s", GS_DEFAULT_VIDEO_DEV);
    snprintf(cfg->subdev_device, sizeof(cfg->subdev_device), "%s", GS_DEFAULT_SUBDEV_DEV);
    snprintf(cfg->hdmi_status_file, sizeof(cfg->hdmi_status_file), "%s", GS_DEFAULT_HDMI_STATUS_FILE);
    snprintf(cfg->audio_device, sizeof(cfg->audio_device), "%s", GS_DEFAULT_AUDIO_DEV);
    cfg->audio_bitrate_bps = 96000u;
    cfg->audio_frame_ms    = 5u;
    cfg->duration_secs    = 10u;
    cfg->codec            = GS_CODEC_H264;
    cfg->rc_mode          = GS_RC_CBR;
    cfg->low_latency      = true;
    cfg->allow_hw_scale   = false;
    cfg->target_width     = 0u; /* 0 = match HDMI input */
    cfg->target_height    = 0u;
    cfg->target_fps       = GS_DEFAULT_FPS;
    cfg->bitrate_kbps     = GS_DEFAULT_BITRATE_KBPS;
    cfg->max_bitrate_kbps = 20000u;
    cfg->gop              = GS_DEFAULT_GOP;
    cfg->capture_buffers  = GS_DEFAULT_CAPTURE_BUFFERS;
    cfg->encoder_buffers  = GS_DEFAULT_ENCODER_BUFFERS;
    cfg->venc_channel     = 0u;
    cfg->verbose          = false;
}

static void wake_all(void) {
    if (g_wakeup_pipe[1] >= 0) {
        uint8_t b = 1;
        ssize_t r = write(g_wakeup_pipe[1], &b, 1);
        (void)r;
    }
}

static void request_stop(void) {
    atomic_store(&g_stop_requested, true);
    if (g_stop_pipe[1] >= 0) {
        uint8_t b = 1;
        ssize_t r = write(g_stop_pipe[1], &b, 1);
        (void)r;
    }
    wake_all();
}

static void drain_wakeup_pipe(void) {
    if (g_wakeup_pipe[0] < 0) {
        return;
    }
    uint8_t buf[32];
    while (read(g_wakeup_pipe[0], buf, sizeof(buf)) > 0) {
        /* drain */
    }
}

static void on_signal(int sig) {
    (void)sig;
    request_stop();
}

static int init_pipe_pair(int p[2]) {
    if (pipe(p) != 0) {
        return -1;
    }
    for (int i = 0; i < 2; i++) {
        int fl = fcntl(p[i], F_GETFL, 0);
        if (fl >= 0) {
            (void)fcntl(p[i], F_SETFL, fl | O_NONBLOCK);
        }
        int fdfl = fcntl(p[i], F_GETFD, 0);
        if (fdfl >= 0) {
            (void)fcntl(p[i], F_SETFD, fdfl | FD_CLOEXEC);
        }
    }
    return 0;
}

static int init_wakeup_pipe(void) {
    if (init_pipe_pair(g_wakeup_pipe) != 0) {
        return -1;
    }
    if (init_pipe_pair(g_stop_pipe) != 0) {
        close(g_wakeup_pipe[0]); close(g_wakeup_pipe[1]);
        g_wakeup_pipe[0] = g_wakeup_pipe[1] = -1;
        return -1;
    }
    return 0;
}

static void close_wakeup_pipe(void) {
    for (int i = 0; i < 2; i++) {
        if (g_wakeup_pipe[i] >= 0) {
            close(g_wakeup_pipe[i]);
            g_wakeup_pipe[i] = -1;
        }
        if (g_stop_pipe[i] >= 0) {
            close(g_stop_pipe[i]);
            g_stop_pipe[i] = -1;
        }
    }
}

static bool parse_u32_checked(const char *s, uint32_t min_v, uint32_t max_v, uint32_t *out) {
    if (!s || s[0] == '\0' || s[0] == '-' || s[0] == '+') {
        return false;
    }
    errno = 0;
    char *end = NULL;
    unsigned long val = strtoul(s, &end, 10);
    if (errno != 0 || !end || *end != '\0' || val < (unsigned long)min_v || val > (unsigned long)max_v) {
        return false;
    }
    *out = (uint32_t)val;
    return true;
}

static const char *codec_name(uint8_t codec) {
    return (codec == GS_CODEC_H265) ? "h265" : "h264";
}

/* ============================================================================
 * Mode 1: --probe (standalone non-destructive hardware capability probe)
 * ==========================================================================*/
static int run_probe_mode(const gs_capture_config_t *cfg) {
    gs_v4l2_ctx_t v4l2;
    gs_v4l2_init(&v4l2);

    bool subdev_ok = (gs_v4l2_open_subdev(&v4l2, cfg->subdev_device, false) == 0);
    int subdev_err = subdev_ok ? 0 : errno;

    gs_hdmi_timing_t tim;
    memset(&tim, 0, sizeof(tim));
    bool timing_ok = false;
    if (subdev_ok) {
        timing_ok = (gs_hdmi_query_timing(&v4l2, cfg->hdmi_status_file, &tim) == 0);
    } else {
        int dbg = gs_hdmi_check_debugfs(cfg->hdmi_status_file);
        if (dbg >= 0) {
            tim.debugfs_present = true;
            tim.debugfs_plugin = (dbg == 1);
        }
    }

    bool video_ok = (gs_v4l2_open_video(&v4l2, cfg->video_device) == 0);
    int video_err = video_ok ? 0 : errno;

    bool dmabuf_ok = false;
    bool venc_ok = false;
    bool rkmpi_ok = (gs_rkmpi_sys_init() == 0);
    if (rkmpi_ok) {
        uint32_t pw = tim.locked ? tim.width : 1280u;
        uint32_t ph = tim.locked ? tim.height : 720u;
        (void)gs_rkmpi_probe_capabilities(pw, ph, cfg->codec, &dmabuf_ok, &venc_ok);
        gs_rkmpi_sys_exit();
    }

    if (cfg->json_output) {
        printf("{\"video_device\":\"%s\",\"video_open\":%s,\"video_errno\":%d,"
               "\"driver\":\"%s\",\"card\":\"%s\",\"mplane_capture\":%s,\"yuyv\":%s,"
               "\"subdev_device\":\"%s\",\"subdev_open\":%s,\"subdev_errno\":%d,"
               "\"debugfs_present\":%s,\"debugfs_plugin\":%s,"
               "\"hdmi_locked\":%s,\"width\":%u,\"height\":%u,\"fps_milli\":%u,"
               "\"rkmpi_sys\":%s,\"dmabuf_pool\":%s,\"venc_%s\":%s,\"rss_kib\":%llu}\n",
               cfg->video_device, video_ok ? "true" : "false", video_err,
               v4l2.caps.driver, v4l2.caps.card,
               v4l2.caps.has_mplane_capture ? "true" : "false",
               v4l2.caps.supports_yuyv ? "true" : "false",
               cfg->subdev_device, subdev_ok ? "true" : "false", subdev_err,
               tim.debugfs_present ? "true" : "false",
               tim.debugfs_plugin ? "true" : "false",
               (timing_ok && tim.locked) ? "true" : "false",
               tim.width, tim.height, tim.fps_milli,
               rkmpi_ok ? "true" : "false",
               dmabuf_ok ? "true" : "false",
               codec_name(cfg->codec),
               venc_ok ? "true" : "false",
               (unsigned long long)gs_read_process_rss_kib());
    } else {
        printf("=== stream-capture hardware probe ===\n");
        printf("Video device  : %s (%s)\n", cfg->video_device, video_ok ? "OK" : strerror(video_err));
        if (video_ok) {
            printf("  driver      : %s\n", v4l2.caps.driver);
            printf("  card        : %s\n", v4l2.caps.card);
            printf("  bus_info    : %s\n", v4l2.caps.bus_info);
            printf("  mplane/strm : mplane=%s streaming=%s yuyv=%s\n",
                   v4l2.caps.has_mplane_capture ? "yes" : "no",
                   v4l2.caps.has_streaming ? "yes" : "no",
                   v4l2.caps.supports_yuyv ? "yes" : "no");
        }
        printf("Subdev device : %s (%s)\n", cfg->subdev_device, subdev_ok ? "OK" : strerror(subdev_err));
        printf("HDMI debugfs  : %s (present=%s plugin=%s)\n",
               cfg->hdmi_status_file,
               tim.debugfs_present ? "yes" : "no",
               tim.debugfs_plugin ? "yes" : "no");
        printf("HDMI signal   : locked=%s %ux%u @ %.2f fps (interlaced=%s)\n",
               (timing_ok && tim.locked) ? "yes" : "no",
               tim.width, tim.height, (double)tim.fps_milli / 1000.0,
               tim.interlaced ? "yes" : "no");
        printf("RKMPI SYS     : %s\n", rkmpi_ok ? "OK" : "FAIL");
        printf("DMA-BUF pool  : %s\n", dmabuf_ok ? "OK" : "FAIL");
        printf("VENC (%s)    : %s\n", codec_name(cfg->codec), venc_ok ? "OK" : "FAIL");
        printf("Process RSS   : %llu KiB\n", (unsigned long long)gs_read_process_rss_kib());
        printf("=====================================\n");
    }

    gs_v4l2_close_video(&v4l2);
    gs_v4l2_close_subdev(&v4l2);

    return (video_ok && v4l2.caps.supports_yuyv && subdev_ok && rkmpi_ok && dmabuf_ok && venc_ok) ? 0 : 1;
}

/* ============================================================================
 * Shared Capture+Encode Pipeline Runner
 * ==========================================================================*/
typedef struct gs_pipeline_runtime {
    const gs_capture_config_t *base_cfg;
    gs_capture_config_t        active_cfg;
    pthread_mutex_t            cfg_lock;
    atomic_uint                cfg_gen;
    atomic_uint                bitrate_gen; /* Monotonic counter for pending bitrate updates (M5) */
    atomic_bool                fatal_setup_error;

    gs_ipc_client_t           *ipc;        /* NULL in standalone modes */
    FILE                      *out_file;   /* non-NULL in --capture-test */
    uint64_t                   stop_at_us; /* 0 = run until stopped */
    atomic_bool                io_write_failed;

    gs_v4l2_ctx_t              v4l2;
    gs_rkmpi_ctx_t            *rkmpi;
    gs_metrics_t               metrics;

    atomic_bool                streaming_enabled;
    atomic_bool                reader_running;
    atomic_bool                reader_fatal;

    pthread_mutex_t            status_lock;
    gs_ipc_status_t            status;
    uint32_t                   output_fps_milli;
} gs_pipeline_runtime_t;

static void *venc_reader_thread(void *arg) {
    gs_pipeline_runtime_t *rt = (gs_pipeline_runtime_t *)arg;
    gs_encoded_frame_t frame;
    memset(&frame, 0, sizeof(frame));
    int consecutive_errors = 0;

    while (atomic_load(&rt->reader_running) && !atomic_load(&g_stop_requested)) {
        int r = gs_rkmpi_get_encoded_frame(rt->rkmpi, 100, &frame);
        if (r == 0) {
            continue;
        }
        if (r < 0) {
            if (!atomic_load(&rt->reader_running)) {
                break;
            }
            consecutive_errors++;
            if (consecutive_errors >= 10) {
                fprintf(stderr, "stream-capture: VENC reader hit %d consecutive errors -> requesting rebuild\n",
                        consecutive_errors);
                atomic_store(&rt->reader_fatal, true);
                wake_all();
                break;
            }
            struct timespec ts = { .tv_sec = 0, .tv_nsec = 5000000L };
            (void)nanosleep(&ts, NULL);
            continue;
        }
        consecutive_errors = 0;

        uint64_t now_us = gs_monotonic_us();
        uint32_t out_w = 0, out_h = 0, fps_milli = 60000u;
        uint8_t codec = GS_CODEC_H264;

        pthread_mutex_lock(&rt->status_lock);
        out_w = rt->status.output_width;
        out_h = rt->status.output_height;
        fps_milli = rt->output_fps_milli ? rt->output_fps_milli : 60000u;
        codec = rt->status.codec;
        gs_metrics_record_frame(&rt->metrics, frame.timing_valid,
                                frame.capture_us, frame.encode_us,
                                frame.local_pipe_us, frame.len, frame.is_keyframe, now_us);
        rt->status.frames_encoded = rt->metrics.frames_encoded;
        rt->status.idr_count      = rt->metrics.idr_frames;
        rt->status.capture_avg_us = rt->metrics.sample_count
            ? (uint32_t)(rt->metrics.capture_sum_us / rt->metrics.sample_count) : 0u;
        rt->status.encode_avg_us  = rt->metrics.sample_count
            ? (uint32_t)(rt->metrics.encode_sum_us / rt->metrics.sample_count) : 0u;
        double dt = (now_us > rt->metrics.start_us)
            ? (double)(now_us - rt->metrics.start_us) / 1000000.0 : 0.0;
        if (dt > 0.1) {
            rt->status.actual_fps_milli = (uint32_t)(((double)rt->metrics.frames_encoded / dt) * 1000.0);
        }
        pthread_mutex_unlock(&rt->status_lock);

        if (rt->out_file) {
            if (fwrite(frame.data, 1, frame.len, rt->out_file) != frame.len) {
                fprintf(stderr, "stream-capture: fwrite failed: %s\n", strerror(errno));
                atomic_store(&rt->io_write_failed, true);
                request_stop();
                break;
            }
        }

        if (rt->ipc) {
            gs_ipc_frame_meta_t meta;
            memset(&meta, 0, sizeof(meta));
            meta.frame_seq   = frame.seq;
            meta.codec       = codec;
            meta.is_keyframe = frame.is_keyframe ? 1u : 0u;
            meta.flags       = (frame.has_param_sets ? GS_FRAME_FLAG_HAS_PARAM_SETS : 0u)
                             | (frame.hw_scaled ? GS_FRAME_FLAG_HW_SCALED : 0u);
            meta.width       = out_w;
            meta.height      = out_h;
            meta.fps_milli   = fps_milli;
            meta.pts_us      = frame.pts_us;
            meta.capture_us  = frame.capture_us;
            meta.encode_us   = frame.encode_us;
            meta.data_len    = (uint32_t)frame.len;

            int sret = gs_ipc_client_send_video_frame(rt->ipc, &meta, frame.data, frame.len, 25);
            if (sret == 1) {
                pthread_mutex_lock(&rt->status_lock);
                rt->status.ipc_send_drops = rt->ipc->data_send_drops;
                gs_metrics_record_drop(&rt->metrics);
                rt->status.frames_dropped = rt->metrics.frames_dropped;
                pthread_mutex_unlock(&rt->status_lock);
                (void)gs_rkmpi_request_idr(rt->rkmpi, true);
            } else if (sret < 0) {
                fprintf(stderr, "stream-capture: data IPC disconnected or stalled mid-frame\n");
                request_stop();
                break;
            }
        }

        if (rt->stop_at_us > 0u && now_us >= rt->stop_at_us) {
            request_stop();
            break;
        }
    }

    gs_encoded_frame_free(&frame);
    return NULL;
}

static void *ctrl_listener_thread(void *arg) {
    gs_pipeline_runtime_t *rt = (gs_pipeline_runtime_t *)arg;
    uint8_t payload[GS_IPC_MAX_CTRL_PAYLOAD];

    while (!atomic_load(&g_stop_requested)) {
        gs_ipc_header_t hdr;
        /* Poll stop_pipe (not ordinary wakeup_pipe) so config wakeups never interrupt ctrl recv */
        int r = gs_ipc_client_recv_ctrl(rt->ipc, g_stop_pipe[0], 200, &hdr, payload, sizeof(payload));
        if (r == 0) {
            continue;
        }
        if (r < 0) {
            fprintf(stderr, "stream-capture: control IPC closed\n");
            request_stop();
            break;
        }

        int send_rc = 0;
        switch (hdr.msg_type) {
            case GS_MSG_CMD_START:
                atomic_store(&rt->streaming_enabled, true);
                wake_all();
                send_rc = gs_ipc_client_send_ack(rt->ipc, hdr.seq, 0, "started");
                break;

            case GS_MSG_CMD_STOP:
                atomic_store(&rt->streaming_enabled, false);
                wake_all();
                send_rc = gs_ipc_client_send_ack(rt->ipc, hdr.seq, 0, "stopped");
                break;

            case GS_MSG_CMD_CONFIGURE: {
                gs_ipc_configure_t c;
                if (gs_ipc_decode_configure(payload, hdr.payload_len, &c) != 0) {
                    send_rc = gs_ipc_client_send_ack(rt->ipc, hdr.seq, -EINVAL, "invalid configure payload");
                    break;
                }
                if (c.codec != GS_CODEC_H264 && c.codec != GS_CODEC_H265) {
                    send_rc = gs_ipc_client_send_ack(rt->ipc, hdr.seq, -EINVAL, "unsupported codec");
                    break;
                }
                pthread_mutex_lock(&rt->cfg_lock);
                rt->active_cfg.codec            = c.codec;
                rt->active_cfg.rc_mode          = (c.rc_mode == GS_RC_VBR) ? GS_RC_VBR : GS_RC_CBR;
                rt->active_cfg.low_latency      = (c.low_latency != 0u);
                rt->active_cfg.allow_hw_scale   = (c.allow_hw_scale != 0u);
                rt->active_cfg.target_width     = c.width;
                rt->active_cfg.target_height    = c.height;
                rt->active_cfg.target_fps       = c.fps > 0u ? c.fps : 60u;
                rt->active_cfg.bitrate_kbps     = (c.bitrate_kbps >= 100u && c.bitrate_kbps <= 200000u)
                    ? c.bitrate_kbps : GS_DEFAULT_BITRATE_KBPS;
                uint64_t def_max = ((uint64_t)rt->active_cfg.bitrate_kbps * 5ULL) / 4ULL;
                if (def_max > 200000ULL) def_max = 200000ULL;
                rt->active_cfg.max_bitrate_kbps =
                    (c.max_bitrate_kbps >= rt->active_cfg.bitrate_kbps && c.max_bitrate_kbps <= 200000u)
                    ? c.max_bitrate_kbps : (uint32_t)def_max;
                rt->active_cfg.gop              = c.gop > 0u ? c.gop : 60u;
                rt->active_cfg.capture_buffers  = (c.capture_buffers >= 2u && c.capture_buffers <= GS_MAX_CAPTURE_BUFFERS)
                    ? c.capture_buffers : GS_DEFAULT_CAPTURE_BUFFERS;
                rt->active_cfg.encoder_buffers  = (c.encoder_buffers >= 2u && c.encoder_buffers <= 8u)
                    ? c.encoder_buffers : GS_DEFAULT_ENCODER_BUFFERS;
                rt->active_cfg.venc_channel     = c.venc_channel;
                pthread_mutex_unlock(&rt->cfg_lock);

                atomic_fetch_add(&rt->cfg_gen, 1u);
                wake_all();
                send_rc = gs_ipc_client_send_ack(rt->ipc, hdr.seq, 0, "configured");
                break;
            }

            case GS_MSG_CMD_REQUEST_IDR: {
                bool instant = (hdr.payload_len >= 1u) ? (payload[0] != 0u) : true;
                int ret = gs_rkmpi_request_idr(rt->rkmpi, instant);
                send_rc = gs_ipc_client_send_ack(rt->ipc, hdr.seq, ret, ret == 0 ? "idr_requested" : "idr_failed");
                break;
            }

            case GS_MSG_CMD_SET_BITRATE: {
                if (hdr.payload_len < 8u) {
                    send_rc = gs_ipc_client_send_ack(rt->ipc, hdr.seq, -EINVAL, "short bitrate payload");
                    break;
                }
                uint32_t br = (uint32_t)payload[0] | ((uint32_t)payload[1] << 8)
                            | ((uint32_t)payload[2] << 16) | ((uint32_t)payload[3] << 24);
                uint32_t mx = (uint32_t)payload[4] | ((uint32_t)payload[5] << 8)
                            | ((uint32_t)payload[6] << 16) | ((uint32_t)payload[7] << 24);
                if (br < 100u || br > 200000u) {
                    send_rc = gs_ipc_client_send_ack(rt->ipc, hdr.seq, -EINVAL, "bitrate out of range");
                    break;
                }
                pthread_mutex_lock(&rt->cfg_lock);
                rt->active_cfg.bitrate_kbps = br;
                rt->active_cfg.max_bitrate_kbps = mx;
                atomic_fetch_add(&rt->bitrate_gen, 1u);
                pthread_mutex_unlock(&rt->cfg_lock);

                int ret = gs_rkmpi_set_bitrate(rt->rkmpi, br, mx);
                if (ret == 0) {
                    pthread_mutex_lock(&rt->status_lock);
                    rt->status.bitrate_kbps = br;
                    pthread_mutex_unlock(&rt->status_lock);
                } else {
                    atomic_fetch_add(&rt->cfg_gen, 1u);
                    wake_all();
                }
                send_rc = gs_ipc_client_send_ack(rt->ipc, hdr.seq, ret,
                                                 ret == 0 ? "bitrate_updated" : "bitrate_rebuild");
                break;
            }

            case GS_MSG_CMD_QUERY_STATUS: {
                gs_ipc_status_t snap;
                pthread_mutex_lock(&rt->status_lock);
                snap = rt->status;
                pthread_mutex_unlock(&rt->status_lock);
                send_rc = gs_ipc_client_send_status(rt->ipc, hdr.seq, &snap, false);
                break;
            }

            case GS_MSG_CMD_SHUTDOWN:
                (void)gs_ipc_client_send_ack(rt->ipc, hdr.seq, 0, "shutting_down");
                request_stop();
                break;

            default:
                send_rc = gs_ipc_client_send_ack(rt->ipc, hdr.seq, -ENOTSUP, "unknown_cmd");
                break;
        }

        if (send_rc < 0) {
            fprintf(stderr, "stream-capture: control IPC write failed\n");
            request_stop();
            break;
        }
    }
    return NULL;
}

static void emit_signal_event(gs_pipeline_runtime_t *rt, const gs_hdmi_timing_t *tim, uint32_t pixfmt) {
    if (!rt->ipc) {
        return;
    }
    gs_ipc_signal_event_t ev;
    memset(&ev, 0, sizeof(ev));
    ev.locked              = tim->locked ? 1u : 0u;
    ev.reason              = tim->reason;
    ev.width               = tim->width;
    ev.height              = tim->height;
    ev.fps_milli           = tim->fps_milli;
    ev.pixel_format_fourcc = pixfmt;
    if (gs_ipc_client_send_signal_evt(rt->ipc, &ev) < 0) {
        request_stop();
    }
}

static bool record_setup_failure(gs_pipeline_runtime_t *rt, int *streak, int err_code, const char *msg) {
    (*streak)++;
    bool fatal = (*streak >= 5);
    pthread_mutex_lock(&rt->status_lock);
    rt->status.state = fatal ? GS_STATE_ERROR : GS_STATE_RECOVERING;
    rt->status.last_error_code = (err_code < 0) ? err_code : -err_code;
    pthread_mutex_unlock(&rt->status_lock);
    if (rt->ipc) {
        if (gs_ipc_client_send_error_evt(rt->ipc, (err_code < 0) ? err_code : -err_code,
                                         fatal ? 1u : 0u, msg) < 0) {
            request_stop();
        }
    }
    if (fatal) {
        fprintf(stderr, "stream-capture: fatal hardware setup failure after %d attempts: %s\n",
                *streak, msg);
        atomic_store(&rt->fatal_setup_error, true);
        request_stop();
    }
    return fatal;
}

static int run_pipeline_loop(gs_pipeline_runtime_t *rt) {
    if (gs_rkmpi_sys_init() != 0) {
        fprintf(stderr, "stream-capture: RK_MPI_SYS_Init failed\n");
        if (rt->ipc) {
            (void)gs_ipc_client_send_error_evt(rt->ipc, -EIO, 1, "RK_MPI_SYS_Init failed");
        }
        return 1;
    }

    rt->rkmpi = gs_rkmpi_create();
    if (!rt->rkmpi) {
        gs_rkmpi_sys_exit();
        return 1;
    }

    gs_v4l2_init(&rt->v4l2);
    if (gs_v4l2_open_subdev(&rt->v4l2, rt->active_cfg.subdev_device, true) != 0) {
        int err = errno;
        fprintf(stderr, "stream-capture: failed to open subdev %s: %s\n",
                rt->active_cfg.subdev_device, strerror(err));
        if (rt->ipc) {
            (void)gs_ipc_client_send_error_evt(rt->ipc, -err, 1, "failed to open HDMI subdev");
        }
        gs_rkmpi_destroy(rt->rkmpi);
        gs_rkmpi_sys_exit();
        return 1;
    }

    pthread_t ctrl_tid;
    bool ctrl_started = false;
    if (rt->ipc) {
        if (pthread_create(&ctrl_tid, NULL, ctrl_listener_thread, rt) == 0) {
            ctrl_started = true;
        }
    }

    bool last_locked = false;
    uint32_t last_w = 0, last_h = 0, last_fps = 0;
    char pixfmt_str[5] = "YUYV";
    bool dmabuf_ok = false, venc_ok = false, hw_scaled = false;
    int setup_fail_streak = 0;

    while (!atomic_load(&g_stop_requested)) {
        drain_wakeup_pipe();

        if (rt->stop_at_us > 0u && gs_monotonic_us() >= rt->stop_at_us) {
            break;
        }

        if (!atomic_load(&rt->streaming_enabled)) {
            setup_fail_streak = 0;
            pthread_mutex_lock(&rt->status_lock);
            rt->status.state = GS_STATE_IDLE;
            pthread_mutex_unlock(&rt->status_lock);
            (void)gs_hdmi_wait_source_change(&rt->v4l2, g_wakeup_pipe[0], 100);
            continue;
        }

        gs_hdmi_timing_t tim;
        if (gs_hdmi_query_timing(&rt->v4l2, rt->active_cfg.hdmi_status_file, &tim) != 0) {
            int err = errno ? errno : EIO;
            if (record_setup_failure(rt, &setup_fail_streak, err, "VIDIOC_QUERY_DV_TIMINGS failed")) {
                break;
            }
            (void)gs_hdmi_wait_source_change(&rt->v4l2, g_wakeup_pipe[0], 300);
            continue;
        }

        if (!tim.locked) {
            /* Positively identified HDMI no-signal / sleep: reset setup failure budget and wait. */
            setup_fail_streak = 0;
            if (last_locked) {
                last_locked = false;
                emit_signal_event(rt, &tim, 0);
            }
            pthread_mutex_lock(&rt->status_lock);
            rt->status.state = GS_STATE_WAITING_SIGNAL;
            rt->status.signal_locked = 0;
            rt->status.input_width = 0;
            rt->status.input_height = 0;
            rt->status.input_fps_milli = 0;
            pthread_mutex_unlock(&rt->status_lock);

            (void)gs_hdmi_wait_source_change(&rt->v4l2, g_wakeup_pipe[0], 250);
            continue;
        }

        if (!last_locked || tim.width != last_w || tim.height != last_h || tim.fps_milli != last_fps) {
            gs_hdmi_timing_t ev_t = tim;
            if (last_locked) {
                ev_t.reason = GS_SIG_REASON_FORMAT_CHANGED;
            }
            last_locked = true;
            last_w = tim.width;
            last_h = tim.height;
            last_fps = tim.fps_milli;
            emit_signal_event(rt, &ev_t, 0x56595559u);
        }

        pthread_mutex_lock(&rt->status_lock);
        rt->status.signal_locked = 1;
        rt->status.input_width = tim.width;
        rt->status.input_height = tim.height;
        rt->status.input_fps_milli = tim.fps_milli;
        pthread_mutex_unlock(&rt->status_lock);

        /* Snapshot active configuration and generations BEFORE starting hardware */
        gs_capture_config_t cfg_snap;
        pthread_mutex_lock(&rt->cfg_lock);
        unsigned int seen_gen = atomic_load(&rt->cfg_gen);
        unsigned int seen_br_gen = atomic_load(&rt->bitrate_gen);
        cfg_snap = rt->active_cfg;
        pthread_mutex_unlock(&rt->cfg_lock);

        if (gs_v4l2_open_video(&rt->v4l2, cfg_snap.video_device) != 0) {
            int err = errno ? errno : EIO;
            fprintf(stderr, "stream-capture: open %s failed: %s\n", cfg_snap.video_device, strerror(err));
            const char *msg = (err == EBUSY) ? "video device busy (check vendor kvm_video)" : "open video device failed";
            if (record_setup_failure(rt, &setup_fail_streak, err, msg)) {
                break;
            }
            (void)gs_hdmi_wait_source_change(&rt->v4l2, g_wakeup_pipe[0], 500);
            continue;
        }

        if (gs_v4l2_setup_dmabuf(&rt->v4l2, tim.width, tim.height, cfg_snap.capture_buffers) != 0) {
            int err = errno ? errno : EIO;
            fprintf(stderr, "stream-capture: V4L2 DMABUF setup failed (%ux%u): %s\n",
                    tim.width, tim.height, strerror(err));
            gs_v4l2_close_video(&rt->v4l2);
            if (record_setup_failure(rt, &setup_fail_streak, err, "V4L2 DMABUF setup failed")) {
                break;
            }
            (void)gs_hdmi_wait_source_change(&rt->v4l2, g_wakeup_pipe[0], 300);
            continue;
        }
        gs_fourcc_to_str(rt->v4l2.fmt.pixelformat, pixfmt_str);

        uint32_t blk_sz = rt->v4l2.fmt.sizeimage[0];
        if (gs_rkmpi_pool_init(rt->rkmpi, blk_sz, rt->v4l2.fmt.actual_buf_count) != 0) {
            fprintf(stderr, "stream-capture: RKMPI MB Pool init failed (size=%u)\n", blk_sz);
            gs_v4l2_close_video(&rt->v4l2);
            if (record_setup_failure(rt, &setup_fail_streak, ENOMEM, "RKMPI MB Pool init failed")) {
                break;
            }
            (void)gs_hdmi_wait_source_change(&rt->v4l2, g_wakeup_pipe[0], 500);
            continue;
        }
        dmabuf_ok = true;

        uint32_t src_fps = (tim.fps_milli >= 1000u) ? ((tim.fps_milli + 500u) / 1000u) : 60u;
        uint32_t dst_fps = (cfg_snap.target_fps > 0u && cfg_snap.target_fps < src_fps)
            ? cfg_snap.target_fps : src_fps;

        /* Start RKMPI VENC BEFORE V4L2 STREAMON so VENC's ~50-60ms channel init does NOT let
         * V4L2 pre-fill 2-3 stale capture frames into the FIFO queue (eliminates 33-50ms startup lag). */
        if (gs_rkmpi_venc_start(rt->rkmpi,
                                rt->v4l2.fmt.width, rt->v4l2.fmt.height,
                                rt->v4l2.fmt.bytesperline[0],
                                cfg_snap.target_width, cfg_snap.target_height,
                                src_fps, dst_fps,
                                cfg_snap.codec, cfg_snap.rc_mode,
                                cfg_snap.bitrate_kbps, cfg_snap.max_bitrate_kbps,
                                cfg_snap.gop, cfg_snap.encoder_buffers,
                                cfg_snap.venc_channel, cfg_snap.low_latency,
                                cfg_snap.allow_hw_scale) != 0) {
            fprintf(stderr, "stream-capture: RKMPI VENC start failed\n");
            gs_v4l2_close_video(&rt->v4l2);
            gs_rkmpi_pool_destroy(rt->rkmpi);
            if (record_setup_failure(rt, &setup_fail_streak, EIO, "RKMPI VENC start failed")) {
                break;
            }
            (void)gs_hdmi_wait_source_change(&rt->v4l2, g_wakeup_pipe[0], 500);
            continue;
        }
        venc_ok = true;

        bool q_ok = true;
        for (uint32_t i = 0; i < rt->v4l2.fmt.actual_buf_count; i++) {
            int fd = -1;
            uint32_t sz = 0;
            if (gs_rkmpi_acquire_for_v4l2(rt->rkmpi, i, &fd, &sz) < 0 ||
                gs_v4l2_qbuf_dmabuf(&rt->v4l2, i, fd, sz) != 0) {
                q_ok = false;
                break;
            }
        }
        if (!q_ok || gs_v4l2_streamon(&rt->v4l2) != 0) {
            int err = errno ? errno : EIO;
            fprintf(stderr, "stream-capture: V4L2 QBUF/STREAMON failed: %s\n", strerror(err));
            gs_rkmpi_venc_stop(rt->rkmpi);
            gs_v4l2_close_video(&rt->v4l2);
            gs_rkmpi_pool_destroy(rt->rkmpi);
            if (record_setup_failure(rt, &setup_fail_streak, err, "V4L2 QBUF/STREAMON failed")) {
                break;
            }
            (void)gs_hdmi_wait_source_change(&rt->v4l2, g_wakeup_pipe[0], 300);
            continue;
        }
        setup_fail_streak = 0;

        /* M5: Replay any bitrate update that arrived between config snapshot and VENC activation */
        pthread_mutex_lock(&rt->cfg_lock);
        bool br_changed = (atomic_load(&rt->bitrate_gen) != seen_br_gen);
        uint32_t latest_br = rt->active_cfg.bitrate_kbps;
        uint32_t latest_max_br = rt->active_cfg.max_bitrate_kbps;
        pthread_mutex_unlock(&rt->cfg_lock);
        if (br_changed) {
            if (gs_rkmpi_set_bitrate(rt->rkmpi, latest_br, latest_max_br) == 0) {
                cfg_snap.bitrate_kbps = latest_br;
                cfg_snap.max_bitrate_kbps = latest_max_br;
            } else {
                atomic_fetch_add(&rt->cfg_gen, 1u);
            }
        }

        uint32_t out_w = 0, out_h = 0, out_fps = dst_fps;
        gs_rkmpi_get_output_info(rt->rkmpi, &out_w, &out_h, &out_fps, &hw_scaled);

        pthread_mutex_lock(&rt->status_lock);
        rt->status.state           = GS_STATE_STREAMING;
        rt->status.signal_locked   = 1;
        rt->status.codec           = cfg_snap.codec;
        rt->status.rc_mode         = cfg_snap.rc_mode;
        rt->status.input_width     = rt->v4l2.fmt.width;
        rt->status.input_height    = rt->v4l2.fmt.height;
        rt->status.input_fps_milli = tim.fps_milli;
        rt->status.output_width    = out_w;
        rt->status.output_height   = out_h;
        rt->status.bitrate_kbps    = cfg_snap.bitrate_kbps;
        rt->status.pipeline_rebuilds++;
        rt->output_fps_milli       = out_fps * 1000u;
        pthread_mutex_unlock(&rt->status_lock);

        atomic_store(&rt->reader_fatal, false);
        atomic_store(&rt->reader_running, true);
        pthread_t reader_tid;
        if (pthread_create(&reader_tid, NULL, venc_reader_thread, rt) != 0) {
            gs_rkmpi_venc_stop(rt->rkmpi);
            gs_v4l2_close_video(&rt->v4l2);
            gs_rkmpi_pool_destroy(rt->rkmpi);
            continue;
        }

        uint32_t frame_num = 0;
        int timeout_streak = 0;
        int reject_streak = 0;
        uint64_t last_timing_poll_us = gs_monotonic_us();

        while (!atomic_load(&g_stop_requested) &&
               atomic_load(&rt->streaming_enabled) &&
               !atomic_load(&rt->reader_fatal) &&
               atomic_load(&rt->cfg_gen) == seen_gen) {
            uint64_t loop_now = gs_monotonic_us();
            if (rt->stop_at_us > 0u && loop_now >= rt->stop_at_us) {
                atomic_store(&g_stop_requested, true);
                break;
            }

            if (rt->v4l2.event_subscribed) {
                if (gs_hdmi_wait_source_change(&rt->v4l2, -1, 0) > 0) {
                    fprintf(stderr, "stream-capture: HDMI source change event -> rebuilding pipeline\n");
                    break;
                }
            } else if (loop_now >= last_timing_poll_us + 1000000u) {
                /* Fallback periodic timing check when subdev event subscription was unavailable */
                last_timing_poll_us = loop_now;
                gs_hdmi_timing_t cur_tim;
                if (gs_hdmi_query_timing(&rt->v4l2, cfg_snap.hdmi_status_file, &cur_tim) == 0) {
                    if (!cur_tim.locked || cur_tim.width != last_w ||
                        cur_tim.height != last_h || cur_tim.fps_milli != last_fps) {
                        fprintf(stderr, "stream-capture: periodic HDMI timing change detected -> rebuilding\n");
                        break;
                    }
                }
            }

            uint32_t idx = 0, bytesused = 0;
            int dq_fd = -1;
            uint64_t dq_ts = 0;
            int dr = gs_v4l2_dqbuf_wait(&rt->v4l2, g_wakeup_pipe[0], 250,
                                        &idx, &dq_fd, &bytesused, &dq_ts);
            if (dr == 0) {
                if (atomic_load(&g_stop_requested) || !atomic_load(&rt->streaming_enabled) ||
                    atomic_load(&rt->reader_fatal) || atomic_load(&rt->cfg_gen) != seen_gen) {
                    break;
                }
                timeout_streak++;
                int dbg = gs_hdmi_check_debugfs(cfg_snap.hdmi_status_file);
                if (dbg == 0 || timeout_streak >= 6) {
                    fprintf(stderr, "stream-capture: HDMI signal timeout (streak=%d) -> rebuilding\n",
                            timeout_streak);
                    break;
                }
                continue;
            }
            if (dr == 2) {
                /* M6: Driver-flagged error, non-zero offset, or truncated capture buffer.
                 * Requeue via authoritative index->MB mapping; rebuild immediately if QBUF fails. */
                int slot_fd = -1;
                uint32_t slot_sz = 0;
                pthread_mutex_lock(&rt->status_lock);
                gs_metrics_record_drop(&rt->metrics);
                rt->status.frames_dropped = rt->metrics.frames_dropped;
                pthread_mutex_unlock(&rt->status_lock);
                if (gs_rkmpi_get_v4l2_slot(rt->rkmpi, idx, &slot_fd, &slot_sz) != 0 ||
                    gs_v4l2_qbuf_dmabuf(&rt->v4l2, idx, slot_fd, slot_sz) != 0) {
                    fprintf(stderr, "stream-capture: failed to requeue invalid capture buffer idx=%u -> rebuilding\n", idx);
                    break;
                }
                continue;
            }
            if (dr < 0) {
                fprintf(stderr, "stream-capture: VIDIOC_DQBUF error: %s -> rebuilding\n", strerror(errno));
                break;
            }
            timeout_streak = 0;

            /* Low-latency drain-to-newest: if V4L2 already completed newer frame(s) in its done-queue
             * (e.g. after a momentary scheduling hiccup), immediately requeue the older frame(s)
             * without wasting VENC time on stale pixels so capture FIFO lag stays strictly 0 frames. */
            bool drain_fatal = false;
            if (cfg_snap.low_latency) {
                for (;;) {
                    uint32_t next_idx = 0, next_bytes = 0;
                    int next_fd = -1;
                    uint64_t next_ts = 0;
                    int nr = gs_v4l2_dqbuf_nonblock(&rt->v4l2, &next_idx, &next_fd, &next_bytes, &next_ts);
                    if (nr == 0) {
                        break;
                    }
                    if (nr < 0) {
                        fprintf(stderr, "stream-capture: nonblock VIDIOC_DQBUF error: %s -> rebuilding\n",
                                strerror(errno));
                        drain_fatal = true;
                        break;
                    }
                    if (nr == 2) {
                        /* Requeue the invalid newer buffer and keep our valid `idx` */
                        int bad_fd = -1;
                        uint32_t bad_sz = 0;
                        if (gs_rkmpi_get_v4l2_slot(rt->rkmpi, next_idx, &bad_fd, &bad_sz) != 0 ||
                            gs_v4l2_qbuf_dmabuf(&rt->v4l2, next_idx, bad_fd, bad_sz) != 0) {
                            drain_fatal = true;
                            break;
                        }
                        continue;
                    }
                    /* Newer valid frame available: requeue the stale `idx` and promote `next_idx`. */
                    int stale_fd = -1;
                    uint32_t stale_sz = 0;
                    if (gs_rkmpi_get_v4l2_slot(rt->rkmpi, idx, &stale_fd, &stale_sz) != 0 ||
                        gs_v4l2_qbuf_dmabuf(&rt->v4l2, idx, stale_fd, stale_sz) != 0) {
                        fprintf(stderr, "stream-capture: failed to requeue stale capture buffer idx=%u -> rebuilding\n", idx);
                        drain_fatal = true;
                        break;
                    }
                    pthread_mutex_lock(&rt->status_lock);
                    gs_metrics_record_drop(&rt->metrics);
                    rt->status.frames_dropped = rt->metrics.frames_dropped;
                    pthread_mutex_unlock(&rt->status_lock);
                    idx = next_idx;
                    dq_fd = next_fd;
                    bytesused = next_bytes;
                    dq_ts = next_ts;
                }
            }
            if (drain_fatal) {
                break;
            }

            uint64_t t_dq = gs_monotonic_us();
            int requeue_fd = -1;
            uint32_t requeue_sz = 0;
            int sret = gs_rkmpi_submit_and_rotate(rt->rkmpi, idx, bytesused,
                                                  t_dq, frame_num++, 50,
                                                  &requeue_fd, &requeue_sz);

            pthread_mutex_lock(&rt->status_lock);
            rt->metrics.frames_captured++;
            rt->status.frames_captured = rt->metrics.frames_captured;
            pthread_mutex_unlock(&rt->status_lock);

            if (sret == 0) {
                reject_streak = 0;
                if (gs_v4l2_qbuf_dmabuf(&rt->v4l2, idx, requeue_fd, requeue_sz) != 0) {
                    fprintf(stderr, "stream-capture: VIDIOC_QBUF failed: %s\n", strerror(errno));
                    break;
                }
            } else if (sret == -EAGAIN) {
                /* Submission rejected (or invalid frame): original buffer safe to requeue immediately */
                reject_streak++;
                pthread_mutex_lock(&rt->status_lock);
                gs_metrics_record_drop(&rt->metrics);
                rt->status.frames_dropped = rt->metrics.frames_dropped;
                pthread_mutex_unlock(&rt->status_lock);
                if (requeue_fd < 0 ||
                    gs_v4l2_qbuf_dmabuf(&rt->v4l2, idx, requeue_fd, requeue_sz) != 0) {
                    fprintf(stderr, "stream-capture: VIDIOC_QBUF on retry failed -> rebuilding\n");
                    break;
                }
                if (reject_streak >= 10) {
                    fprintf(stderr, "stream-capture: VENC rejected %d frames -> rebuilding\n", reject_streak);
                    break;
                }
            } else {
                /* -EBUSY (no replacement DMA-BUF available after accepted submit) or -EIO (invalid refcnt/fatal):
                 * rebuild immediately so no V4L2 buffer slot is ever leaked or permanently lost. */
                fprintf(stderr, "stream-capture: DMA-BUF rotation/VENC fault (%d) -> rebuilding pipeline\n", sret);
                break;
            }
        }

        (void)gs_v4l2_streamoff(&rt->v4l2);
        atomic_store(&rt->reader_running, false);
        pthread_join(reader_tid, NULL);
        gs_rkmpi_venc_stop(rt->rkmpi);
        gs_v4l2_close_video(&rt->v4l2);
        gs_rkmpi_pool_destroy(rt->rkmpi);
    }

    if (ctrl_started) {
        request_stop();
        pthread_join(ctrl_tid, NULL);
    }

    gs_metrics_finish(&rt->metrics, gs_monotonic_us());
    int rc = atomic_load(&rt->fatal_setup_error) ? 1 : 0;
    if (!rt->ipc) {
        const char *label = (rt->base_cfg->mode == GS_MODE_BENCHMARK) ? "benchmark" : "capture-test";
        gs_metrics_print_report(&rt->metrics, label,
                                last_w, last_h, last_fps,
                                rt->status.output_width, rt->status.output_height,
                                pixfmt_str, codec_name(rt->active_cfg.codec),
                                dmabuf_ok, venc_ok, hw_scaled);
        if (rt->metrics.frames_encoded == 0u || atomic_load(&rt->io_write_failed)) {
            fprintf(stderr, "stream-capture: %s failed (encoded_frames=%llu, io_error=%d)\n",
                    label, (unsigned long long)rt->metrics.frames_encoded,
                    atomic_load(&rt->io_write_failed) ? 1 : 0);
            rc = 1;
        }
    }

    gs_v4l2_close_subdev(&rt->v4l2);
    gs_rkmpi_destroy(rt->rkmpi);
    gs_rkmpi_sys_exit();
    return rc;
}

static void print_usage(const char *prog) {
    printf("Usage: %s [MODE] [OPTIONS]\n"
           "\nModes:\n"
           "  --probe                   Probe HDMI, V4L2, DMA-BUF, and RKMPI VENC capabilities\n"
           "  --capture-test            Capture real hardware encoded Annex-B bitstream to file\n"
           "  --benchmark               Run capture+encode benchmark without disk writes\n"
           "  --daemon                  Run as IPC child daemon controlled by streamd\n"
           "  --audio-daemon            Run as ALSA->Opus audio capture daemon controlled by streamd\n"
           "\nOptions:\n"
           "  --video-dev <path>        V4L2 video node (default: %s)\n"
           "  --subdev <path>           V4L2 HDMI subdev node (default: %s)\n"
           "  --hdmi-status-file <path> Debugfs HDMI status path (default: %s)\n"
           "  --ctrl-sock <path>        Control Unix domain socket path (--daemon)\n"
           "  --data-sock <path>        Video data Unix domain socket path (--daemon)\n"
           "  --codec <h264|h265>       Video codec (default: h264)\n"
           "  --rc <cbr|vbr>            Rate control mode (default: cbr)\n"
           "  --width <px>              Target output width (0 = match HDMI input)\n"
           "  --height <px>             Target output height (0 = match HDMI input)\n"
           "  --fps <n>                 Target FPS (default: 60)\n"
           "  --bitrate <kbps>          Target bitrate in kbps (default: 15000)\n"
           "  --max-bitrate <kbps>      Max VBR bitrate in kbps (default: 20000)\n"
           "  --gop <frames>            GOP length (default: 60)\n"
           "  --capture-buffers <n>     V4L2 DMA-BUF count (default: 3)\n"
           "  --encoder-buffers <n>     VENC stream buffer count (default: 3)\n"
           "  --allow-hw-scale          Allow RGA hardware scaling when output != input\n"
           "  --duration <secs>         Duration for --capture-test / --benchmark (default: 10)\n"
           "  --output <path>           Output Annex-B file path for --capture-test\n"
           "  --json                    Machine-readable JSON output for --probe\n"
           "  --help                    Show this help\n",
           prog, GS_DEFAULT_VIDEO_DEV, GS_DEFAULT_SUBDEV_DEV, GS_DEFAULT_HDMI_STATUS_FILE);
}

int main(int argc, char **argv) {
    (void)prctl(PR_SET_PDEATHSIG, SIGTERM);

    gs_capture_config_t cfg;
    gs_capture_config_defaults(&cfg);

    static const struct option long_opts[] = {
        {"probe",            no_argument,       NULL, 1000},
        {"capture-test",     no_argument,       NULL, 1001},
        {"benchmark",        no_argument,       NULL, 1002},
        {"daemon",           no_argument,       NULL, 1003},
        {"audio-daemon",     no_argument,       NULL, 1004},
        {"video-dev",        required_argument, NULL, 1010},
        {"subdev",           required_argument, NULL, 1011},
        {"hdmi-status-file", required_argument, NULL, 1012},
        {"ctrl-sock",        required_argument, NULL, 1013},
        {"data-sock",        required_argument, NULL, 1014},
        {"codec",            required_argument, NULL, 1015},
        {"rc",               required_argument, NULL, 1016},
        {"width",            required_argument, NULL, 1017},
        {"height",           required_argument, NULL, 1018},
        {"fps",              required_argument, NULL, 1019},
        {"bitrate",          required_argument, NULL, 1020},
        {"max-bitrate",      required_argument, NULL, 1021},
        {"gop",              required_argument, NULL, 1022},
        {"capture-buffers",  required_argument, NULL, 1023},
        {"encoder-buffers",  required_argument, NULL, 1024},
        {"allow-hw-scale",   no_argument,       NULL, 1025},
        {"duration",         required_argument, NULL, 1026},
        {"output",           required_argument, NULL, 1027},
        {"json",             no_argument,       NULL, 1028},
        {"verbose",          no_argument,       NULL, 1029},
        {"audio-dev",        required_argument, NULL, 1030},
        {"audio-sock",       required_argument, NULL, 1031},
        {"audio-bitrate",    required_argument, NULL, 1032},
        {"audio-frame-ms",   required_argument, NULL, 1033},
        {"help",             no_argument,       NULL, 'h'},
        {NULL, 0, NULL, 0}
    };

    int opt;
    while ((opt = getopt_long(argc, argv, "h", long_opts, NULL)) != -1) {
        switch (opt) {
            case 1000: cfg.mode = GS_MODE_PROBE; break;
            case 1001: cfg.mode = GS_MODE_CAPTURE_TEST; break;
            case 1002: cfg.mode = GS_MODE_BENCHMARK; break;
            case 1003: cfg.mode = GS_MODE_DAEMON; break;
            case 1004: cfg.mode = GS_MODE_AUDIO_DAEMON; break;
            case 1010: snprintf(cfg.video_device, sizeof(cfg.video_device), "%s", optarg); break;
            case 1011: snprintf(cfg.subdev_device, sizeof(cfg.subdev_device), "%s", optarg); break;
            case 1012: snprintf(cfg.hdmi_status_file, sizeof(cfg.hdmi_status_file), "%s", optarg); break;
            case 1013: snprintf(cfg.ctrl_sock_path, sizeof(cfg.ctrl_sock_path), "%s", optarg); break;
            case 1014: snprintf(cfg.data_sock_path, sizeof(cfg.data_sock_path), "%s", optarg); break;
            case 1015:
                if (strcmp(optarg, "h265") == 0 || strcmp(optarg, "hevc") == 0) {
                    cfg.codec = GS_CODEC_H265;
                } else if (strcmp(optarg, "h264") == 0 || strcmp(optarg, "avc") == 0) {
                    cfg.codec = GS_CODEC_H264;
                } else {
                    fprintf(stderr, "Unsupported codec: %s\n", optarg);
                    return 2;
                }
                break;
            case 1016:
                if (strcmp(optarg, "vbr") == 0) {
                    cfg.rc_mode = GS_RC_VBR;
                } else if (strcmp(optarg, "cbr") == 0) {
                    cfg.rc_mode = GS_RC_CBR;
                } else {
                    fprintf(stderr, "Unsupported rc mode: %s (expected cbr or vbr)\n", optarg);
                    return 2;
                }
                break;
            case 1017:
                if (!parse_u32_checked(optarg, 0u, 4096u, &cfg.target_width)) {
                    fprintf(stderr, "Invalid --width: %s\n", optarg);
                    return 2;
                }
                break;
            case 1018:
                if (!parse_u32_checked(optarg, 0u, 2160u, &cfg.target_height)) {
                    fprintf(stderr, "Invalid --height: %s\n", optarg);
                    return 2;
                }
                break;
            case 1019:
                if (!parse_u32_checked(optarg, 1u, 120u, &cfg.target_fps)) {
                    fprintf(stderr, "Invalid --fps: %s\n", optarg);
                    return 2;
                }
                break;
            case 1020:
                if (!parse_u32_checked(optarg, 100u, 200000u, &cfg.bitrate_kbps)) {
                    fprintf(stderr, "Invalid --bitrate: %s (expected 100..200000)\n", optarg);
                    return 2;
                }
                break;
            case 1021:
                if (!parse_u32_checked(optarg, 100u, 200000u, &cfg.max_bitrate_kbps)) {
                    fprintf(stderr, "Invalid --max-bitrate: %s (expected 100..200000)\n", optarg);
                    return 2;
                }
                break;
            case 1022:
                if (!parse_u32_checked(optarg, 1u, 600u, &cfg.gop)) {
                    fprintf(stderr, "Invalid --gop: %s\n", optarg);
                    return 2;
                }
                break;
            case 1023:
                if (!parse_u32_checked(optarg, 2u, GS_MAX_CAPTURE_BUFFERS, &cfg.capture_buffers)) {
                    fprintf(stderr, "Invalid --capture-buffers: %s\n", optarg);
                    return 2;
                }
                break;
            case 1024:
                if (!parse_u32_checked(optarg, 2u, 8u, &cfg.encoder_buffers)) {
                    fprintf(stderr, "Invalid --encoder-buffers: %s\n", optarg);
                    return 2;
                }
                break;
            case 1025: cfg.allow_hw_scale = true; break;
            case 1026:
                if (!parse_u32_checked(optarg, 1u, 86400u, &cfg.duration_secs)) {
                    fprintf(stderr, "Invalid --duration: %s (expected positive integer seconds)\n", optarg);
                    return 2;
                }
                break;
            case 1027: snprintf(cfg.output_path, sizeof(cfg.output_path), "%s", optarg); break;
            case 1028: cfg.json_output = true; break;
            case 1029: cfg.verbose = true; break;
            case 1030: snprintf(cfg.audio_device, sizeof(cfg.audio_device), "%s", optarg); break;
            case 1031: snprintf(cfg.audio_sock_path, sizeof(cfg.audio_sock_path), "%s", optarg); break;
            case 1032:
                if (!parse_u32_checked(optarg, 16000u, 510000u, &cfg.audio_bitrate_bps)) {
                    fprintf(stderr, "Invalid --audio-bitrate: %s\n", optarg);
                    return 2;
                }
                break;
            case 1033:
                if (!parse_u32_checked(optarg, 5u, 20u, &cfg.audio_frame_ms)) {
                    fprintf(stderr, "Invalid --audio-frame-ms: %s\n", optarg);
                    return 2;
                }
                break;
            case 'h':
                print_usage(argv[0]);
                return 0;
            default:
                print_usage(argv[0]);
                return 2;
        }
    }

    signal(SIGPIPE, SIG_IGN);
    signal(SIGINT, on_signal);
    signal(SIGTERM, on_signal);

    if (cfg.mode == GS_MODE_PROBE) {
        return run_probe_mode(&cfg);
    }

    if (init_wakeup_pipe() != 0) {
        perror("pipe");
        return 1;
    }

    if (cfg.mode == GS_MODE_AUDIO_DAEMON) {
        if (cfg.audio_sock_path[0] == '\0') {
            fprintf(stderr, "stream-capture: --audio-daemon requires --audio-sock\n");
            close_wakeup_pipe();
            return 2;
        }
        int arc = gs_run_audio_daemon(cfg.audio_device, cfg.audio_sock_path,
                                      48000u, 2u, cfg.audio_frame_ms, cfg.audio_bitrate_bps,
                                      g_stop_pipe[0], &g_stop_requested);
        close_wakeup_pipe();
        return arc;
    }

    gs_pipeline_runtime_t rt;
    memset(&rt, 0, sizeof(rt));
    rt.base_cfg = &cfg;
    rt.active_cfg = cfg;
    pthread_mutex_init(&rt.cfg_lock, NULL);
    pthread_mutex_init(&rt.status_lock, NULL);
    gs_metrics_init(&rt.metrics);

    gs_ipc_client_t ipc;
    gs_ipc_client_init(&ipc);
    gs_ipc_client_set_stop_fd(&ipc, g_stop_pipe[0]);

    if (cfg.mode == GS_MODE_DAEMON) {
        if (cfg.ctrl_sock_path[0] == '\0' || cfg.data_sock_path[0] == '\0') {
            fprintf(stderr, "stream-capture: --daemon requires --ctrl-sock and --data-sock\n");
            gs_ipc_client_close(&ipc);
            close_wakeup_pipe();
            return 2;
        }
        if (gs_ipc_client_connect(&ipc, cfg.ctrl_sock_path, cfg.data_sock_path, 5000) != 0) {
            fprintf(stderr, "stream-capture: failed to connect IPC sockets: %s\n", strerror(errno));
            gs_ipc_client_close(&ipc);
            close_wakeup_pipe();
            return 1;
        }
        rt.ipc = &ipc;
        atomic_store(&rt.streaming_enabled, false);
    } else {
        if (cfg.mode == GS_MODE_CAPTURE_TEST) {
            const char *out_p = cfg.output_path[0] ? cfg.output_path : "/tmp/capture.h264";
            rt.out_file = fopen(out_p, "wb");
            if (!rt.out_file) {
                fprintf(stderr, "stream-capture: failed to open %s: %s\n", out_p, strerror(errno));
                gs_ipc_client_close(&ipc);
                close_wakeup_pipe();
                return 1;
            }
        }
        if (cfg.duration_secs > 0u) {
            rt.stop_at_us = gs_monotonic_us() + (uint64_t)cfg.duration_secs * 1000000u;
        }
        atomic_store(&rt.streaming_enabled, true);
    }

    int rc = run_pipeline_loop(&rt);

    if (rt.out_file) {
        if (fflush(rt.out_file) != 0 || fclose(rt.out_file) != 0) {
            fprintf(stderr, "stream-capture: output file flush/close failed: %s\n", strerror(errno));
            rc = 1;
        }
        rt.out_file = NULL;
    }
    gs_ipc_client_close(&ipc);
    pthread_mutex_destroy(&rt.cfg_lock);
    pthread_mutex_destroy(&rt.status_lock);
    close_wakeup_pipe();
    return rc;
}
