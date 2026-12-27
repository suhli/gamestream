/* SPDX-License-Identifier: MIT OR Apache-2.0 */
#ifndef GS_RV1106_IPC_PROTO_H
#define GS_RV1106_IPC_PROTO_H

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/* 'G', 'S', 'R', 'V' in little-endian */
#define GS_IPC_MAGIC             0x56525347u
#define GS_IPC_VERSION           1u
#define GS_IPC_HEADER_SIZE       16u
#define GS_IPC_MAX_CTRL_PAYLOAD  4096u
#define GS_IPC_MAX_DATA_PAYLOAD  (4u * 1024u * 1024u)

#define GS_IPC_CONFIG_SIZE       44u
#define GS_IPC_STATUS_SIZE       88u
#define GS_IPC_SIGNAL_SIZE       24u
#define GS_IPC_FRAME_META_SIZE   48u
#define GS_IPC_AUDIO_META_SIZE   16u

/* Codec IDs */
#define GS_CODEC_H264            1u
#define GS_CODEC_H265            2u

/* Rate control modes */
#define GS_RC_CBR                1u
#define GS_RC_VBR                2u

/* Capture daemon state */
#define GS_STATE_IDLE            0u
#define GS_STATE_WAITING_SIGNAL  1u
#define GS_STATE_STREAMING       2u
#define GS_STATE_RECOVERING      3u
#define GS_STATE_ERROR           4u

/* Signal change reason */
#define GS_SIG_REASON_OK             0u
#define GS_SIG_REASON_NO_SIGNAL      1u
#define GS_SIG_REASON_NO_LOCK        2u
#define GS_SIG_REASON_OUT_OF_RANGE   3u
#define GS_SIG_REASON_FORMAT_CHANGED 4u
#define GS_SIG_REASON_DISCONNECTED   5u

/* Video frame flags */
#define GS_FRAME_FLAG_HAS_PARAM_SETS (1u << 0)
#define GS_FRAME_FLAG_RECOVERY_IDR   (1u << 1)
#define GS_FRAME_FLAG_HW_SCALED      (1u << 2)

/* Message types */
enum gs_ipc_msg_type {
    /* streamd -> stream-capture (control channel) */
    GS_MSG_CMD_START        = 0x0001u,
    GS_MSG_CMD_STOP         = 0x0002u,
    GS_MSG_CMD_CONFIGURE    = 0x0003u,
    GS_MSG_CMD_REQUEST_IDR  = 0x0004u,
    GS_MSG_CMD_SET_BITRATE  = 0x0005u,
    GS_MSG_CMD_QUERY_STATUS = 0x0006u,
    GS_MSG_CMD_SHUTDOWN     = 0x0007u,

    /* stream-capture -> streamd (control replies) */
    GS_MSG_ACK              = 0x0101u,
    GS_MSG_STATUS           = 0x0102u,

    /* stream-capture -> streamd (control unsolicited events) */
    GS_MSG_EVT_SIGNAL       = 0x0201u,
    GS_MSG_EVT_ERROR        = 0x0202u,
    GS_MSG_EVT_STATS        = 0x0203u,

    /* stream-capture -> streamd (data channel) */
    GS_MSG_VIDEO_FRAME      = 0x0301u,
    GS_MSG_AUDIO_FRAME      = 0x0302u
};

typedef struct gs_ipc_header {
    uint32_t magic;
    uint16_t version;
    uint16_t msg_type;
    uint32_t seq;
    uint32_t payload_len;
} gs_ipc_header_t;

typedef struct gs_ipc_configure {
    uint8_t  codec;
    uint8_t  rc_mode;
    uint8_t  low_latency;
    uint8_t  allow_hw_scale;
    uint32_t width;
    uint32_t height;
    uint32_t fps;
    uint32_t bitrate_kbps;
    uint32_t max_bitrate_kbps;
    uint32_t gop;
    uint32_t capture_buffers;
    uint32_t encoder_buffers;
    uint32_t venc_channel;
    uint32_t reserved;
} gs_ipc_configure_t;

typedef struct gs_ipc_status {
    uint8_t  state;
    uint8_t  signal_locked;
    uint8_t  codec;
    uint8_t  rc_mode;
    uint32_t input_width;
    uint32_t input_height;
    uint32_t input_fps_milli;
    uint32_t output_width;
    uint32_t output_height;
    uint32_t bitrate_kbps;
    uint32_t actual_fps_milli;
    uint64_t frames_captured;
    uint64_t frames_encoded;
    uint64_t frames_dropped;
    uint64_t idr_count;
    uint32_t capture_avg_us;
    uint32_t encode_avg_us;
    uint64_t ipc_send_drops;
    uint32_t pipeline_rebuilds;
    int32_t  last_error_code;
} gs_ipc_status_t;

typedef struct gs_ipc_signal_event {
    uint8_t  locked;
    uint8_t  reason;
    uint16_t reserved;
    uint32_t width;
    uint32_t height;
    uint32_t fps_milli;
    uint32_t pixel_format_fourcc;
    uint32_t reserved2;
} gs_ipc_signal_event_t;

typedef struct gs_ipc_frame_meta {
    uint32_t frame_seq;
    uint8_t  codec;
    uint8_t  is_keyframe;
    uint16_t flags;
    uint32_t width;
    uint32_t height;
    uint32_t fps_milli;
    uint32_t reserved;
    uint64_t pts_us;
    uint32_t capture_us;
    uint32_t encode_us;
    uint32_t data_len;
    uint32_t reserved2;
} gs_ipc_frame_meta_t;

typedef struct gs_ipc_audio_meta {
    uint64_t pts_us;
    uint32_t samples_per_ch;
    uint32_t data_len;
} gs_ipc_audio_meta_t;

/* Explicit little-endian encode/decode (no struct-padding dependency). */
void gs_ipc_encode_header(uint8_t out[GS_IPC_HEADER_SIZE], const gs_ipc_header_t *hdr);
int  gs_ipc_decode_header(const uint8_t in[GS_IPC_HEADER_SIZE], uint32_t max_payload, gs_ipc_header_t *hdr);

void gs_ipc_encode_configure(uint8_t out[GS_IPC_CONFIG_SIZE], const gs_ipc_configure_t *cfg);
int  gs_ipc_decode_configure(const uint8_t *in, size_t len, gs_ipc_configure_t *cfg);

void gs_ipc_encode_status(uint8_t out[GS_IPC_STATUS_SIZE], const gs_ipc_status_t *st);
int  gs_ipc_decode_status(const uint8_t *in, size_t len, gs_ipc_status_t *st);

void gs_ipc_encode_signal(uint8_t out[GS_IPC_SIGNAL_SIZE], const gs_ipc_signal_event_t *ev);
int  gs_ipc_decode_signal(const uint8_t *in, size_t len, gs_ipc_signal_event_t *ev);

void gs_ipc_encode_frame_meta(uint8_t out[GS_IPC_FRAME_META_SIZE], const gs_ipc_frame_meta_t *meta);
int  gs_ipc_decode_frame_meta(const uint8_t *in, size_t len, gs_ipc_frame_meta_t *meta);

void gs_ipc_encode_audio_meta(uint8_t out[GS_IPC_AUDIO_META_SIZE], const gs_ipc_audio_meta_t *meta);
int  gs_ipc_decode_audio_meta(const uint8_t *in, size_t len, gs_ipc_audio_meta_t *meta);

size_t gs_ipc_encode_ack(uint8_t *out, size_t cap, int32_t status_code, const char *detail);
size_t gs_ipc_encode_error_evt(uint8_t *out, size_t cap, int32_t error_code, uint8_t fatal, const char *msg);

#ifdef __cplusplus
}
#endif

#endif /* GS_RV1106_IPC_PROTO_H */
