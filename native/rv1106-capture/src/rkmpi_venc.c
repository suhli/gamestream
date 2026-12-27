/* SPDX-License-Identifier: MIT OR Apache-2.0 */
#define _POSIX_C_SOURCE 200809L

#include "rkmpi_venc.h"
#include "ipc_proto.h"

#include <errno.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#include "rk_common.h"
#include "rk_comm_mb.h"
#include "rk_comm_rc.h"
#include "rk_comm_venc.h"
#include "rk_comm_video.h"
#include "rk_errno.h"
#include "rk_mpi_mb.h"
#include "rk_mpi_mmz.h"
#include "rk_mpi_sys.h"
#include "rk_mpi_venc.h"
#include "rk_type.h"

#include "rga/im2d.h"
#include "rga/rga.h"

#define GS_ALIGN_UP(v, a)   (((v) + ((a) - 1u)) & ~((a) - 1u))
#define GS_VENC_MAX_PACKS   8u
#define GS_PARAM_SET_MAX    512u
#define GS_PTS_RING_CAP     32u
#define GS_MAX_DIM_W        4096u
#define GS_MAX_DIM_H        2160u
#define GS_MAX_MB_BLOCK_SZ  (64ULL * 1024ULL * 1024ULL)

typedef struct gs_pts_entry {
    uint64_t pts_us;
    uint64_t dqbuf_us;
    uint64_t send_done_us;
} gs_pts_entry_t;

struct gs_rkmpi_ctx {
    /* Capture DMA-BUF pool (V4L2 -> VENC zero-copy or V4L2 -> RGA) */
    MB_POOL           cap_pool;
    gs_dmabuf_slot_t  cap_slots[GS_MB_MAX_POOL_BLOCKS];
    uint32_t          cap_pool_cnt;
    int               v4l2_to_pool[GS_MAX_CAPTURE_BUFFERS];

    /* Optional RGA scaled NV12 DMA-BUF pool */
    bool              hw_scale_active;
    MB_POOL           scale_pool;
    gs_dmabuf_slot_t  scale_slots[GS_MB_MAX_POOL_BLOCKS];
    uint32_t          scale_pool_cnt;

    /* VENC channel state */
    bool              venc_active;
    VENC_CHN          venc_chn;
    uint8_t           codec;
    uint8_t           rc_mode;
    uint32_t          in_width;
    uint32_t          in_height;
    uint32_t          in_vir_width;
    uint32_t          in_vir_height;
    uint32_t          in_min_bytes;
    uint32_t          out_width;
    uint32_t          out_height;
    uint32_t          out_vir_width;
    uint32_t          out_vir_height;
    uint32_t          src_fps;
    uint32_t          dst_fps;
    uint32_t          bitrate_kbps;
    uint32_t          max_bitrate_kbps;
    uint32_t          gop;
    pthread_mutex_t   venc_lock;

    /* Per-PTS timing ring (non-overlapping dqbuf -> send_done -> get_stream) */
    gs_pts_entry_t    pts_ring[GS_PTS_RING_CAP];
    uint32_t          pts_head;
    pthread_mutex_t   pts_lock;

    /* Cached parameter sets (SPS/PPS/VPS) for IDR injection guarantee */
    uint8_t           vps[GS_PARAM_SET_MAX];
    size_t            vps_len;
    uint8_t           sps[GS_PARAM_SET_MAX];
    size_t            sps_len;
    uint8_t           pps[GS_PARAM_SET_MAX];
    size_t            pps_len;

    uint32_t          out_seq;
};

static MB_BLK get_mb_nonblocking_retry(MB_POOL pool, uint32_t size, int timeout_ms) {
    uint64_t deadline = gs_monotonic_us() + (uint64_t)(timeout_ms > 0 ? timeout_ms : 200) * 1000u;
    for (;;) {
        MB_BLK blk = RK_MPI_MB_GetMB(pool, (RK_U64)size, RK_FALSE);
        if (blk != MB_INVALID_HANDLE) {
            return blk;
        }
        if (gs_monotonic_us() >= deadline) {
            return MB_INVALID_HANDLE;
        }
        struct timespec ts = { .tv_sec = 0, .tv_nsec = 2000000L };
        (void)nanosleep(&ts, NULL);
    }
}

int gs_rkmpi_sys_init(void) {
    RK_S32 ret = RK_MPI_SYS_Init();
    return (ret == RK_SUCCESS) ? 0 : -1;
}

void gs_rkmpi_sys_exit(void) {
    (void)RK_MPI_SYS_Exit();
}

gs_rkmpi_ctx_t *gs_rkmpi_create(void) {
    gs_rkmpi_ctx_t *ctx = (gs_rkmpi_ctx_t *)calloc(1, sizeof(*ctx));
    if (!ctx) {
        return NULL;
    }
    ctx->cap_pool = MB_INVALID_POOLID;
    ctx->scale_pool = MB_INVALID_POOLID;
    for (uint32_t i = 0; i < GS_MAX_CAPTURE_BUFFERS; i++) {
        ctx->v4l2_to_pool[i] = -1;
    }
    for (uint32_t i = 0; i < GS_MB_MAX_POOL_BLOCKS; i++) {
        ctx->cap_slots[i].dmabuf_fd = -1;
        ctx->scale_slots[i].dmabuf_fd = -1;
    }
    pthread_mutex_init(&ctx->venc_lock, NULL);
    pthread_mutex_init(&ctx->pts_lock, NULL);
    return ctx;
}

static void destroy_scale_pool(gs_rkmpi_ctx_t *ctx) {
    for (uint32_t i = 0; i < ctx->scale_pool_cnt; i++) {
        if (ctx->scale_slots[i].mb_blk != MB_INVALID_HANDLE) {
            (void)RK_MPI_MB_ReleaseMB(ctx->scale_slots[i].mb_blk);
            ctx->scale_slots[i].mb_blk = MB_INVALID_HANDLE;
            ctx->scale_slots[i].dmabuf_fd = -1;
            ctx->scale_slots[i].owner = GS_BUF_FREE;
        }
    }
    ctx->scale_pool_cnt = 0;
    if (ctx->scale_pool != MB_INVALID_POOLID) {
        (void)RK_MPI_MB_DestroyPool(ctx->scale_pool);
        ctx->scale_pool = MB_INVALID_POOLID;
    }
    ctx->hw_scale_active = false;
}

void gs_rkmpi_pool_destroy(gs_rkmpi_ctx_t *ctx) {
    if (!ctx) {
        return;
    }
    for (uint32_t i = 0; i < GS_MAX_CAPTURE_BUFFERS; i++) {
        ctx->v4l2_to_pool[i] = -1;
    }
    for (uint32_t i = 0; i < ctx->cap_pool_cnt; i++) {
        if (ctx->cap_slots[i].mb_blk != MB_INVALID_HANDLE) {
            (void)RK_MPI_MB_ReleaseMB(ctx->cap_slots[i].mb_blk);
            ctx->cap_slots[i].mb_blk = MB_INVALID_HANDLE;
            ctx->cap_slots[i].dmabuf_fd = -1;
            ctx->cap_slots[i].owner = GS_BUF_FREE;
        }
    }
    ctx->cap_pool_cnt = 0;
    if (ctx->cap_pool != MB_INVALID_POOLID) {
        (void)RK_MPI_MB_DestroyPool(ctx->cap_pool);
        ctx->cap_pool = MB_INVALID_POOLID;
    }
}

void gs_rkmpi_destroy(gs_rkmpi_ctx_t *ctx) {
    if (!ctx) {
        return;
    }
    gs_rkmpi_venc_stop(ctx);
    gs_rkmpi_pool_destroy(ctx);
    pthread_mutex_destroy(&ctx->venc_lock);
    pthread_mutex_destroy(&ctx->pts_lock);
    free(ctx);
}

int gs_rkmpi_pool_init(gs_rkmpi_ctx_t *ctx, uint32_t block_size, uint32_t v4l2_buf_count) {
    if (!ctx || block_size == 0u || (uint64_t)block_size > GS_MAX_MB_BLOCK_SZ || v4l2_buf_count < 2u) {
        return -EINVAL;
    }
    gs_rkmpi_pool_destroy(ctx);

    uint32_t pool_cnt = v4l2_buf_count + 2u;
    if (pool_cnt > GS_MB_MAX_POOL_BLOCKS) {
        pool_cnt = GS_MB_MAX_POOL_BLOCKS;
    }

    MB_POOL_CONFIG_S cfg;
    memset(&cfg, 0, sizeof(cfg));
    cfg.u64MBSize = (RK_U64)block_size;
    cfg.u32MBCnt = pool_cnt;
    cfg.enAllocType = MB_ALLOC_TYPE_DMA;
    cfg.enRemapMode = MB_REMAP_MODE_NONE;
    cfg.bPreAlloc = RK_TRUE;

    MB_POOL pool = RK_MPI_MB_CreatePool(&cfg);
    if (pool == MB_INVALID_POOLID) {
        return -ENOMEM;
    }
    ctx->cap_pool = pool;

    for (uint32_t i = 0; i < pool_cnt; i++) {
        MB_BLK blk = get_mb_nonblocking_retry(pool, block_size, 250);
        if (blk == MB_INVALID_HANDLE) {
            ctx->cap_pool_cnt = i;
            gs_rkmpi_pool_destroy(ctx);
            return -ENOMEM;
        }
        RK_S32 fd = RK_MPI_MB_Handle2Fd(blk);
        if (fd < 0) {
            (void)RK_MPI_MB_ReleaseMB(blk);
            ctx->cap_pool_cnt = i;
            gs_rkmpi_pool_destroy(ctx);
            return -EIO;
        }
        ctx->cap_slots[i].mb_blk = blk;
        ctx->cap_slots[i].dmabuf_fd = (int)fd;
        ctx->cap_slots[i].size = block_size;
        ctx->cap_slots[i].owner = GS_BUF_FREE;
        ctx->cap_slots[i].submit_us = 0;
    }
    ctx->cap_pool_cnt = pool_cnt;
    return 0;
}

int gs_rkmpi_acquire_for_v4l2(gs_rkmpi_ctx_t *ctx, uint32_t v4l2_index, int *out_fd, uint32_t *out_size) {
    if (!ctx || v4l2_index >= GS_MAX_CAPTURE_BUFFERS) {
        return -EINVAL;
    }
    for (uint32_t i = 0; i < ctx->cap_pool_cnt; i++) {
        if (ctx->cap_slots[i].owner == GS_BUF_FREE) {
            ctx->cap_slots[i].owner = GS_BUF_QUEUED_V4L2;
            ctx->v4l2_to_pool[v4l2_index] = (int)i;
            if (out_fd) *out_fd = ctx->cap_slots[i].dmabuf_fd;
            if (out_size) *out_size = ctx->cap_slots[i].size;
            return (int)i;
        }
    }
    return -ENOBUFS;
}

static int init_scale_pool(gs_rkmpi_ctx_t *ctx, uint32_t out_vir_w, uint32_t out_vir_h) {
    destroy_scale_pool(ctx);

    uint64_t nv12_sz64 = ((uint64_t)out_vir_w * (uint64_t)out_vir_h * 3ULL) / 2ULL;
    if (nv12_sz64 == 0u || nv12_sz64 > GS_MAX_MB_BLOCK_SZ) {
        return -EINVAL;
    }
    uint32_t nv12_size = (uint32_t)nv12_sz64;
    uint32_t cnt = 3u;

    MB_POOL_CONFIG_S cfg;
    memset(&cfg, 0, sizeof(cfg));
    cfg.u64MBSize = (RK_U64)nv12_size;
    cfg.u32MBCnt = cnt;
    cfg.enAllocType = MB_ALLOC_TYPE_DMA;
    cfg.enRemapMode = MB_REMAP_MODE_NONE;
    cfg.bPreAlloc = RK_TRUE;

    MB_POOL pool = RK_MPI_MB_CreatePool(&cfg);
    if (pool == MB_INVALID_POOLID) {
        return -ENOMEM;
    }
    ctx->scale_pool = pool;

    for (uint32_t i = 0; i < cnt; i++) {
        MB_BLK blk = get_mb_nonblocking_retry(pool, nv12_size, 250);
        if (blk == MB_INVALID_HANDLE) {
            ctx->scale_pool_cnt = i;
            destroy_scale_pool(ctx);
            return -ENOMEM;
        }
        RK_S32 fd = RK_MPI_MB_Handle2Fd(blk);
        if (fd < 0) {
            (void)RK_MPI_MB_ReleaseMB(blk);
            ctx->scale_pool_cnt = i;
            destroy_scale_pool(ctx);
            return -EIO;
        }
        ctx->scale_slots[i].mb_blk = blk;
        ctx->scale_slots[i].dmabuf_fd = (int)fd;
        ctx->scale_slots[i].size = nv12_size;
        ctx->scale_slots[i].owner = GS_BUF_FREE;
        ctx->scale_slots[i].submit_us = 0;
    }
    ctx->scale_pool_cnt = cnt;
    ctx->hw_scale_active = true;
    return 0;
}

static void populate_venc_chn_attr(VENC_CHN_ATTR_S *attr,
                                   uint8_t codec, uint8_t rc_mode,
                                   uint32_t width, uint32_t height,
                                   uint32_t vir_w, uint32_t vir_h,
                                   PIXEL_FORMAT_E pix_fmt,
                                   uint32_t src_fps, uint32_t dst_fps,
                                   uint32_t bitrate_kbps, uint32_t max_bitrate_kbps,
                                   uint32_t gop, uint32_t stream_buf_cnt) {
    memset(attr, 0, sizeof(*attr));

    RK_CODEC_ID_E rk_codec = (codec == GS_CODEC_H265) ? RK_VIDEO_ID_HEVC : RK_VIDEO_ID_AVC;
    uint32_t eff_src_fps = (src_fps > 0u && src_fps <= 240u) ? src_fps : 60u;
    uint32_t eff_dst_fps = (dst_fps > 0u && dst_fps <= eff_src_fps) ? dst_fps : eff_src_fps;
    uint32_t eff_gop = gop > 0u ? gop : eff_dst_fps;
    uint32_t eff_br  = (bitrate_kbps >= 100u && bitrate_kbps <= 200000u)
        ? bitrate_kbps : GS_DEFAULT_BITRATE_KBPS;
    uint64_t default_max = ((uint64_t)eff_br * 5ULL) / 4ULL;
    if (default_max > 200000ULL) default_max = 200000ULL;
    uint32_t eff_max = (max_bitrate_kbps >= eff_br && max_bitrate_kbps <= 200000u)
        ? max_bitrate_kbps : (uint32_t)default_max;
    uint32_t eff_min = (eff_br > 500u) ? (eff_br / 2u) : 100u;

    attr->stVencAttr.enType          = rk_codec;
    attr->stVencAttr.enPixelFormat   = pix_fmt;
    attr->stVencAttr.enMirror        = MIRROR_NONE;
    attr->stVencAttr.u32MaxPicWidth  = width;
    attr->stVencAttr.u32MaxPicHeight = height;
    attr->stVencAttr.u32PicWidth     = width;
    attr->stVencAttr.u32PicHeight    = height;
    attr->stVencAttr.u32VirWidth     = vir_w;
    attr->stVencAttr.u32VirHeight    = vir_h;
    attr->stVencAttr.u32StreamBufCnt = stream_buf_cnt >= 2u ? stream_buf_cnt : 3u;
    attr->stVencAttr.bByFrame        = RK_TRUE;

    uint64_t buf_sz64 = ((uint64_t)width * (uint64_t)height * 3ULL) / 2ULL;
    if (buf_sz64 < 512ULL * 1024ULL) buf_sz64 = 512ULL * 1024ULL;
    if (buf_sz64 > 4ULL * 1024ULL * 1024ULL) buf_sz64 = 4ULL * 1024ULL * 1024ULL;
    attr->stVencAttr.u32BufSize = (uint32_t)buf_sz64;

    if (rk_codec == RK_VIDEO_ID_HEVC) {
        attr->stVencAttr.u32Profile = H265E_PROFILE_MAIN;
        if (rc_mode == GS_RC_CBR) {
            attr->stRcAttr.enRcMode = VENC_RC_MODE_H265CBR;
            attr->stRcAttr.stH265Cbr.u32Gop = eff_gop;
            attr->stRcAttr.stH265Cbr.u32SrcFrameRateNum = eff_src_fps;
            attr->stRcAttr.stH265Cbr.u32SrcFrameRateDen = 1;
            attr->stRcAttr.stH265Cbr.fr32DstFrameRateNum = eff_dst_fps;
            attr->stRcAttr.stH265Cbr.fr32DstFrameRateDen = 1;
            attr->stRcAttr.stH265Cbr.u32BitRate = eff_br;
            attr->stRcAttr.stH265Cbr.u32StatTime = 1;
        } else {
            attr->stRcAttr.enRcMode = VENC_RC_MODE_H265VBR;
            attr->stRcAttr.stH265Vbr.u32Gop = eff_gop;
            attr->stRcAttr.stH265Vbr.u32SrcFrameRateNum = eff_src_fps;
            attr->stRcAttr.stH265Vbr.u32SrcFrameRateDen = 1;
            attr->stRcAttr.stH265Vbr.fr32DstFrameRateNum = eff_dst_fps;
            attr->stRcAttr.stH265Vbr.fr32DstFrameRateDen = 1;
            attr->stRcAttr.stH265Vbr.u32BitRate = eff_br;
            attr->stRcAttr.stH265Vbr.u32MaxBitRate = eff_max;
            attr->stRcAttr.stH265Vbr.u32MinBitRate = eff_min;
            attr->stRcAttr.stH265Vbr.u32StatTime = 1;
        }
    } else {
        attr->stVencAttr.u32Profile = H264E_PROFILE_MAIN;
        if (rc_mode == GS_RC_CBR) {
            attr->stRcAttr.enRcMode = VENC_RC_MODE_H264CBR;
            attr->stRcAttr.stH264Cbr.u32Gop = eff_gop;
            attr->stRcAttr.stH264Cbr.u32SrcFrameRateNum = eff_src_fps;
            attr->stRcAttr.stH264Cbr.u32SrcFrameRateDen = 1;
            attr->stRcAttr.stH264Cbr.fr32DstFrameRateNum = eff_dst_fps;
            attr->stRcAttr.stH264Cbr.fr32DstFrameRateDen = 1;
            attr->stRcAttr.stH264Cbr.u32BitRate = eff_br;
            attr->stRcAttr.stH264Cbr.u32StatTime = 1;
        } else {
            attr->stRcAttr.enRcMode = VENC_RC_MODE_H264VBR;
            attr->stRcAttr.stH264Vbr.u32Gop = eff_gop;
            attr->stRcAttr.stH264Vbr.u32SrcFrameRateNum = eff_src_fps;
            attr->stRcAttr.stH264Vbr.u32SrcFrameRateDen = 1;
            attr->stRcAttr.stH264Vbr.fr32DstFrameRateNum = eff_dst_fps;
            attr->stRcAttr.stH264Vbr.fr32DstFrameRateDen = 1;
            attr->stRcAttr.stH264Vbr.u32BitRate = eff_br;
            attr->stRcAttr.stH264Vbr.u32MaxBitRate = eff_max;
            attr->stRcAttr.stH264Vbr.u32MinBitRate = eff_min;
            attr->stRcAttr.stH264Vbr.u32StatTime = 1;
        }
    }

    attr->stGopAttr.enGopMode = VENC_GOPMODE_NORMALP;
    attr->stGopAttr.u32MaxLtrCount = 0;
}

int gs_rkmpi_venc_start(gs_rkmpi_ctx_t *ctx,
                        uint32_t in_width, uint32_t in_height, uint32_t in_stride_bytes,
                        uint32_t out_width, uint32_t out_height,
                        uint32_t src_fps, uint32_t dst_fps,
                        uint8_t codec, uint8_t rc_mode,
                        uint32_t bitrate_kbps, uint32_t max_bitrate_kbps,
                        uint32_t gop, uint32_t stream_buf_cnt,
                        uint32_t venc_channel, bool low_latency, bool allow_hw_scale) {
    if (!ctx || in_width == 0u || in_height == 0u ||
        in_width > GS_MAX_DIM_W || in_height > GS_MAX_DIM_H) {
        return -EINVAL;
    }

    gs_rkmpi_venc_stop(ctx);

    uint32_t eff_out_w = (out_width > 0u) ? out_width : in_width;
    uint32_t eff_out_h = (out_height > 0u) ? out_height : in_height;
    if (eff_out_w > GS_MAX_DIM_W || eff_out_h > GS_MAX_DIM_H) {
        return -EINVAL;
    }
    bool need_scale = (eff_out_w != in_width || eff_out_h != in_height);

    if (need_scale && !allow_hw_scale) {
        eff_out_w = in_width;
        eff_out_h = in_height;
        need_scale = false;
    }

    uint32_t in_vir_w = (in_stride_bytes >= in_width * 2u) ? (in_stride_bytes / 2u) : GS_ALIGN_UP(in_width, 2u);
    uint32_t in_vir_h = GS_ALIGN_UP(in_height, 2u);
    uint32_t eff_src_fps = (src_fps > 0u && src_fps <= 240u) ? src_fps : 60u;
    uint32_t eff_dst_fps = (dst_fps > 0u && dst_fps <= eff_src_fps) ? dst_fps : eff_src_fps;

    uint32_t out_vir_w = need_scale ? GS_ALIGN_UP(eff_out_w, 16u) : in_vir_w;
    uint32_t out_vir_h = need_scale ? GS_ALIGN_UP(eff_out_h, 2u)  : in_vir_h;
    PIXEL_FORMAT_E enc_fmt = need_scale ? RK_FMT_YUV420SP : RK_FMT_YUV422_YUYV;

    if (need_scale) {
        int sret = init_scale_pool(ctx, out_vir_w, out_vir_h);
        if (sret != 0) {
            return sret;
        }
    }

    VENC_CHN_ATTR_S attr;
    populate_venc_chn_attr(&attr, codec, rc_mode,
                           eff_out_w, eff_out_h, out_vir_w, out_vir_h, enc_fmt,
                           eff_src_fps, eff_dst_fps, bitrate_kbps, max_bitrate_kbps,
                           gop, stream_buf_cnt);

    pthread_mutex_lock(&ctx->venc_lock);

    RK_S32 ret = RK_MPI_VENC_CreateChn((VENC_CHN)venc_channel, &attr);
    if (ret != RK_SUCCESS) {
        pthread_mutex_unlock(&ctx->venc_lock);
        destroy_scale_pool(ctx);
        return -EIO;
    }

    VENC_RC_PARAM_S rc_param;
    memset(&rc_param, 0, sizeof(rc_param));
    if (RK_MPI_VENC_GetRcParam((VENC_CHN)venc_channel, &rc_param) == RK_SUCCESS) {
        rc_param.s32FirstFrameStartQp = 26;
        if (codec == GS_CODEC_H265) {
            rc_param.stParamH265.u32MinQp = 16;
            rc_param.stParamH265.u32MaxQp = 46;
            rc_param.stParamH265.u32MinIQp = 16;
            rc_param.stParamH265.u32MaxIQp = 44;
            rc_param.stParamH265.s32MaxReEncodeTimes = low_latency ? 0 : 2;
        } else {
            rc_param.stParamH264.u32MinQp = 16;
            rc_param.stParamH264.u32MaxQp = 46;
            rc_param.stParamH264.u32MinIQp = 16;
            rc_param.stParamH264.u32MaxIQp = 44;
            rc_param.stParamH264.s32MaxReEncodeTimes = low_latency ? 0 : 2;
        }
        (void)RK_MPI_VENC_SetRcParam((VENC_CHN)venc_channel, &rc_param);
    }

    VENC_CHN_REF_BUF_SHARE_S share_attr;
    memset(&share_attr, 0, sizeof(share_attr));
    share_attr.bEnable = RK_TRUE;
    (void)RK_MPI_VENC_SetChnRefBufShareAttr((VENC_CHN)venc_channel, &share_attr);

    VENC_RECV_PIC_PARAM_S recv_param;
    memset(&recv_param, 0, sizeof(recv_param));
    recv_param.s32RecvPicNum = -1;
    ret = RK_MPI_VENC_StartRecvFrame((VENC_CHN)venc_channel, &recv_param);
    if (ret != RK_SUCCESS) {
        (void)RK_MPI_VENC_DestroyChn((VENC_CHN)venc_channel);
        pthread_mutex_unlock(&ctx->venc_lock);
        destroy_scale_pool(ctx);
        return -EIO;
    }

    ctx->venc_active      = true;
    ctx->venc_chn         = (VENC_CHN)venc_channel;
    ctx->codec            = codec;
    ctx->rc_mode          = rc_mode;
    ctx->in_width         = in_width;
    ctx->in_height        = in_height;
    ctx->in_vir_width     = in_vir_w;
    ctx->in_vir_height    = in_vir_h;
    ctx->in_min_bytes     = in_vir_w * 2u * in_height;
    ctx->out_width        = eff_out_w;
    ctx->out_height       = eff_out_h;
    ctx->out_vir_width    = out_vir_w;
    ctx->out_vir_height   = out_vir_h;
    ctx->src_fps          = eff_src_fps;
    ctx->dst_fps          = eff_dst_fps;
    ctx->bitrate_kbps     = bitrate_kbps;
    ctx->max_bitrate_kbps = max_bitrate_kbps;
    ctx->gop              = gop;
    ctx->vps_len          = 0;
    ctx->sps_len          = 0;
    ctx->pps_len          = 0;
    ctx->out_seq          = 0;

    pthread_mutex_unlock(&ctx->venc_lock);
    return 0;
}

void gs_rkmpi_venc_stop(gs_rkmpi_ctx_t *ctx) {
    if (!ctx) {
        return;
    }
    pthread_mutex_lock(&ctx->venc_lock);
    if (ctx->venc_active) {
        (void)RK_MPI_VENC_StopRecvFrame(ctx->venc_chn);
        (void)RK_MPI_VENC_DestroyChn(ctx->venc_chn);
        ctx->venc_active = false;
    }
    pthread_mutex_unlock(&ctx->venc_lock);
    destroy_scale_pool(ctx);
}

static uint32_t record_pts_begin(gs_rkmpi_ctx_t *ctx, uint64_t pts_us, uint64_t dqbuf_us) {
    pthread_mutex_lock(&ctx->pts_lock);
    uint32_t slot = ctx->pts_head;
    ctx->pts_ring[slot].pts_us = pts_us;
    ctx->pts_ring[slot].dqbuf_us = dqbuf_us;
    ctx->pts_ring[slot].send_done_us = 0u;
    ctx->pts_head = (slot + 1u) % GS_PTS_RING_CAP;
    pthread_mutex_unlock(&ctx->pts_lock);
    return slot;
}

static void record_pts_send_done(gs_rkmpi_ctx_t *ctx, uint32_t slot, uint64_t pts_us, uint64_t send_done_us) {
    pthread_mutex_lock(&ctx->pts_lock);
    if (slot < GS_PTS_RING_CAP && ctx->pts_ring[slot].pts_us == pts_us) {
        ctx->pts_ring[slot].send_done_us = send_done_us;
    }
    pthread_mutex_unlock(&ctx->pts_lock);
}

static bool lookup_pts_times(gs_rkmpi_ctx_t *ctx, uint64_t pts_us, gs_pts_entry_t *out) {
    bool found = false;
    pthread_mutex_lock(&ctx->pts_lock);
    for (uint32_t i = 0; i < GS_PTS_RING_CAP; i++) {
        if (ctx->pts_ring[i].pts_us == pts_us && pts_us != 0u) {
            *out = ctx->pts_ring[i];
            found = true;
            break;
        }
    }
    pthread_mutex_unlock(&ctx->pts_lock);
    return found;
}

int gs_rkmpi_get_v4l2_slot(const gs_rkmpi_ctx_t *ctx, uint32_t v4l2_index, int *out_fd, uint32_t *out_size) {
    if (!ctx || v4l2_index >= GS_MAX_CAPTURE_BUFFERS) {
        return -EINVAL;
    }
    int cap_idx = ctx->v4l2_to_pool[v4l2_index];
    if (cap_idx < 0 || (uint32_t)cap_idx >= ctx->cap_pool_cnt) {
        return -EINVAL;
    }
    if (out_fd) *out_fd = ctx->cap_slots[cap_idx].dmabuf_fd;
    if (out_size) *out_size = ctx->cap_slots[cap_idx].size;
    return 0;
}

/* Strictly require refcount == 1 (only our pool handle owns the block).
 * Negative or zero refcounts indicate an API error or invalid handle -> fail closed (-EIO). */
static int reap_idle_slots(gs_dmabuf_slot_t *slots, uint32_t count) {
    for (uint32_t i = 0; i < count; i++) {
        if (slots[i].owner == GS_BUF_IN_VENC && slots[i].mb_blk != MB_INVALID_HANDLE) {
            RK_S32 ref = RK_MPI_MB_InquireUserCnt(slots[i].mb_blk);
            if (ref <= 0) {
                return -EIO;
            }
            if (ref == 1) {
                slots[i].owner = GS_BUF_FREE;
            }
        }
    }
    return 0;
}

static int wait_for_free_slot(gs_dmabuf_slot_t *slots, uint32_t count, int timeout_ms) {
    uint64_t deadline = gs_monotonic_us() + (uint64_t)(timeout_ms > 0 ? timeout_ms : 50) * 1000u;
    for (;;) {
        int r = reap_idle_slots(slots, count);
        if (r < 0) {
            return r; /* Invalid refcount -> fail closed */
        }
        for (uint32_t i = 0; i < count; i++) {
            if (slots[i].owner == GS_BUF_FREE) {
                return (int)i;
            }
        }
        if (gs_monotonic_us() >= deadline) {
            return -EBUSY;
        }
        struct timespec ts = { .tv_sec = 0, .tv_nsec = 1000000L };
        (void)nanosleep(&ts, NULL);
    }
}

int gs_rkmpi_submit_and_rotate(gs_rkmpi_ctx_t *ctx,
                               uint32_t v4l2_index, uint32_t bytesused,
                               uint64_t dqbuf_us, uint32_t frame_num,
                               int timeout_ms,
                               int *out_requeue_fd, uint32_t *out_requeue_size) {
    if (!ctx || !ctx->venc_active || v4l2_index >= GS_MAX_CAPTURE_BUFFERS) {
        return -EINVAL;
    }

    int cap_idx = ctx->v4l2_to_pool[v4l2_index];
    if (cap_idx < 0 || (uint32_t)cap_idx >= ctx->cap_pool_cnt) {
        return -EINVAL;
    }
    gs_dmabuf_slot_t *cap_slot = &ctx->cap_slots[cap_idx];

    if (bytesused < ctx->in_min_bytes || bytesused > cap_slot->size) {
        /* Invalid/truncated capture payload: requeue same buffer without sending to VENC */
        if (out_requeue_fd) *out_requeue_fd = cap_slot->dmabuf_fd;
        if (out_requeue_size) *out_requeue_size = cap_slot->size;
        return -EAGAIN;
    }

    VIDEO_FRAME_INFO_S vframe;
    memset(&vframe, 0, sizeof(vframe));
    uint64_t pts_us = dqbuf_us;

    if (ctx->hw_scale_active) {
        int dst_idx = wait_for_free_slot(ctx->scale_slots, ctx->scale_pool_cnt, timeout_ms);
        if (dst_idx < 0) {
            if (out_requeue_fd) *out_requeue_fd = cap_slot->dmabuf_fd;
            if (out_requeue_size) *out_requeue_size = cap_slot->size;
            return (dst_idx == -EIO) ? -EIO : -EAGAIN;
        }
        gs_dmabuf_slot_t *dst_slot = &ctx->scale_slots[dst_idx];

        rga_buffer_t src_rga = wrapbuffer_fd_t(
            cap_slot->dmabuf_fd,
            (int)ctx->in_width, (int)ctx->in_height,
            (int)ctx->in_vir_width, (int)ctx->in_vir_height,
            RK_FORMAT_YUYV_422);
        rga_buffer_t dst_rga = wrapbuffer_fd_t(
            dst_slot->dmabuf_fd,
            (int)ctx->out_width, (int)ctx->out_height,
            (int)ctx->out_vir_width, (int)ctx->out_vir_height,
            RK_FORMAT_YCbCr_420_SP);

        IM_STATUS st = imresize_t(src_rga, dst_rga, 0.0, 0.0, INTER_LINEAR, 1);
        if (st != IM_STATUS_SUCCESS) {
            if (out_requeue_fd) *out_requeue_fd = cap_slot->dmabuf_fd;
            if (out_requeue_size) *out_requeue_size = cap_slot->size;
            return -EIO;
        }

        vframe.stVFrame.pMbBlk         = dst_slot->mb_blk;
        vframe.stVFrame.u32Width       = ctx->out_width;
        vframe.stVFrame.u32Height      = ctx->out_height;
        vframe.stVFrame.u32VirWidth    = ctx->out_vir_width;
        vframe.stVFrame.u32VirHeight   = ctx->out_vir_height;
        vframe.stVFrame.enPixelFormat  = RK_FMT_YUV420SP;
        vframe.stVFrame.enCompressMode = COMPRESS_MODE_NONE;
        vframe.stVFrame.u32TimeRef     = frame_num;
        vframe.stVFrame.u64PTS         = pts_us;

        /* Publish PTS entry BEFORE SendFrame so reader thread never races ahead of publication */
        uint32_t pts_slot = record_pts_begin(ctx, pts_us, dqbuf_us);

        pthread_mutex_lock(&ctx->venc_lock);
        RK_S32 ret = ctx->venc_active
            ? RK_MPI_VENC_SendFrame(ctx->venc_chn, &vframe, timeout_ms > 0 ? timeout_ms : 100)
            : RK_ERR_VENC_UNEXIST;
        pthread_mutex_unlock(&ctx->venc_lock);

        if (ret != RK_SUCCESS) {
            if (out_requeue_fd) *out_requeue_fd = cap_slot->dmabuf_fd;
            if (out_requeue_size) *out_requeue_size = cap_slot->size;
            return (ret == RK_ERR_VENC_BUF_FULL || ret == RK_ERR_VENC_BUSY) ? -EAGAIN : -EIO;
        }

        uint64_t send_done = gs_monotonic_us();
        record_pts_send_done(ctx, pts_slot, pts_us, send_done);
        dst_slot->owner = GS_BUF_IN_VENC;
        dst_slot->submit_us = send_done;

        if (out_requeue_fd) *out_requeue_fd = cap_slot->dmabuf_fd;
        if (out_requeue_size) *out_requeue_size = cap_slot->size;
        return 0;
    }

    /* Primary zero-copy path: V4L2 YUYV DMA-BUF -> VENC directly */
    vframe.stVFrame.pMbBlk         = cap_slot->mb_blk;
    vframe.stVFrame.u32Width       = ctx->out_width;
    vframe.stVFrame.u32Height      = ctx->out_height;
    vframe.stVFrame.u32VirWidth    = ctx->out_vir_width;
    vframe.stVFrame.u32VirHeight   = ctx->out_vir_height;
    vframe.stVFrame.enPixelFormat  = RK_FMT_YUV422_YUYV;
    vframe.stVFrame.enCompressMode = COMPRESS_MODE_NONE;
    vframe.stVFrame.u32TimeRef     = frame_num;
    vframe.stVFrame.u64PTS         = pts_us;

    uint32_t pts_slot = record_pts_begin(ctx, pts_us, dqbuf_us);

    pthread_mutex_lock(&ctx->venc_lock);
    RK_S32 ret = ctx->venc_active
        ? RK_MPI_VENC_SendFrame(ctx->venc_chn, &vframe, timeout_ms > 0 ? timeout_ms : 100)
        : RK_ERR_VENC_UNEXIST;
    pthread_mutex_unlock(&ctx->venc_lock);

    if (ret != RK_SUCCESS) {
        if (out_requeue_fd) *out_requeue_fd = cap_slot->dmabuf_fd;
        if (out_requeue_size) *out_requeue_size = cap_slot->size;
        return (ret == RK_ERR_VENC_BUF_FULL || ret == RK_ERR_VENC_BUSY) ? -EAGAIN : -EIO;
    }

    uint64_t send_done = gs_monotonic_us();
    record_pts_send_done(ctx, pts_slot, pts_us, send_done);
    cap_slot->owner = GS_BUF_IN_VENC;
    cap_slot->submit_us = send_done;

    /* Select a strictly-free block (refcnt == 1) to requeue to V4L2. */
    int next_idx = wait_for_free_slot(ctx->cap_slots, ctx->cap_pool_cnt, timeout_ms > 0 ? timeout_ms : 50);
    if (next_idx < 0) {
        return next_idx; /* -EBUSY or -EIO -> caller rebuilds cleanly without leaking V4L2 slot */
    }

    ctx->cap_slots[next_idx].owner = GS_BUF_QUEUED_V4L2;
    ctx->v4l2_to_pool[v4l2_index] = next_idx;
    if (out_requeue_fd) *out_requeue_fd = ctx->cap_slots[next_idx].dmabuf_fd;
    if (out_requeue_size) *out_requeue_size = ctx->cap_slots[next_idx].size;
    return 0;
}

static int ensure_frame_cap(gs_encoded_frame_t *f, size_t need) {
    if (need > GS_IPC_MAX_DATA_PAYLOAD) {
        return -ENOMEM;
    }
    if (f->cap >= need) {
        return 0;
    }
    size_t new_cap = f->cap ? f->cap : (256u * 1024u);
    while (new_cap < need) {
        if (new_cap >= GS_IPC_MAX_DATA_PAYLOAD / 2u) {
            new_cap = GS_IPC_MAX_DATA_PAYLOAD;
            break;
        }
        new_cap *= 2u;
    }
    if (new_cap < need) {
        return -ENOMEM;
    }
    uint8_t *p = (uint8_t *)realloc(f->data, new_cap);
    if (!p) {
        return -ENOMEM;
    }
    f->data = p;
    f->cap = new_cap;
    return 0;
}

static void scan_annexb_nals(gs_rkmpi_ctx_t *ctx, const uint8_t *buf, size_t len,
                             bool *is_idr, bool *has_vps, bool *has_sps, bool *has_pps) {
    *is_idr = false;
    *has_vps = false;
    *has_sps = false;
    *has_pps = false;

    size_t i = 0;
    while (i + 3u < len) {
        size_t sc_len = 0;
        if (buf[i] == 0u && buf[i + 1u] == 0u) {
            if (buf[i + 2u] == 1u) {
                sc_len = 3u;
            } else if (i + 3u < len && buf[i + 2u] == 0u && buf[i + 3u] == 1u) {
                sc_len = 4u;
            }
        }
        if (sc_len == 0u) {
            i++;
            continue;
        }
        size_t nal_start = i + sc_len;
        size_t j = nal_start;
        while (j + 2u < len) {
            if (buf[j] == 0u && buf[j + 1u] == 0u &&
                (buf[j + 2u] == 1u || (j + 3u < len && buf[j + 2u] == 0u && buf[j + 3u] == 1u))) {
                break;
            }
            j++;
        }
        size_t nal_end = (j + 2u < len) ? j : len;
        size_t nal_len = (nal_end > nal_start) ? (nal_end - nal_start) : 0u;

        if (nal_len > 0u) {
            uint8_t hdr = buf[nal_start];
            if (ctx->codec == GS_CODEC_H265) {
                uint8_t ntype = (uint8_t)((hdr >> 1) & 0x3Fu);
                if (ntype >= 16u && ntype <= 21u) {
                    *is_idr = true;
                } else if (ntype == 32u) {
                    *has_vps = true;
                    if (nal_len <= GS_PARAM_SET_MAX) {
                        memcpy(ctx->vps, buf + nal_start, nal_len);
                        ctx->vps_len = nal_len;
                    }
                } else if (ntype == 33u) {
                    *has_sps = true;
                    if (nal_len <= GS_PARAM_SET_MAX) {
                        memcpy(ctx->sps, buf + nal_start, nal_len);
                        ctx->sps_len = nal_len;
                    }
                } else if (ntype == 34u) {
                    *has_pps = true;
                    if (nal_len <= GS_PARAM_SET_MAX) {
                        memcpy(ctx->pps, buf + nal_start, nal_len);
                        ctx->pps_len = nal_len;
                    }
                }
            } else {
                uint8_t ntype = (uint8_t)(hdr & 0x1Fu);
                if (ntype == 5u) {
                    *is_idr = true;
                } else if (ntype == 7u) {
                    *has_sps = true;
                    if (nal_len <= GS_PARAM_SET_MAX) {
                        memcpy(ctx->sps, buf + nal_start, nal_len);
                        ctx->sps_len = nal_len;
                    }
                } else if (ntype == 8u) {
                    *has_pps = true;
                    if (nal_len <= GS_PARAM_SET_MAX) {
                        memcpy(ctx->pps, buf + nal_start, nal_len);
                        ctx->pps_len = nal_len;
                    }
                }
            }
        }
        i = nal_end;
    }
}

int gs_rkmpi_get_encoded_frame(gs_rkmpi_ctx_t *ctx, int timeout_ms, gs_encoded_frame_t *out_frame) {
    if (!ctx || !out_frame || !ctx->venc_active) {
        return -1;
    }

    VENC_PACK_S packs[GS_VENC_MAX_PACKS];
    VENC_STREAM_S stream;
    memset(packs, 0, sizeof(packs));
    memset(&stream, 0, sizeof(stream));
    stream.pstPack = packs;
    stream.u32PackCount = GS_VENC_MAX_PACKS;

    RK_S32 ret = RK_MPI_VENC_GetStream(ctx->venc_chn, &stream, timeout_ms);
    if (ret == RK_ERR_VENC_BUF_EMPTY) {
        return 0;
    }
    if (ret != RK_SUCCESS) {
        static int s_get_err_log = 0;
        if (s_get_err_log++ < 5) {
            fprintf(stderr, "stream-capture: RK_MPI_VENC_GetStream failed: ret=0x%x (%d)\n",
                    (unsigned)ret, (int)ret);
        }
        return -1;
    }

    uint64_t now_us = gs_monotonic_us();
    int copy_err = 0;
    size_t total_len = 0;

    if (stream.u32PackCount == 0u || stream.u32PackCount > GS_VENC_MAX_PACKS) {
        /* Reject malformed or truncated multi-pack stream as a whole */
        fprintf(stderr, "stream-capture: invalid pack count: %u\n", (unsigned)stream.u32PackCount);
        copy_err = -1;
    } else {
        for (uint32_t i = 0; i < stream.u32PackCount; i++) {
            const VENC_PACK_S *pk = &stream.pstPack[i];
            if (!pk->pMbBlk || pk->u32Len == 0u) {
                static int s_pk_err_log = 0;
                if (s_pk_err_log++ < 5) {
                    fprintf(stderr, "stream-capture: pack[%u] invalid handle/len: mb=%p len=%u offset=%u\n",
                            (unsigned)i, (void *)pk->pMbBlk, (unsigned)pk->u32Len, (unsigned)pk->u32Offset);
                }
                copy_err = -1;
                break;
            }
            RK_U64 mb_sz = RK_MPI_MB_GetSize(pk->pMbBlk);
            /* On Rockchip RV1106 RKMPI, RK_MPI_MB_Handle2VirAddr(pMbBlk) already points to the
             * frame payload start (u32Offset is informational ringbuf metadata), and
             * RK_MPI_MB_GetSize(pMbBlk) returns the frame slice size (>= u32Len). */
            if (mb_sz == 0u || (uint64_t)pk->u32Len > (uint64_t)mb_sz) {
                static int s_mb_err_log = 0;
                if (s_mb_err_log++ < 5) {
                    fprintf(stderr, "stream-capture: pack[%u] mb bounds check failed: mb_sz=%llu offset=%u len=%u\n",
                            (unsigned)i, (unsigned long long)mb_sz, (unsigned)pk->u32Offset, (unsigned)pk->u32Len);
                }
                copy_err = -1;
                break;
            }
            size_t part = (size_t)pk->u32Len;
            if (part > GS_IPC_MAX_DATA_PAYLOAD - total_len) {
                copy_err = -1;
                break;
            }
            total_len += part;
        }
    }

    size_t max_prefix = (4u + GS_PARAM_SET_MAX) * 3u;
    if (copy_err == 0 &&
        (total_len == 0u || total_len > GS_IPC_MAX_DATA_PAYLOAD - max_prefix ||
         ensure_frame_cap(out_frame, total_len + max_prefix) != 0)) {
        copy_err = -1;
    }

    if (copy_err == 0) {
        size_t pos = 0;
        for (uint32_t i = 0; i < stream.u32PackCount; i++) {
            const VENC_PACK_S *pk = &stream.pstPack[i];
            const uint8_t *base = (const uint8_t *)RK_MPI_MB_Handle2VirAddr(pk->pMbBlk);
            if (!base) {
                copy_err = -1;
                break;
            }
            uint32_t sz = pk->u32Len;
            memcpy(out_frame->data + pos, base, sz);
            pos += sz;
        }
        out_frame->len = pos;
    }

    uint64_t pts_us = (stream.u32PackCount > 0u && stream.u32PackCount <= GS_VENC_MAX_PACKS)
        ? (uint64_t)stream.pstPack[0].u64PTS : now_us;
    bool rk_is_idr = false;
    if (copy_err == 0 && stream.u32PackCount > 0u) {
        if (ctx->codec == GS_CODEC_H265) {
            H265E_NALU_TYPE_E nt = stream.pstPack[0].DataType.enH265EType;
            if (nt == H265E_NALU_IDRSLICE || nt == H265E_NALU_ISLICE || nt == H265E_NALU_VPS) {
                rk_is_idr = true;
            }
        } else {
            H264E_NALU_TYPE_E nt = stream.pstPack[0].DataType.enH264EType;
            if (nt == H264E_NALU_IDRSLICE || nt == H264E_NALU_ISLICE || nt == H264E_NALU_SPS) {
                rk_is_idr = true;
            }
        }
    }

    (void)RK_MPI_VENC_ReleaseStream(ctx->venc_chn, &stream);

    if (copy_err != 0 || out_frame->len == 0u) {
        return -1;
    }

    bool nal_idr = false, has_vps = false, has_sps = false, has_pps = false;
    scan_annexb_nals(ctx, out_frame->data, out_frame->len, &nal_idr, &has_vps, &has_sps, &has_pps);
    bool is_key = nal_idr || rk_is_idr;

    bool need_vps = (ctx->codec == GS_CODEC_H265) && is_key && !has_vps && ctx->vps_len > 0u;
    bool need_sps = is_key && !has_sps && ctx->sps_len > 0u;
    bool need_pps = is_key && !has_pps && ctx->pps_len > 0u;
    if (need_vps || need_sps || need_pps) {
        size_t prefix = (need_vps ? (4u + ctx->vps_len) : 0u)
                      + (need_sps ? (4u + ctx->sps_len) : 0u)
                      + (need_pps ? (4u + ctx->pps_len) : 0u);
        if (ensure_frame_cap(out_frame, out_frame->len + prefix) == 0) {
            memmove(out_frame->data + prefix, out_frame->data, out_frame->len);
            size_t p = 0;
            static const uint8_t sc[4] = {0, 0, 0, 1};
            if (need_vps) {
                memcpy(out_frame->data + p, sc, 4); p += 4;
                memcpy(out_frame->data + p, ctx->vps, ctx->vps_len); p += ctx->vps_len;
                has_vps = true;
            }
            if (need_sps) {
                memcpy(out_frame->data + p, sc, 4); p += 4;
                memcpy(out_frame->data + p, ctx->sps, ctx->sps_len); p += ctx->sps_len;
                has_sps = true;
            }
            if (need_pps) {
                memcpy(out_frame->data + p, sc, 4); p += 4;
                memcpy(out_frame->data + p, ctx->pps, ctx->pps_len); p += ctx->pps_len;
                has_pps = true;
            }
            out_frame->len += prefix;
        }
    }

    /* Non-overlapping per-PTS timing accounting (measured after Annex-B copy/scan/prefix). */
    uint64_t annexb_done_us = gs_monotonic_us();
    uint32_t cap_us = 0u, enc_us = 0u, pipe_us = 0u;
    bool timing_valid = false;
    gs_pts_entry_t pt;
    if (lookup_pts_times(ctx, pts_us, &pt)) {
        timing_valid = true;
        uint64_t effective_send = (pt.send_done_us >= pt.dqbuf_us && pt.send_done_us > 0u)
            ? pt.send_done_us : now_us;
        if (effective_send >= pt.dqbuf_us) {
            cap_us = (uint32_t)(effective_send - pt.dqbuf_us);
        }
        if (now_us >= effective_send) {
            enc_us = (uint32_t)(now_us - effective_send);
        }
        if (annexb_done_us >= pt.dqbuf_us) {
            pipe_us = (uint32_t)(annexb_done_us - pt.dqbuf_us);
        }
    }

    out_frame->seq            = ++ctx->out_seq;
    out_frame->pts_us         = pts_us;
    out_frame->capture_us     = cap_us;
    out_frame->encode_us      = enc_us;
    out_frame->local_pipe_us  = pipe_us;
    out_frame->timing_valid   = timing_valid;
    out_frame->is_keyframe    = is_key;
    out_frame->has_param_sets = (ctx->codec == GS_CODEC_H265)
        ? (has_vps && has_sps && has_pps)
        : (has_sps && has_pps);
    out_frame->hw_scaled      = ctx->hw_scale_active;

    return 1;
}

int gs_rkmpi_request_idr(gs_rkmpi_ctx_t *ctx, bool instant) {
    if (!ctx) {
        return -EINVAL;
    }
    pthread_mutex_lock(&ctx->venc_lock);
    if (!ctx->venc_active) {
        pthread_mutex_unlock(&ctx->venc_lock);
        return -EAGAIN;
    }
    RK_S32 ret = RK_MPI_VENC_RequestIDR(ctx->venc_chn, instant ? RK_TRUE : RK_FALSE);
    if (ret != RK_SUCCESS && instant) {
        /* Rockchip RV1106 Rockit VENC may reject bInstant=RK_TRUE; fall back to RK_FALSE. */
        ret = RK_MPI_VENC_RequestIDR(ctx->venc_chn, RK_FALSE);
    }
    pthread_mutex_unlock(&ctx->venc_lock);
    return (ret == RK_SUCCESS) ? 0 : -EIO;
}

int gs_rkmpi_set_bitrate(gs_rkmpi_ctx_t *ctx, uint32_t bitrate_kbps, uint32_t max_bitrate_kbps) {
    if (!ctx || bitrate_kbps < 100u || bitrate_kbps > 200000u) {
        return -EINVAL;
    }
    pthread_mutex_lock(&ctx->venc_lock);
    if (!ctx->venc_active) {
        ctx->bitrate_kbps = bitrate_kbps;
        ctx->max_bitrate_kbps = max_bitrate_kbps;
        pthread_mutex_unlock(&ctx->venc_lock);
        return 0;
    }

    VENC_CHN_ATTR_S attr;
    memset(&attr, 0, sizeof(attr));
    RK_S32 ret = RK_MPI_VENC_GetChnAttr(ctx->venc_chn, &attr);
    if (ret != RK_SUCCESS) {
        pthread_mutex_unlock(&ctx->venc_lock);
        return -EIO;
    }

    uint64_t def_max = ((uint64_t)bitrate_kbps * 5ULL) / 4ULL;
    if (def_max > 200000ULL) def_max = 200000ULL;
    uint32_t eff_max = (max_bitrate_kbps >= bitrate_kbps && max_bitrate_kbps <= 200000u)
        ? max_bitrate_kbps : (uint32_t)def_max;
    uint32_t eff_min = (bitrate_kbps > 500u) ? (bitrate_kbps / 2u) : 100u;

    switch (attr.stRcAttr.enRcMode) {
        case VENC_RC_MODE_H264CBR:
            attr.stRcAttr.stH264Cbr.u32BitRate = bitrate_kbps;
            break;
        case VENC_RC_MODE_H264VBR:
            attr.stRcAttr.stH264Vbr.u32BitRate = bitrate_kbps;
            attr.stRcAttr.stH264Vbr.u32MaxBitRate = eff_max;
            attr.stRcAttr.stH264Vbr.u32MinBitRate = eff_min;
            break;
        case VENC_RC_MODE_H265CBR:
            attr.stRcAttr.stH265Cbr.u32BitRate = bitrate_kbps;
            break;
        case VENC_RC_MODE_H265VBR:
            attr.stRcAttr.stH265Vbr.u32BitRate = bitrate_kbps;
            attr.stRcAttr.stH265Vbr.u32MaxBitRate = eff_max;
            attr.stRcAttr.stH265Vbr.u32MinBitRate = eff_min;
            break;
        default:
            pthread_mutex_unlock(&ctx->venc_lock);
            return -ENOTSUP;
    }

    ret = RK_MPI_VENC_SetChnAttr(ctx->venc_chn, &attr);
    if (ret == RK_SUCCESS) {
        ctx->bitrate_kbps = bitrate_kbps;
        ctx->max_bitrate_kbps = eff_max;
    }
    pthread_mutex_unlock(&ctx->venc_lock);
    return (ret == RK_SUCCESS) ? 0 : -EIO;
}

void gs_rkmpi_get_output_info(const gs_rkmpi_ctx_t *ctx, uint32_t *out_w, uint32_t *out_h,
                              uint32_t *out_fps, bool *out_hw_scaled) {
    if (!ctx) {
        return;
    }
    if (out_w) *out_w = ctx->out_width;
    if (out_h) *out_h = ctx->out_height;
    if (out_fps) *out_fps = ctx->dst_fps;
    if (out_hw_scaled) *out_hw_scaled = ctx->hw_scale_active;
}

int gs_rkmpi_probe_capabilities(uint32_t width, uint32_t height, uint8_t codec,
                                bool *dmabuf_ok, bool *venc_ok) {
    *dmabuf_ok = false;
    *venc_ok = false;

    uint32_t w = (width > 0u && width <= GS_MAX_DIM_W) ? width : 1280u;
    uint32_t h = (height > 0u && height <= GS_MAX_DIM_H) ? height : 720u;

    gs_rkmpi_ctx_t *ctx = gs_rkmpi_create();
    if (!ctx) {
        return -ENOMEM;
    }

    if (gs_rkmpi_pool_init(ctx, w * h * 2u, 2u) == 0) {
        *dmabuf_ok = true;
    }

    if (gs_rkmpi_venc_start(ctx, w, h, w * 2u, w, h, 60u, 60u, codec, GS_RC_CBR,
                            10000u, 15000u, 60u, 3u, 0u, true, false) == 0) {
        *venc_ok = true;
        gs_rkmpi_venc_stop(ctx);
    }

    gs_rkmpi_destroy(ctx);
    return (*dmabuf_ok && *venc_ok) ? 0 : -1;
}

void gs_encoded_frame_free(gs_encoded_frame_t *frame) {
    if (frame && frame->data) {
        free(frame->data);
        frame->data = NULL;
        frame->len = 0;
        frame->cap = 0;
    }
}
