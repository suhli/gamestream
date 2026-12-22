/* SPDX-License-Identifier: MIT OR Apache-2.0 */
#ifndef GS_RV1106_RKMPI_VENC_H
#define GS_RV1106_RKMPI_VENC_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#include "capture_config.h"

#define GS_MB_MAX_POOL_BLOCKS 12u

typedef enum gs_dmabuf_owner {
    GS_BUF_FREE = 0,
    GS_BUF_QUEUED_V4L2,
    GS_BUF_IN_VENC
} gs_dmabuf_owner_t;

typedef struct gs_dmabuf_slot {
    void             *mb_blk;      /* MB_BLK handle */
    int               dmabuf_fd;
    uint32_t          size;
    gs_dmabuf_owner_t owner;
    uint64_t          submit_us;
} gs_dmabuf_slot_t;

typedef struct gs_encoded_frame {
    uint8_t  *data;                /* Reusable owned Annex-B buffer */
    size_t    len;
    size_t    cap;
    uint32_t  seq;
    uint64_t  pts_us;
    uint32_t  capture_us;          /* Per-PTS DQBUF -> SendFrame return (incl. RGA if scaled) */
    uint32_t  encode_us;           /* Per-PTS host-observed SendFrame return -> GetStream return */
    uint32_t  local_pipe_us;       /* Per-PTS DQBUF -> Annex-B ready (non-overlapping total) */
    bool      timing_valid;        /* True only if PTS matched submission ring (no false zeroes) */
    bool      is_keyframe;
    bool      has_param_sets;
    bool      hw_scaled;
} gs_encoded_frame_t;

typedef struct gs_rkmpi_ctx gs_rkmpi_ctx_t;

/* Global RKMPI SYS init/exit (must be called once per process). */
int  gs_rkmpi_sys_init(void);
void gs_rkmpi_sys_exit(void);

/* Create/destroy RKMPI encoder & DMA-BUF pool context. */
gs_rkmpi_ctx_t *gs_rkmpi_create(void);
void            gs_rkmpi_destroy(gs_rkmpi_ctx_t *ctx);

/* Allocate DMA-BUF MB Pool for V4L2 capture (v4l2_bufs + spare in-flight blocks). */
int  gs_rkmpi_pool_init(gs_rkmpi_ctx_t *ctx, uint32_t block_size, uint32_t v4l2_buf_count);
void gs_rkmpi_pool_destroy(gs_rkmpi_ctx_t *ctx);

/* Acquire a free DMA-BUF block for initial V4L2 queueing. Returns pool index or negative errno. */
int  gs_rkmpi_acquire_for_v4l2(gs_rkmpi_ctx_t *ctx, uint32_t v4l2_index, int *out_fd, uint32_t *out_size);

/* Look up the authoritative DMA-BUF fd and size currently mapped to v4l2_index. */
int  gs_rkmpi_get_v4l2_slot(const gs_rkmpi_ctx_t *ctx, uint32_t v4l2_index, int *out_fd, uint32_t *out_size);

/* Start VENC channel with distinct source (HDMI) and target (client) FPS. */
int  gs_rkmpi_venc_start(gs_rkmpi_ctx_t *ctx,
                         uint32_t in_width, uint32_t in_height, uint32_t in_stride_bytes,
                         uint32_t out_width, uint32_t out_height,
                         uint32_t src_fps, uint32_t dst_fps,
                         uint8_t codec, uint8_t rc_mode,
                         uint32_t bitrate_kbps, uint32_t max_bitrate_kbps,
                         uint32_t gop, uint32_t stream_buf_cnt,
                         uint32_t venc_channel, bool low_latency, bool allow_hw_scale);

void gs_rkmpi_venc_stop(gs_rkmpi_ctx_t *ctx);

/* Submit dequeued V4L2 buffer to VENC and select a strictly-free (refcnt == 1) replacement block.
 * Returns:
 *   0       : submitted and replacement block returned in out_requeue_fd
 *  -EAGAIN  : VENC rejected submission; original block returned in out_requeue_fd for safe requeue
 *  -EBUSY   : submitted (or scale pool busy) but no replacement available -> caller must rebuild
 *  -EIO     : fatal error or invalid DMA-BUF refcount (<= 0) -> caller must rebuild */
int  gs_rkmpi_submit_and_rotate(gs_rkmpi_ctx_t *ctx,
                                uint32_t v4l2_index, uint32_t bytesused,
                                uint64_t dqbuf_us, uint32_t frame_num,
                                int timeout_ms,
                                int *out_requeue_fd, uint32_t *out_requeue_size);

/* Poll/fetch one encoded Annex-B frame from VENC (releases VENC stream buffer immediately).
 * Returns: 1=frame ready in out_frame, 0=timeout/empty, -1=error. */
int  gs_rkmpi_get_encoded_frame(gs_rkmpi_ctx_t *ctx, int timeout_ms, gs_encoded_frame_t *out_frame);

/* Request an immediate IDR keyframe from VENC. */
int  gs_rkmpi_request_idr(gs_rkmpi_ctx_t *ctx, bool instant);

/* Dynamically update target bitrate without restarting pipeline (where supported). */
int  gs_rkmpi_set_bitrate(gs_rkmpi_ctx_t *ctx, uint32_t bitrate_kbps, uint32_t max_bitrate_kbps);

/* Query active encoded output dimensions, output FPS, and whether RGA hardware scaling is active. */
void gs_rkmpi_get_output_info(const gs_rkmpi_ctx_t *ctx, uint32_t *out_w, uint32_t *out_h,
                              uint32_t *out_fps, bool *out_hw_scaled);

/* Probe RKMPI MB Pool + VENC channel creation capability (for --probe). */
int  gs_rkmpi_probe_capabilities(uint32_t width, uint32_t height, uint8_t codec,
                                 bool *dmabuf_ok, bool *venc_ok);

void gs_encoded_frame_free(gs_encoded_frame_t *frame);

#endif /* GS_RV1106_RKMPI_VENC_H */
