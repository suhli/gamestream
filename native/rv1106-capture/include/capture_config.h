/* SPDX-License-Identifier: MIT OR Apache-2.0 */
#ifndef GS_RV1106_CAPTURE_CONFIG_H
#define GS_RV1106_CAPTURE_CONFIG_H

#include <stdbool.h>
#include <stdint.h>

#define GS_DEFAULT_VIDEO_DEV        "/dev/video0"
#define GS_DEFAULT_SUBDEV_DEV       "/dev/v4l-subdev2"
#define GS_DEFAULT_HDMI_STATUS_FILE "/sys/kernel/debug/4-0050/hdmirx/status"
#define GS_DEFAULT_AUDIO_DEV        "hw:0,0"

#define GS_DEFAULT_WIDTH            1920u
#define GS_DEFAULT_HEIGHT           1080u
#define GS_DEFAULT_FPS              60u
#define GS_DEFAULT_BITRATE_KBPS     15000u
#define GS_DEFAULT_GOP              60u
#define GS_DEFAULT_CAPTURE_BUFFERS  3u
#define GS_DEFAULT_ENCODER_BUFFERS  3u
#define GS_MAX_CAPTURE_BUFFERS      8u

typedef enum gs_run_mode {
    GS_MODE_DAEMON = 0,
    GS_MODE_PROBE,
    GS_MODE_CAPTURE_TEST,
    GS_MODE_BENCHMARK,
    GS_MODE_AUDIO_DAEMON
} gs_run_mode_t;

typedef struct gs_capture_config {
    gs_run_mode_t mode;

    /* Device paths (overridable via CLI / config) */
    char video_device[256];
    char subdev_device[256];
    char hdmi_status_file[256];

    /* IPC socket paths (daemon mode) */
    char ctrl_sock_path[256];
    char data_sock_path[256];

    /* Audio daemon options (--audio-daemon) */
    char audio_device[128];
    char audio_sock_path[256];
    uint32_t audio_bitrate_bps;
    uint32_t audio_frame_ms;

    /* Standalone test/benchmark options */
    char output_path[256];
    uint32_t duration_secs;
    bool json_output;

    /* Video & encoder configuration */
    uint8_t  codec;             /* GS_CODEC_H264 or GS_CODEC_H265 */
    uint8_t  rc_mode;           /* GS_RC_CBR or GS_RC_VBR */
    bool     low_latency;
    bool     allow_hw_scale;
    uint32_t target_width;      /* 0 = match HDMI input */
    uint32_t target_height;     /* 0 = match HDMI input */
    uint32_t target_fps;
    uint32_t bitrate_kbps;
    uint32_t max_bitrate_kbps;
    uint32_t gop;
    uint32_t capture_buffers;
    uint32_t encoder_buffers;
    uint32_t venc_channel;
    bool     verbose;
} gs_capture_config_t;

void gs_capture_config_defaults(gs_capture_config_t *cfg);
uint64_t gs_monotonic_us(void);

#endif /* GS_RV1106_CAPTURE_CONFIG_H */
