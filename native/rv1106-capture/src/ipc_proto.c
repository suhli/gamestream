/* SPDX-License-Identifier: MIT OR Apache-2.0 */
#include "ipc_proto.h"

#include <string.h>

static void put_u16_le(uint8_t *p, uint16_t v) {
    p[0] = (uint8_t)(v & 0xFFu);
    p[1] = (uint8_t)((v >> 8) & 0xFFu);
}

static void put_u32_le(uint8_t *p, uint32_t v) {
    p[0] = (uint8_t)(v & 0xFFu);
    p[1] = (uint8_t)((v >> 8) & 0xFFu);
    p[2] = (uint8_t)((v >> 16) & 0xFFu);
    p[3] = (uint8_t)((v >> 24) & 0xFFu);
}

static void put_u64_le(uint8_t *p, uint64_t v) {
    put_u32_le(p, (uint32_t)(v & 0xFFFFFFFFu));
    put_u32_le(p + 4, (uint32_t)((v >> 32) & 0xFFFFFFFFu));
}

static uint16_t get_u16_le(const uint8_t *p) {
    return (uint16_t)p[0] | ((uint16_t)p[1] << 8);
}

static uint32_t get_u32_le(const uint8_t *p) {
    return (uint32_t)p[0]
         | ((uint32_t)p[1] << 8)
         | ((uint32_t)p[2] << 16)
         | ((uint32_t)p[3] << 24);
}

static uint64_t get_u64_le(const uint8_t *p) {
    uint64_t lo = (uint64_t)get_u32_le(p);
    uint64_t hi = (uint64_t)get_u32_le(p + 4);
    return lo | (hi << 32);
}

void gs_ipc_encode_header(uint8_t out[GS_IPC_HEADER_SIZE], const gs_ipc_header_t *hdr) {
    put_u32_le(out + 0, hdr->magic);
    put_u16_le(out + 4, hdr->version);
    put_u16_le(out + 6, hdr->msg_type);
    put_u32_le(out + 8, hdr->seq);
    put_u32_le(out + 12, hdr->payload_len);
}

int gs_ipc_decode_header(const uint8_t in[GS_IPC_HEADER_SIZE], uint32_t max_payload, gs_ipc_header_t *hdr) {
    if (!in || !hdr) {
        return -1;
    }
    hdr->magic       = get_u32_le(in + 0);
    hdr->version     = get_u16_le(in + 4);
    hdr->msg_type    = get_u16_le(in + 6);
    hdr->seq         = get_u32_le(in + 8);
    hdr->payload_len = get_u32_le(in + 12);

    if (hdr->magic != GS_IPC_MAGIC) {
        return -2;
    }
    if (hdr->version != GS_IPC_VERSION) {
        return -3;
    }
    if (hdr->payload_len > max_payload) {
        return -4;
    }
    return 0;
}

void gs_ipc_encode_configure(uint8_t out[GS_IPC_CONFIG_SIZE], const gs_ipc_configure_t *cfg) {
    out[0] = cfg->codec;
    out[1] = cfg->rc_mode;
    out[2] = cfg->low_latency;
    out[3] = cfg->allow_hw_scale;
    put_u32_le(out + 4,  cfg->width);
    put_u32_le(out + 8,  cfg->height);
    put_u32_le(out + 12, cfg->fps);
    put_u32_le(out + 16, cfg->bitrate_kbps);
    put_u32_le(out + 20, cfg->max_bitrate_kbps);
    put_u32_le(out + 24, cfg->gop);
    put_u32_le(out + 28, cfg->capture_buffers);
    put_u32_le(out + 32, cfg->encoder_buffers);
    put_u32_le(out + 36, cfg->venc_channel);
    put_u32_le(out + 40, cfg->reserved);
}

int gs_ipc_decode_configure(const uint8_t *in, size_t len, gs_ipc_configure_t *cfg) {
    if (!in || !cfg || len < GS_IPC_CONFIG_SIZE) {
        return -1;
    }
    cfg->codec            = in[0];
    cfg->rc_mode          = in[1];
    cfg->low_latency      = in[2];
    cfg->allow_hw_scale   = in[3];
    cfg->width            = get_u32_le(in + 4);
    cfg->height           = get_u32_le(in + 8);
    cfg->fps              = get_u32_le(in + 12);
    cfg->bitrate_kbps     = get_u32_le(in + 16);
    cfg->max_bitrate_kbps = get_u32_le(in + 20);
    cfg->gop              = get_u32_le(in + 24);
    cfg->capture_buffers  = get_u32_le(in + 28);
    cfg->encoder_buffers  = get_u32_le(in + 32);
    cfg->venc_channel     = get_u32_le(in + 36);
    cfg->reserved         = get_u32_le(in + 40);
    return 0;
}

void gs_ipc_encode_status(uint8_t out[GS_IPC_STATUS_SIZE], const gs_ipc_status_t *st) {
    out[0] = st->state;
    out[1] = st->signal_locked;
    out[2] = st->codec;
    out[3] = st->rc_mode;
    put_u32_le(out + 4,  st->input_width);
    put_u32_le(out + 8,  st->input_height);
    put_u32_le(out + 12, st->input_fps_milli);
    put_u32_le(out + 16, st->output_width);
    put_u32_le(out + 20, st->output_height);
    put_u32_le(out + 24, st->bitrate_kbps);
    put_u32_le(out + 28, st->actual_fps_milli);
    put_u64_le(out + 32, st->frames_captured);
    put_u64_le(out + 40, st->frames_encoded);
    put_u64_le(out + 48, st->frames_dropped);
    put_u64_le(out + 56, st->idr_count);
    put_u32_le(out + 64, st->capture_avg_us);
    put_u32_le(out + 68, st->encode_avg_us);
    put_u64_le(out + 72, st->ipc_send_drops);
    put_u32_le(out + 80, st->pipeline_rebuilds);
    put_u32_le(out + 84, (uint32_t)st->last_error_code);
}

int gs_ipc_decode_status(const uint8_t *in, size_t len, gs_ipc_status_t *st) {
    if (!in || !st || len < GS_IPC_STATUS_SIZE) {
        return -1;
    }
    st->state             = in[0];
    st->signal_locked     = in[1];
    st->codec             = in[2];
    st->rc_mode           = in[3];
    st->input_width       = get_u32_le(in + 4);
    st->input_height      = get_u32_le(in + 8);
    st->input_fps_milli   = get_u32_le(in + 12);
    st->output_width      = get_u32_le(in + 16);
    st->output_height     = get_u32_le(in + 20);
    st->bitrate_kbps      = get_u32_le(in + 24);
    st->actual_fps_milli  = get_u32_le(in + 28);
    st->frames_captured   = get_u64_le(in + 32);
    st->frames_encoded    = get_u64_le(in + 40);
    st->frames_dropped    = get_u64_le(in + 48);
    st->idr_count         = get_u64_le(in + 56);
    st->capture_avg_us    = get_u32_le(in + 64);
    st->encode_avg_us     = get_u32_le(in + 68);
    st->ipc_send_drops    = get_u64_le(in + 72);
    st->pipeline_rebuilds = get_u32_le(in + 80);
    st->last_error_code   = (int32_t)get_u32_le(in + 84);
    return 0;
}

void gs_ipc_encode_signal(uint8_t out[GS_IPC_SIGNAL_SIZE], const gs_ipc_signal_event_t *ev) {
    out[0] = ev->locked;
    out[1] = ev->reason;
    put_u16_le(out + 2,  ev->reserved);
    put_u32_le(out + 4,  ev->width);
    put_u32_le(out + 8,  ev->height);
    put_u32_le(out + 12, ev->fps_milli);
    put_u32_le(out + 16, ev->pixel_format_fourcc);
    put_u32_le(out + 20, ev->reserved2);
}

int gs_ipc_decode_signal(const uint8_t *in, size_t len, gs_ipc_signal_event_t *ev) {
    if (!in || !ev || len < GS_IPC_SIGNAL_SIZE) {
        return -1;
    }
    ev->locked              = in[0];
    ev->reason              = in[1];
    ev->reserved            = get_u16_le(in + 2);
    ev->width               = get_u32_le(in + 4);
    ev->height              = get_u32_le(in + 8);
    ev->fps_milli           = get_u32_le(in + 12);
    ev->pixel_format_fourcc = get_u32_le(in + 16);
    ev->reserved2           = get_u32_le(in + 20);
    return 0;
}

void gs_ipc_encode_frame_meta(uint8_t out[GS_IPC_FRAME_META_SIZE], const gs_ipc_frame_meta_t *meta) {
    put_u32_le(out + 0,  meta->frame_seq);
    out[4] = meta->codec;
    out[5] = meta->is_keyframe;
    put_u16_le(out + 6,  meta->flags);
    put_u32_le(out + 8,  meta->width);
    put_u32_le(out + 12, meta->height);
    put_u32_le(out + 16, meta->fps_milli);
    put_u32_le(out + 20, meta->reserved);
    put_u64_le(out + 24, meta->pts_us);
    put_u32_le(out + 32, meta->capture_us);
    put_u32_le(out + 36, meta->encode_us);
    put_u32_le(out + 40, meta->data_len);
    put_u32_le(out + 44, meta->reserved2);
}

int gs_ipc_decode_frame_meta(const uint8_t *in, size_t len, gs_ipc_frame_meta_t *meta) {
    if (!in || !meta || len < GS_IPC_FRAME_META_SIZE) {
        return -1;
    }
    meta->frame_seq   = get_u32_le(in + 0);
    meta->codec       = in[4];
    meta->is_keyframe = in[5];
    meta->flags       = get_u16_le(in + 6);
    meta->width       = get_u32_le(in + 8);
    meta->height      = get_u32_le(in + 12);
    meta->fps_milli   = get_u32_le(in + 16);
    meta->reserved    = get_u32_le(in + 20);
    meta->pts_us      = get_u64_le(in + 24);
    meta->capture_us  = get_u32_le(in + 32);
    meta->encode_us   = get_u32_le(in + 36);
    meta->data_len    = get_u32_le(in + 40);
    meta->reserved2   = get_u32_le(in + 44);
    return 0;
}

void gs_ipc_encode_audio_meta(uint8_t out[GS_IPC_AUDIO_META_SIZE], const gs_ipc_audio_meta_t *meta) {
    put_u64_le(out + 0,  meta->pts_us);
    put_u32_le(out + 8,  meta->samples_per_ch);
    put_u32_le(out + 12, meta->data_len);
}

int gs_ipc_decode_audio_meta(const uint8_t *in, size_t len, gs_ipc_audio_meta_t *meta) {
    if (!in || !meta || len < GS_IPC_AUDIO_META_SIZE) {
        return -1;
    }
    meta->pts_us         = get_u64_le(in + 0);
    meta->samples_per_ch = get_u32_le(in + 8);
    meta->data_len       = get_u32_le(in + 12);
    return 0;
}

size_t gs_ipc_encode_ack(uint8_t *out, size_t cap, int32_t status_code, const char *detail) {
    if (!out || cap < 8u) {
        return 0;
    }
    size_t dlen = detail ? strlen(detail) : 0u;
    if (dlen > cap - 8u) {
        dlen = cap - 8u;
    }
    put_u32_le(out + 0, (uint32_t)status_code);
    put_u32_le(out + 4, (uint32_t)dlen);
    if (dlen > 0u) {
        memcpy(out + 8, detail, dlen);
    }
    return 8u + dlen;
}

size_t gs_ipc_encode_error_evt(uint8_t *out, size_t cap, int32_t error_code, uint8_t fatal, const char *msg) {
    if (!out || cap < 12u) {
        return 0;
    }
    size_t mlen = msg ? strlen(msg) : 0u;
    if (mlen > cap - 12u) {
        mlen = cap - 12u;
    }
    put_u32_le(out + 0, (uint32_t)error_code);
    out[4] = fatal;
    out[5] = 0;
    out[6] = 0;
    out[7] = 0;
    put_u32_le(out + 8, (uint32_t)mlen);
    if (mlen > 0u) {
        memcpy(out + 12, msg, mlen);
    }
    return 12u + mlen;
}
