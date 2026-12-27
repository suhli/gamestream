/* SPDX-License-Identifier: MIT OR Apache-2.0 */
#ifndef GS_RV1106_V4L2_HDMI_H
#define GS_RV1106_V4L2_HDMI_H

#include <stdbool.h>
#include <stdint.h>

#define GS_V4L2_MAX_PLANES 4u

typedef struct gs_hdmi_timing {
    bool     locked;
    uint8_t  reason;            /* GS_SIG_REASON_* */
    uint32_t width;
    uint32_t height;
    uint32_t fps_milli;         /* e.g. 59940 or 60000 */
    uint64_t pixelclock;
    bool     interlaced;
    bool     debugfs_present;
    bool     debugfs_plugin;
} gs_hdmi_timing_t;

typedef struct gs_v4l2_caps_info {
    char     driver[32];
    char     card[32];
    char     bus_info[32];
    uint32_t version;
    uint32_t capabilities;
    uint32_t device_caps;
    bool     has_mplane_capture;
    bool     has_streaming;
    bool     supports_yuyv;
    bool     supports_dmabuf;
} gs_v4l2_caps_info_t;

typedef struct gs_v4l2_format_info {
    uint32_t width;
    uint32_t height;
    uint32_t pixelformat;
    uint8_t  num_planes;
    uint32_t bytesperline[GS_V4L2_MAX_PLANES];
    uint32_t sizeimage[GS_V4L2_MAX_PLANES];
    uint32_t actual_buf_count;
} gs_v4l2_format_info_t;

typedef struct gs_v4l2_ctx {
    int video_fd;
    int subdev_fd;
    bool streaming;
    bool event_subscribed;
    gs_v4l2_caps_info_t caps;
    gs_v4l2_format_info_t fmt;
} gs_v4l2_ctx_t;

void gs_v4l2_init(gs_v4l2_ctx_t *ctx);
int  gs_v4l2_open_subdev(gs_v4l2_ctx_t *ctx, const char *subdev_path, bool subscribe_events);
void gs_v4l2_close_subdev(gs_v4l2_ctx_t *ctx);

/* Read debugfs HDMI status file if present. Returns 1=plugin, 0=unplugged, -1=unavailable. */
int  gs_hdmi_check_debugfs(const char *status_file);

/* Query current HDMI timing via subdev VIDIOC_QUERY_DV_TIMINGS (+ optional debugfs check). */
int  gs_hdmi_query_timing(gs_v4l2_ctx_t *ctx, const char *status_file, gs_hdmi_timing_t *out);

/* Wait for V4L2_EVENT_SOURCE_CHANGE on subdev with timeout and wakeup_fd cancellation.
 * Returns: 1=source change event received, 0=timeout or woken, -1=error. */
int  gs_hdmi_wait_source_change(gs_v4l2_ctx_t *ctx, int wakeup_fd, int timeout_ms);

/* Open video capture node, verify capabilities via VIDIOC_QUERYCAP. */
int  gs_v4l2_open_video(gs_v4l2_ctx_t *ctx, const char *video_path);
void gs_v4l2_close_video(gs_v4l2_ctx_t *ctx);

/* Configure MPLANE YUYV format, request DMABUF buffers, verify with QUERYBUF.
 * Returns actual driver-negotiated geometry in ctx->fmt. */
int  gs_v4l2_setup_dmabuf(gs_v4l2_ctx_t *ctx, uint32_t width, uint32_t height, uint32_t req_buf_count);

/* Queue a single DMA-BUF fd into V4L2 buffer index. */
int  gs_v4l2_qbuf_dmabuf(gs_v4l2_ctx_t *ctx, uint32_t index, int dmabuf_fd, uint32_t plane_len);

/* Start / stop streaming. */
int  gs_v4l2_streamon(gs_v4l2_ctx_t *ctx);
int  gs_v4l2_streamoff(gs_v4l2_ctx_t *ctx);

/* Poll and dequeue one frame with explicit timeout and wakeup_fd cancellation.
 * Returns: 1=frame dequeued, 2=error/truncated buffer needing requeue, 0=timeout or woken, -1=fatal error. */
int  gs_v4l2_dqbuf_wait(gs_v4l2_ctx_t *ctx, int wakeup_fd, int timeout_ms,
                        uint32_t *out_index, int *out_fd, uint32_t *out_bytesused,
                        uint64_t *out_timestamp_us);

/* Non-blocking dequeue used to drain stale queued V4L2 frames so VENC always encodes the newest frame.
 * Returns: 1=frame dequeued, 2=error/truncated buffer needing requeue, 0=no buffer ready (EAGAIN), -1=fatal error. */
int  gs_v4l2_dqbuf_nonblock(gs_v4l2_ctx_t *ctx,
                            uint32_t *out_index, int *out_fd, uint32_t *out_bytesused,
                            uint64_t *out_timestamp_us);

/* Format FOURCC as 4-char printable string (buf >= 5 bytes). */
void gs_fourcc_to_str(uint32_t fourcc, char buf[5]);

#endif /* GS_RV1106_V4L2_HDMI_H */
