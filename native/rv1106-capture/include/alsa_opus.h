/* SPDX-License-Identifier: MIT OR Apache-2.0 */
#ifndef GS_RV1106_ALSA_OPUS_H
#define GS_RV1106_ALSA_OPUS_H

#include <stdatomic.h>
#include <stdint.h>

/* Run standalone HDMI I2S ALSA -> Opus capture daemon connected to `audio_sock_path`.
 * Dynamically loads libasound.so.2 and libopus.so.0 via dlopen() so zero extra SDK headers
 * or compile-time libraries are required.
 * Returns 0 on clean shutdown, non-zero on fatal initialization/runtime error. */
int gs_run_audio_daemon(const char *audio_dev,
                        const char *audio_sock_path,
                        uint32_t sample_rate,
                        uint32_t channels,
                        uint32_t frame_ms,
                        uint32_t bitrate_bps,
                        int stop_fd,
                        const atomic_bool *stop_requested);

#endif /* GS_RV1106_ALSA_OPUS_H */
