/* SPDX-License-Identifier: MIT OR Apache-2.0 */
#define _POSIX_C_SOURCE 200809L

#include "v4l2_hdmi.h"
#include "capture_config.h"
#include "ipc_proto.h"

#include <errno.h>
#include <fcntl.h>
#include <linux/videodev2.h>
#include <poll.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <unistd.h>

static int xioctl(int fd, unsigned long req, void *arg) {
    int r;
    do {
        r = ioctl(fd, req, arg);
    } while (r == -1 && errno == EINTR);
    return r;
}

void gs_fourcc_to_str(uint32_t fourcc, char buf[5]) {
    buf[0] = (char)(fourcc & 0xFFu);
    buf[1] = (char)((fourcc >> 8) & 0xFFu);
    buf[2] = (char)((fourcc >> 16) & 0xFFu);
    buf[3] = (char)((fourcc >> 24) & 0xFFu);
    buf[4] = '\0';
}

void gs_v4l2_init(gs_v4l2_ctx_t *ctx) {
    memset(ctx, 0, sizeof(*ctx));
    ctx->video_fd = -1;
    ctx->subdev_fd = -1;
}

int gs_v4l2_open_subdev(gs_v4l2_ctx_t *ctx, const char *subdev_path, bool subscribe_events) {
    gs_v4l2_close_subdev(ctx);
    if (!subdev_path || subdev_path[0] == '\0') {
        errno = EINVAL;
        return -1;
    }

    int fd = open(subdev_path, O_RDWR | O_NONBLOCK | O_CLOEXEC);
    if (fd < 0) {
        return -1;
    }
    ctx->subdev_fd = fd;
    ctx->event_subscribed = false;

    if (subscribe_events) {
        struct v4l2_event_subscription sub;
        memset(&sub, 0, sizeof(sub));
        sub.type = V4L2_EVENT_SOURCE_CHANGE;
        if (xioctl(fd, VIDIOC_SUBSCRIBE_EVENT, &sub) == 0) {
            ctx->event_subscribed = true;
        }
    }
    return 0;
}

void gs_v4l2_close_subdev(gs_v4l2_ctx_t *ctx) {
    if (ctx->subdev_fd >= 0) {
        if (ctx->event_subscribed) {
            struct v4l2_event_subscription sub;
            memset(&sub, 0, sizeof(sub));
            sub.type = V4L2_EVENT_SOURCE_CHANGE;
            (void)xioctl(ctx->subdev_fd, VIDIOC_UNSUBSCRIBE_EVENT, &sub);
            ctx->event_subscribed = false;
        }
        close(ctx->subdev_fd);
        ctx->subdev_fd = -1;
    }
}

int gs_hdmi_check_debugfs(const char *status_file) {
    if (!status_file || status_file[0] == '\0') {
        return -1;
    }
    if (access(status_file, R_OK) != 0) {
        return -1;
    }
    FILE *fp = fopen(status_file, "r");
    if (!fp) {
        return -1;
    }
    char line[256];
    int result = -1;
    while (fgets(line, sizeof(line), fp)) {
        if (strncmp(line, "status:", 7) == 0) {
            char val[64] = {0};
            if (sscanf(line + 7, "%63s", val) == 1) {
                if (strcmp(val, "plugin") == 0 || strcmp(val, "connected") == 0) {
                    result = 1;
                } else if (strcmp(val, "plugout") == 0 || strcmp(val, "disconnected") == 0 ||
                           strcmp(val, "none") == 0 || strcmp(val, "unplugged") == 0) {
                    result = 0;
                } else {
                    /* Unrecognized format: defer to VIDIOC_QUERY_DV_TIMINGS */
                    result = -1;
                }
            }
            break;
        }
    }
    fclose(fp);
    return result;
}

int gs_hdmi_query_timing(gs_v4l2_ctx_t *ctx, const char *status_file, gs_hdmi_timing_t *out) {
    memset(out, 0, sizeof(*out));
    out->reason = GS_SIG_REASON_NO_SIGNAL;

    int dbg = gs_hdmi_check_debugfs(status_file);
    if (dbg >= 0) {
        out->debugfs_present = true;
        out->debugfs_plugin = (dbg == 1);
        if (dbg == 0) {
            out->locked = false;
            out->reason = GS_SIG_REASON_NO_SIGNAL;
            return 0;
        }
    }

    if (ctx->subdev_fd < 0) {
        errno = EBADF;
        return -1;
    }

    struct v4l2_dv_timings tim;
    memset(&tim, 0, sizeof(tim));
    if (xioctl(ctx->subdev_fd, VIDIOC_QUERY_DV_TIMINGS, &tim) != 0) {
        int err = errno;
        out->locked = false;
        if (err == ENOLINK) {
            out->reason = GS_SIG_REASON_NO_SIGNAL;
            return 0;
        }
        if (err == ENOLCK) {
            out->reason = GS_SIG_REASON_NO_LOCK;
            return 0;
        }
        if (err == ERANGE) {
            out->reason = GS_SIG_REASON_OUT_OF_RANGE;
            return 0;
        }
        errno = err;
        return -1;
    }

    if (tim.type != V4L2_DV_BT_656_1120 || tim.bt.width == 0u || tim.bt.height == 0u) {
        out->locked = false;
        out->reason = GS_SIG_REASON_NO_SIGNAL;
        return 0;
    }

    uint64_t htotal = (uint64_t)tim.bt.width + tim.bt.hfrontporch + tim.bt.hsync + tim.bt.hbackporch;
    uint64_t vtotal = (uint64_t)tim.bt.height + tim.bt.vfrontporch + tim.bt.vsync + tim.bt.vbackporch;
    if (tim.bt.interlaced) {
        vtotal += (uint64_t)tim.bt.il_vfrontporch + tim.bt.il_vsync + tim.bt.il_vbackporch;
    }

    uint32_t fps_milli = 60000u;
    if (htotal > 0u && vtotal > 0u && tim.bt.pixelclock > 0u) {
        double fps = (double)tim.bt.pixelclock / ((double)htotal * (double)vtotal);
        if (fps < 1.0 || fps > 240.0) {
            out->locked = false;
            out->reason = GS_SIG_REASON_OUT_OF_RANGE;
            return 0;
        }
        fps_milli = (uint32_t)(fps * 1000.0 + 0.5);
    }

    out->locked = true;
    out->reason = GS_SIG_REASON_OK;
    out->width = tim.bt.width;
    out->height = tim.bt.height;
    out->fps_milli = fps_milli;
    out->pixelclock = tim.bt.pixelclock;
    out->interlaced = (tim.bt.interlaced != 0);
    return 0;
}

int gs_hdmi_wait_source_change(gs_v4l2_ctx_t *ctx, int wakeup_fd, int timeout_ms) {
    if (ctx->subdev_fd < 0) {
        return -1;
    }

    struct pollfd pfds[2];
    nfds_t nfds = 1;
    pfds[0].fd = ctx->subdev_fd;
    pfds[0].events = POLLPRI;
    pfds[0].revents = 0;
    if (wakeup_fd >= 0) {
        pfds[1].fd = wakeup_fd;
        pfds[1].events = POLLIN;
        pfds[1].revents = 0;
        nfds = 2;
    }

    int pr;
    do {
        pr = poll(pfds, nfds, timeout_ms);
    } while (pr < 0 && errno == EINTR);

    if (pr < 0) {
        return -1;
    }
    if (pr == 0) {
        return 0;
    }
    if (nfds == 2 && (pfds[1].revents & POLLIN)) {
        return 0;
    }
    if (pfds[0].revents & POLLPRI) {
        struct v4l2_event ev;
        memset(&ev, 0, sizeof(ev));
        if (xioctl(ctx->subdev_fd, VIDIOC_DQEVENT, &ev) == 0) {
            if (ev.type == V4L2_EVENT_SOURCE_CHANGE) {
                return 1;
            }
            return 0;
        }
        if (errno == EAGAIN) {
            return 0;
        }
        return -1;
    }
    return 0;
}

int gs_v4l2_open_video(gs_v4l2_ctx_t *ctx, const char *video_path) {
    gs_v4l2_close_video(ctx);
    if (!video_path || video_path[0] == '\0') {
        errno = EINVAL;
        return -1;
    }

    int fd = open(video_path, O_RDWR | O_NONBLOCK | O_CLOEXEC);
    if (fd < 0) {
        return -1;
    }

    struct v4l2_capability cap;
    memset(&cap, 0, sizeof(cap));
    if (xioctl(fd, VIDIOC_QUERYCAP, &cap) != 0) {
        int err = errno;
        close(fd);
        errno = err;
        return -1;
    }

    uint32_t eff_caps = (cap.capabilities & V4L2_CAP_DEVICE_CAPS)
        ? cap.device_caps
        : cap.capabilities;

    memset(&ctx->caps, 0, sizeof(ctx->caps));
    snprintf(ctx->caps.driver, sizeof(ctx->caps.driver), "%s", (const char *)cap.driver);
    snprintf(ctx->caps.card, sizeof(ctx->caps.card), "%s", (const char *)cap.card);
    snprintf(ctx->caps.bus_info, sizeof(ctx->caps.bus_info), "%s", (const char *)cap.bus_info);
    ctx->caps.version = cap.version;
    ctx->caps.capabilities = cap.capabilities;
    ctx->caps.device_caps = eff_caps;
    ctx->caps.has_mplane_capture = (eff_caps & V4L2_CAP_VIDEO_CAPTURE_MPLANE) != 0;
    ctx->caps.has_streaming = (eff_caps & V4L2_CAP_STREAMING) != 0;

    /* Enumerate supported formats to verify YUYV availability */
    ctx->caps.supports_yuyv = false;
    for (uint32_t idx = 0; idx < 64u; idx++) {
        struct v4l2_fmtdesc fdesc;
        memset(&fdesc, 0, sizeof(fdesc));
        fdesc.index = idx;
        fdesc.type = V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE;
        if (xioctl(fd, VIDIOC_ENUM_FMT, &fdesc) != 0) {
            break;
        }
        if (fdesc.pixelformat == V4L2_PIX_FMT_YUYV) {
            ctx->caps.supports_yuyv = true;
            break;
        }
    }

    if (!ctx->caps.has_mplane_capture || !ctx->caps.has_streaming) {
        close(fd);
        errno = ENOTSUP;
        return -1;
    }

    ctx->video_fd = fd;
    ctx->streaming = false;
    return 0;
}

void gs_v4l2_close_video(gs_v4l2_ctx_t *ctx) {
    if (ctx->video_fd >= 0) {
        if (ctx->streaming) {
            (void)gs_v4l2_streamoff(ctx);
        }
        /* Release buffer slots cleanly */
        struct v4l2_requestbuffers req;
        memset(&req, 0, sizeof(req));
        req.count = 0;
        req.type = V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE;
        req.memory = V4L2_MEMORY_DMABUF;
        (void)xioctl(ctx->video_fd, VIDIOC_REQBUFS, &req);

        close(ctx->video_fd);
        ctx->video_fd = -1;
    }
    ctx->streaming = false;
}

int gs_v4l2_setup_dmabuf(gs_v4l2_ctx_t *ctx, uint32_t width, uint32_t height, uint32_t req_buf_count) {
    if (ctx->video_fd < 0) {
        errno = EBADF;
        return -1;
    }

    struct v4l2_format fmt;
    memset(&fmt, 0, sizeof(fmt));
    fmt.type = V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE;
    fmt.fmt.pix_mp.width = width;
    fmt.fmt.pix_mp.height = height;
    fmt.fmt.pix_mp.pixelformat = V4L2_PIX_FMT_YUYV;
    fmt.fmt.pix_mp.field = V4L2_FIELD_ANY;

    if (xioctl(ctx->video_fd, VIDIOC_S_FMT, &fmt) != 0) {
        return -1;
    }

    if (fmt.fmt.pix_mp.pixelformat != V4L2_PIX_FMT_YUYV) {
        errno = EINVAL;
        return -1;
    }

    uint8_t nplanes = fmt.fmt.pix_mp.num_planes;
    /* Packed YUYV requires strictly 1 plane as reported by the driver; do not rewrite 0 to 1. */
    if (nplanes != 1u) {
        errno = ENOTSUP;
        return -1;
    }

    if (fmt.fmt.pix_mp.width == 0u || fmt.fmt.pix_mp.height == 0u ||
        fmt.fmt.pix_mp.width > 4096u || fmt.fmt.pix_mp.height > 2160u) {
        errno = EINVAL;
        return -1;
    }

    memset(&ctx->fmt, 0, sizeof(ctx->fmt));
    ctx->fmt.width = fmt.fmt.pix_mp.width;
    ctx->fmt.height = fmt.fmt.pix_mp.height;
    ctx->fmt.pixelformat = fmt.fmt.pix_mp.pixelformat;
    ctx->fmt.num_planes = nplanes;
    ctx->fmt.bytesperline[0] = fmt.fmt.pix_mp.plane_fmt[0].bytesperline;
    ctx->fmt.sizeimage[0] = fmt.fmt.pix_mp.plane_fmt[0].sizeimage;

    uint64_t min_stride = (uint64_t)ctx->fmt.width * 2u;
    if (ctx->fmt.bytesperline[0] == 0u) {
        ctx->fmt.bytesperline[0] = (uint32_t)min_stride;
    } else if ((uint64_t)ctx->fmt.bytesperline[0] < min_stride) {
        errno = EINVAL;
        return -1;
    }
    uint64_t min_size = (uint64_t)ctx->fmt.bytesperline[0] * (uint64_t)ctx->fmt.height;
    if (min_size > (64ULL * 1024ULL * 1024ULL)) {
        errno = EINVAL;
        return -1;
    }
    if (ctx->fmt.sizeimage[0] < (uint32_t)min_size) {
        ctx->fmt.sizeimage[0] = (uint32_t)min_size;
    }

    struct v4l2_requestbuffers req;
    memset(&req, 0, sizeof(req));
    req.count = req_buf_count;
    req.type = V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE;
    req.memory = V4L2_MEMORY_DMABUF;

    if (xioctl(ctx->video_fd, VIDIOC_REQBUFS, &req) != 0) {
        return -1;
    }
    if (req.count < 2u || req.count > GS_MAX_CAPTURE_BUFFERS) {
        errno = ENOBUFS;
        return -1;
    }
    ctx->caps.supports_dmabuf = true;
    ctx->fmt.actual_buf_count = req.count;

    /* Query each buffer via VIDIOC_QUERYBUF to adopt real plane lengths reported by driver */
    for (uint32_t i = 0; i < req.count; i++) {
        struct v4l2_plane planes[GS_V4L2_MAX_PLANES];
        struct v4l2_buffer buf;
        memset(planes, 0, sizeof(planes));
        memset(&buf, 0, sizeof(buf));
        buf.type = V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE;
        buf.memory = V4L2_MEMORY_DMABUF;
        buf.index = i;
        buf.m.planes = planes;
        buf.length = ctx->fmt.num_planes;

        if (xioctl(ctx->video_fd, VIDIOC_QUERYBUF, &buf) != 0) {
            return -1;
        }
        for (uint8_t p = 0; p < ctx->fmt.num_planes; p++) {
            if (planes[p].length > ctx->fmt.sizeimage[p]) {
                ctx->fmt.sizeimage[p] = planes[p].length;
            }
        }
    }

    return 0;
}

int gs_v4l2_qbuf_dmabuf(gs_v4l2_ctx_t *ctx, uint32_t index, int dmabuf_fd, uint32_t plane_len) {
    if (ctx->video_fd < 0 || dmabuf_fd < 0) {
        errno = EINVAL;
        return -1;
    }
    struct v4l2_plane plane;
    struct v4l2_buffer buf;
    memset(&plane, 0, sizeof(plane));
    memset(&buf, 0, sizeof(buf));

    plane.m.fd = dmabuf_fd;
    plane.length = plane_len;

    buf.type = V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE;
    buf.memory = V4L2_MEMORY_DMABUF;
    buf.index = index;
    buf.m.planes = &plane;
    buf.length = 1u;

    return xioctl(ctx->video_fd, VIDIOC_QBUF, &buf);
}

int gs_v4l2_streamon(gs_v4l2_ctx_t *ctx) {
    if (ctx->video_fd < 0) {
        errno = EBADF;
        return -1;
    }
    enum v4l2_buf_type type = V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE;
    if (xioctl(ctx->video_fd, VIDIOC_STREAMON, &type) != 0) {
        return -1;
    }
    ctx->streaming = true;
    return 0;
}

int gs_v4l2_streamoff(gs_v4l2_ctx_t *ctx) {
    if (ctx->video_fd < 0) {
        return 0;
    }
    enum v4l2_buf_type type = V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE;
    int r = xioctl(ctx->video_fd, VIDIOC_STREAMOFF, &type);
    ctx->streaming = false;
    return r;
}

int gs_v4l2_dqbuf_nonblock(gs_v4l2_ctx_t *ctx,
                           uint32_t *out_index, int *out_fd, uint32_t *out_bytesused,
                           uint64_t *out_timestamp_us) {
    if (ctx->video_fd < 0) {
        return -1;
    }

    struct v4l2_plane plane;
    struct v4l2_buffer buf;
    memset(&plane, 0, sizeof(plane));
    memset(&buf, 0, sizeof(buf));
    buf.type = V4L2_BUF_TYPE_VIDEO_CAPTURE_MPLANE;
    buf.memory = V4L2_MEMORY_DMABUF;
    buf.m.planes = &plane;
    buf.length = 1u;

    if (xioctl(ctx->video_fd, VIDIOC_DQBUF, &buf) != 0) {
        if (errno == EAGAIN) {
            return 0;
        }
        return -1;
    }

    if (out_index) *out_index = buf.index;
    if (out_fd) *out_fd = plane.m.fd;
    if (out_bytesused) *out_bytesused = plane.bytesused;
    if (out_timestamp_us) {
        if (buf.timestamp.tv_sec > 0 || buf.timestamp.tv_usec > 0) {
            *out_timestamp_us = (uint64_t)buf.timestamp.tv_sec * 1000000u + (uint64_t)buf.timestamp.tv_usec;
        } else {
            *out_timestamp_us = gs_monotonic_us();
        }
    }

    /* Validate dequeued buffer integrity: return 2 on driver-flagged error, non-zero data_offset,
     * or truncated payload so the caller requeues using its authoritative index->MB mapping and
     * triggers an immediate pipeline rebuild if QBUF fails (never losing a V4L2 slot). */
    uint32_t min_bytes = ctx->fmt.bytesperline[0] * ctx->fmt.height;
    if ((buf.flags & V4L2_BUF_FLAG_ERROR) != 0u ||
        plane.data_offset != 0u ||
        plane.bytesused < min_bytes) {
        return 2;
    }
    return 1;
}

int gs_v4l2_dqbuf_wait(gs_v4l2_ctx_t *ctx, int wakeup_fd, int timeout_ms,
                       uint32_t *out_index, int *out_fd, uint32_t *out_bytesused,
                       uint64_t *out_timestamp_us) {
    if (ctx->video_fd < 0) {
        return -1;
    }

    struct pollfd pfds[2];
    nfds_t nfds = 1;
    pfds[0].fd = ctx->video_fd;
    pfds[0].events = POLLIN;
    pfds[0].revents = 0;
    if (wakeup_fd >= 0) {
        pfds[1].fd = wakeup_fd;
        pfds[1].events = POLLIN;
        pfds[1].revents = 0;
        nfds = 2;
    }

    int pr;
    do {
        pr = poll(pfds, nfds, timeout_ms);
    } while (pr < 0 && errno == EINTR);

    if (pr < 0) {
        return -1;
    }
    if (pr == 0) {
        return 0;
    }
    if (nfds == 2 && (pfds[1].revents & POLLIN)) {
        return 0;
    }
    if (pfds[0].revents & (POLLERR | POLLNVAL)) {
        return -1;
    }

    return gs_v4l2_dqbuf_nonblock(ctx, out_index, out_fd, out_bytesused, out_timestamp_us);
}
