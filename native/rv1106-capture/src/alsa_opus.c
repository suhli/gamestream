/* SPDX-License-Identifier: MIT OR Apache-2.0 */
#define _POSIX_C_SOURCE 200809L

#include "alsa_opus.h"
#include "capture_config.h"
#include "ipc_proto.h"

#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <math.h>
#include <poll.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/uio.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

/* Standard Linux ALSA ABI constants (stable across libasound 1.x) */
#define GS_SND_PCM_STREAM_CAPTURE        1
#define GS_SND_PCM_ACCESS_RW_INTERLEAVED 3
#define GS_SND_PCM_FORMAT_S16_LE         2

/* Standard RFC 6716 libopus ABI constants */
#define GS_OPUS_APP_RESTRICTED_LOWDELAY  2051
#define GS_OPUS_SET_BITRATE_REQ          4002
#define GS_OPUS_SET_VBR_REQ              4006
#define GS_OPUS_SET_BANDWIDTH_REQ        4008
#define GS_OPUS_SET_COMPLEXITY_REQ       4010
#define GS_OPUS_SET_SIGNAL_REQ           4024
#define GS_OPUS_BANDWIDTH_FULLBAND       1105
#define GS_OPUS_SIGNAL_MUSIC             3002

/* Low-latency ALSA capture chunk (128 frames = 512 bytes, exact multiple of RV1106 I2S 256B period).
 * 1024-frame ring buffer gives ~33ms XRUN headroom at 30.3kHz with zero added steady-state latency. */
#define GS_ALSA_CAPTURE_PERIOD           128u
#define GS_ALSA_CAPTURE_BUFFER           1024u

/* 12-tap Kaiser-windowed Sinc polyphase resampler (Q15 fixed-point, >65 dB image rejection). */
#define GS_SINC_TAPS                     12
#define GS_SINC_HALF                     6
#define GS_SINC_HIST                     (GS_SINC_TAPS - 1) /* 11 stereo history frames */
#define GS_SINC_PHASES                   128
#define GS_SINC_Q                        15
#define GS_SINC_SCALE                    (1 << GS_SINC_Q)
#define GS_PI                            3.14159265358979323846

typedef struct snd_pcm snd_pcm_t;
typedef struct snd_pcm_hw_params snd_pcm_hw_params_t;
typedef unsigned long snd_pcm_uframes_t;
typedef long snd_pcm_sframes_t;
typedef struct OpusEncoder OpusEncoder;

typedef struct gs_alsa_api {
    void *handle;
    int (*pcm_open)(snd_pcm_t **, const char *, int, int);
    int (*pcm_close)(snd_pcm_t *);
    int (*pcm_prepare)(snd_pcm_t *);
    int (*pcm_drop)(snd_pcm_t *);
    snd_pcm_sframes_t (*pcm_readi)(snd_pcm_t *, void *, snd_pcm_uframes_t);
    int (*pcm_recover)(snd_pcm_t *, int, int);
    int (*hw_params_malloc)(snd_pcm_hw_params_t **);
    void (*hw_params_free)(snd_pcm_hw_params_t *);
    int (*hw_params_any)(snd_pcm_t *, snd_pcm_hw_params_t *);
    int (*hw_params_set_access)(snd_pcm_t *, snd_pcm_hw_params_t *, int);
    int (*hw_params_set_format)(snd_pcm_t *, snd_pcm_hw_params_t *, int);
    int (*hw_params_set_channels)(snd_pcm_t *, snd_pcm_hw_params_t *, unsigned int);
    int (*hw_params_set_rate_near)(snd_pcm_t *, snd_pcm_hw_params_t *, unsigned int *, int *);
    int (*hw_params_set_period_size_near)(snd_pcm_t *, snd_pcm_hw_params_t *, snd_pcm_uframes_t *, int *);
    int (*hw_params_set_buffer_size_near)(snd_pcm_t *, snd_pcm_hw_params_t *, snd_pcm_uframes_t *);
    int (*hw_params)(snd_pcm_t *, snd_pcm_hw_params_t *);
    const char *(*strerror_fn)(int);
} gs_alsa_api_t;

typedef struct gs_opus_api {
    void *handle;
    OpusEncoder *(*encoder_create)(int32_t, int, int, int *);
    void (*encoder_destroy)(OpusEncoder *);
    int32_t (*encode)(OpusEncoder *, const int16_t *, int, unsigned char *, int32_t);
    int (*encoder_ctl)(OpusEncoder *, int, ...);
} gs_opus_api_t;

static int load_sym(void *h, const char *name, void **out) {
    void *p = dlsym(h, name);
    if (!p) {
        fprintf(stderr, "stream-capture(audio): missing symbol %s\n", name);
        return -1;
    }
    *out = p;
    return 0;
}

static int load_alsa_api(gs_alsa_api_t *api) {
    memset(api, 0, sizeof(*api));
    api->handle = dlopen("libasound.so.2", RTLD_NOW | RTLD_LOCAL);
    if (!api->handle) {
        api->handle = dlopen("libasound.so", RTLD_NOW | RTLD_LOCAL);
    }
    if (!api->handle) {
        fprintf(stderr, "stream-capture(audio): dlopen libasound failed: %s\n", dlerror());
        return -1;
    }

    int ok = 0;
    ok |= load_sym(api->handle, "snd_pcm_open", (void **)&api->pcm_open);
    ok |= load_sym(api->handle, "snd_pcm_close", (void **)&api->pcm_close);
    ok |= load_sym(api->handle, "snd_pcm_prepare", (void **)&api->pcm_prepare);
    ok |= load_sym(api->handle, "snd_pcm_drop", (void **)&api->pcm_drop);
    ok |= load_sym(api->handle, "snd_pcm_readi", (void **)&api->pcm_readi);
    ok |= load_sym(api->handle, "snd_pcm_recover", (void **)&api->pcm_recover);
    ok |= load_sym(api->handle, "snd_pcm_hw_params_malloc", (void **)&api->hw_params_malloc);
    ok |= load_sym(api->handle, "snd_pcm_hw_params_free", (void **)&api->hw_params_free);
    ok |= load_sym(api->handle, "snd_pcm_hw_params_any", (void **)&api->hw_params_any);
    ok |= load_sym(api->handle, "snd_pcm_hw_params_set_access", (void **)&api->hw_params_set_access);
    ok |= load_sym(api->handle, "snd_pcm_hw_params_set_format", (void **)&api->hw_params_set_format);
    ok |= load_sym(api->handle, "snd_pcm_hw_params_set_channels", (void **)&api->hw_params_set_channels);
    ok |= load_sym(api->handle, "snd_pcm_hw_params_set_rate_near", (void **)&api->hw_params_set_rate_near);
    ok |= load_sym(api->handle, "snd_pcm_hw_params_set_period_size_near", (void **)&api->hw_params_set_period_size_near);
    ok |= load_sym(api->handle, "snd_pcm_hw_params_set_buffer_size_near", (void **)&api->hw_params_set_buffer_size_near);
    ok |= load_sym(api->handle, "snd_pcm_hw_params", (void **)&api->hw_params);
    ok |= load_sym(api->handle, "snd_strerror", (void **)&api->strerror_fn);

    if (ok != 0) {
        dlclose(api->handle);
        api->handle = NULL;
        return -1;
    }
    return 0;
}

static int load_opus_api(gs_opus_api_t *api) {
    memset(api, 0, sizeof(*api));
    api->handle = dlopen("libopus.so.0", RTLD_NOW | RTLD_LOCAL);
    if (!api->handle) {
        api->handle = dlopen("libopus.so", RTLD_NOW | RTLD_LOCAL);
    }
    if (!api->handle) {
        fprintf(stderr, "stream-capture(audio): dlopen libopus failed: %s\n", dlerror());
        return -1;
    }

    int ok = 0;
    ok |= load_sym(api->handle, "opus_encoder_create", (void **)&api->encoder_create);
    ok |= load_sym(api->handle, "opus_encoder_destroy", (void **)&api->encoder_destroy);
    ok |= load_sym(api->handle, "opus_encode", (void **)&api->encode);
    ok |= load_sym(api->handle, "opus_encoder_ctl", (void **)&api->encoder_ctl);

    if (ok != 0) {
        dlclose(api->handle);
        api->handle = NULL;
        return -1;
    }
    return 0;
}

static int connect_audio_socket(const char *path, int stop_fd, int timeout_ms) {
    if (!path || path[0] == '\0') {
        errno = EINVAL;
        return -1;
    }
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    if (strlen(path) >= sizeof(addr.sun_path)) {
        errno = ENAMETOOLONG;
        return -1;
    }
    strncpy(addr.sun_path, path, sizeof(addr.sun_path) - 1);

    uint64_t deadline = gs_monotonic_us() + (uint64_t)(timeout_ms > 0 ? timeout_ms : 2000) * 1000u;
    for (;;) {
        if (gs_monotonic_us() >= deadline) {
            errno = ETIMEDOUT;
            return -1;
        }
        int fd = socket(AF_UNIX, SOCK_STREAM, 0);
        if (fd < 0) {
            return -1;
        }
        int fl = fcntl(fd, F_GETFL, 0);
        if (fl < 0 || fcntl(fd, F_SETFL, fl | O_NONBLOCK) < 0) {
            close(fd);
            return -1;
        }
        int fdfl = fcntl(fd, F_GETFD, 0);
        if (fdfl >= 0) {
            (void)fcntl(fd, F_SETFD, fdfl | FD_CLOEXEC);
        }

        if (connect(fd, (struct sockaddr *)&addr, sizeof(addr)) == 0) {
            int sndbuf = 16 * 1024;
            (void)setsockopt(fd, SOL_SOCKET, SO_SNDBUF, &sndbuf, sizeof(sndbuf));
            return fd;
        }
        int err = errno;
        if (err == EINPROGRESS) {
            struct pollfd pfds[2];
            nfds_t nfds = 1;
            pfds[0].fd = fd;
            pfds[0].events = POLLOUT;
            pfds[0].revents = 0;
            if (stop_fd >= 0) {
                pfds[1].fd = stop_fd;
                pfds[1].events = POLLIN;
                pfds[1].revents = 0;
                nfds = 2;
            }
            int pr = poll(pfds, nfds, 100);
            if (pr > 0 && (pfds[0].revents & POLLOUT)) {
                int so_err = 0;
                socklen_t slen = sizeof(so_err);
                if (getsockopt(fd, SOL_SOCKET, SO_ERROR, &so_err, &slen) == 0 && so_err == 0) {
                    int sndbuf = 16 * 1024;
                    (void)setsockopt(fd, SOL_SOCKET, SO_SNDBUF, &sndbuf, sizeof(sndbuf));
                    return fd;
                }
            }
        }
        close(fd);
        if (stop_fd >= 0) {
            struct pollfd sp = { .fd = stop_fd, .events = POLLIN, .revents = 0 };
            if (poll(&sp, 1, 20) > 0 && (sp.revents & POLLIN)) {
                errno = ECANCELED;
                return -1;
            }
        } else {
            struct timespec ts = { .tv_sec = 0, .tv_nsec = 20000000L };
            (void)nanosleep(&ts, NULL);
        }
    }
}

static int send_audio_packet(int fd, int stop_fd, uint32_t seq,
                             uint64_t pts_us, uint32_t samples_per_ch,
                             const uint8_t *opus_data, uint32_t opus_len) {
    uint8_t hdr_buf[GS_IPC_HEADER_SIZE];
    uint8_t meta_buf[GS_IPC_AUDIO_META_SIZE];

    gs_ipc_header_t hdr;
    hdr.magic       = GS_IPC_MAGIC;
    hdr.version     = GS_IPC_VERSION;
    hdr.msg_type    = GS_MSG_AUDIO_FRAME;
    hdr.seq         = seq;
    hdr.payload_len = GS_IPC_AUDIO_META_SIZE + opus_len;
    gs_ipc_encode_header(hdr_buf, &hdr);

    gs_ipc_audio_meta_t meta;
    meta.pts_us         = pts_us;
    meta.samples_per_ch = samples_per_ch;
    meta.data_len       = opus_len;
    gs_ipc_encode_audio_meta(meta_buf, &meta);

    struct iovec iov[3];
    iov[0].iov_base = hdr_buf;
    iov[0].iov_len  = sizeof(hdr_buf);
    iov[1].iov_base = meta_buf;
    iov[1].iov_len  = sizeof(meta_buf);
    iov[2].iov_base = (void *)opus_data;
    iov[2].iov_len  = opus_len;

    size_t total = sizeof(hdr_buf) + sizeof(meta_buf) + opus_len;
    size_t sent = 0;
    int idx = 0;
    uint64_t deadline = gs_monotonic_us() + 15000u; /* 15 ms bounded send */

    while (sent < total) {
        if (stop_fd >= 0) {
            struct pollfd sp = { .fd = stop_fd, .events = POLLIN, .revents = 0 };
            if (poll(&sp, 1, 0) > 0 && (sp.revents & POLLIN)) {
                return -1;
            }
        }
        struct msghdr msg;
        memset(&msg, 0, sizeof(msg));
        msg.msg_iov = &iov[idx];
        msg.msg_iovlen = (size_t)(3 - idx);

        ssize_t n = sendmsg(fd, &msg, MSG_NOSIGNAL | MSG_DONTWAIT);
        if (n > 0) {
            sent += (size_t)n;
            size_t adv = (size_t)n;
            while (idx < 3 && adv >= iov[idx].iov_len) {
                adv -= iov[idx].iov_len;
                idx++;
            }
            if (idx < 3 && adv > 0u) {
                iov[idx].iov_base = (uint8_t *)iov[idx].iov_base + adv;
                iov[idx].iov_len -= adv;
            }
            continue;
        }
        if (n < 0 && errno == EINTR) {
            continue;
        }
        if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
            uint64_t now = gs_monotonic_us();
            if (now >= deadline) {
                return (sent == 0u) ? 1 : -1; /* 1 = clean frame-boundary drop */
            }
            struct pollfd pfds[2];
            nfds_t nfds = 1;
            pfds[0].fd = fd;
            pfds[0].events = POLLOUT;
            pfds[0].revents = 0;
            if (stop_fd >= 0) {
                pfds[1].fd = stop_fd;
                pfds[1].events = POLLIN;
                pfds[1].revents = 0;
                nfds = 2;
            }
            int pr = poll(pfds, nfds, 5);
            if (pr < 0 && errno == EINTR) continue;
            if (nfds == 2 && (pfds[1].revents & POLLIN)) return -1;
            if (pfds[0].revents & (POLLERR | POLLHUP | POLLNVAL)) return -1;
            continue;
        }
        return -1;
    }
    return 0;
}

static snd_pcm_t *open_alsa_capture(const gs_alsa_api_t *alsa, const char *dev,
                                    uint32_t sample_rate, uint32_t channels,
                                    uint32_t period_frames, uint32_t buffer_frames) {
    snd_pcm_t *pcm = NULL;
    int err = alsa->pcm_open(&pcm, dev, GS_SND_PCM_STREAM_CAPTURE, 0);
    if (err < 0) {
        fprintf(stderr, "stream-capture(audio): snd_pcm_open(%s) failed: %s\n",
                dev, alsa->strerror_fn(err));
        return NULL;
    }

    snd_pcm_hw_params_t *hw = NULL;
    if (alsa->hw_params_malloc(&hw) < 0) {
        alsa->pcm_close(pcm);
        return NULL;
    }

    unsigned int rate = sample_rate;
    snd_pcm_uframes_t period = (snd_pcm_uframes_t)period_frames;
    snd_pcm_uframes_t buf_frames = (snd_pcm_uframes_t)buffer_frames;
    int dir = 0;

    if ((err = alsa->hw_params_any(pcm, hw)) < 0 ||
        (err = alsa->hw_params_set_access(pcm, hw, GS_SND_PCM_ACCESS_RW_INTERLEAVED)) < 0 ||
        (err = alsa->hw_params_set_format(pcm, hw, GS_SND_PCM_FORMAT_S16_LE)) < 0 ||
        (err = alsa->hw_params_set_channels(pcm, hw, channels)) < 0 ||
        (err = alsa->hw_params_set_rate_near(pcm, hw, &rate, &dir)) < 0 ||
        (err = alsa->hw_params_set_period_size_near(pcm, hw, &period, &dir)) < 0 ||
        (err = alsa->hw_params_set_buffer_size_near(pcm, hw, &buf_frames)) < 0 ||
        (err = alsa->hw_params(pcm, hw)) < 0 ||
        (err = alsa->pcm_prepare(pcm)) < 0) {
        fprintf(stderr, "stream-capture(audio): ALSA hw_params setup failed (%s): %s\n",
                dev, alsa->strerror_fn(err));
        alsa->hw_params_free(hw);
        alsa->pcm_close(pcm);
        return NULL;
    }

    alsa->hw_params_free(hw);
    fprintf(stderr, "stream-capture(audio): ALSA %s ready rate=%u ch=%u period=%lu buffer=%lu\n",
            dev, rate, channels, (unsigned long)period, (unsigned long)buf_frames);
    return pcm;
}

static int read_alsa_chunk(const gs_alsa_api_t *alsa, snd_pcm_t *pcm,
                           int16_t *dst, uint32_t frames, uint32_t channels,
                           const atomic_bool *stop_requested, int *err_streak) {
    size_t got = 0;
    while (got < frames && !atomic_load(stop_requested)) {
        snd_pcm_sframes_t n = alsa->pcm_readi(
            pcm, dst + got * channels, (snd_pcm_uframes_t)(frames - got));
        if (n > 0) {
            got += (size_t)n;
            *err_streak = 0;
            continue;
        }
        if (n == -EINTR) {
            continue;
        }
        int rec = alsa->pcm_recover(pcm, (int)n, 1);
        if (rec < 0) {
            (*err_streak)++;
            if (*err_streak >= 10) {
                fprintf(stderr, "stream-capture(audio): ALSA read/recover failed repeatedly: %s\n",
                        alsa->strerror_fn((int)n));
                return -1;
            }
            struct timespec ts = { .tv_sec = 0, .tv_nsec = 10000000L };
            (void)nanosleep(&ts, NULL);
        }
    }
    return (got == frames) ? 0 : 1;
}

static inline int16_t clamp_i16_i32(int32_t v) {
    if (v > 32767) return 32767;
    if (v < -32768) return -32768;
    return (int16_t)v;
}

static double bessel_i0(double x) {
    double sum = 1.0;
    double term = 1.0;
    double half_x = 0.5 * x;
    for (int k = 1; k <= 20; k++) {
        term *= (half_x / (double)k) * (half_x / (double)k);
        sum += term;
        if (term < 1e-12 * sum) break;
    }
    return sum;
}

/* Precompute 128-phase x 12-tap Kaiser (beta=6.5) windowed-sinc Q15 table once at startup.
 * Fits in 3 KiB (100% L1 cache resident) and eliminates Catmull-Rom HF rolloff & imaging noise. */
static void build_kaiser_sinc_lut(int16_t lut[GS_SINC_PHASES][GS_SINC_TAPS], double cutoff) {
    const double beta = 6.5;
    const double inv_i0 = 1.0 / bessel_i0(beta);
    const double half = (double)GS_SINC_HALF;
    if (cutoff > 0.92) cutoff = 0.92;
    if (cutoff < 0.25) cutoff = 0.25;

    for (int p = 0; p < GS_SINC_PHASES; p++) {
        double t = (double)p / (double)GS_SINC_PHASES;
        double raw[GS_SINC_TAPS];
        double sum = 0.0;
        for (int k = 0; k < GS_SINC_TAPS; k++) {
            double x = (double)(k - (GS_SINC_HALF - 1)) - t; /* in [-6, +6] */
            double u = x / half;
            double rad = 1.0 - u * u;
            double w = (rad > 0.0) ? (bessel_i0(beta * sqrt(rad)) * inv_i0) : 0.0;
            double s = (fabs(x) < 1e-9) ? 1.0 : (sin(GS_PI * cutoff * x) / (GS_PI * cutoff * x));
            raw[k] = w * s;
            sum += raw[k];
        }
        int32_t qsum = 0;
        for (int k = 0; k < GS_SINC_TAPS; k++) {
            int32_t q = (int32_t)lrint((raw[k] / sum) * (double)GS_SINC_SCALE);
            lut[p][k] = (int16_t)q;
            qsum += q;
        }
        /* Absorb integer rounding error into center tap so DC gain is exact (32768 / 32768). */
        int center = (t < 0.5) ? (GS_SINC_HALF - 1) : GS_SINC_HALF;
        lut[p][center] = (int16_t)((int32_t)lut[p][center] + (GS_SINC_SCALE - qsum));
    }
}

int gs_run_audio_daemon(const char *audio_dev,
                        const char *audio_sock_path,
                        uint32_t sample_rate,
                        uint32_t channels,
                        uint32_t frame_ms,
                        uint32_t bitrate_bps,
                        int stop_fd,
                        const atomic_bool *stop_requested) {
    if (sample_rate == 0u) sample_rate = 48000u;
    if (channels == 0u) channels = 2u;
    if (frame_ms == 0u) frame_ms = 5u;
    if (bitrate_bps < 16000u || bitrate_bps > 510000u) bitrate_bps = 320000u;

    uint32_t out_frame_samples = (sample_rate * frame_ms) / 1000u; /* 240 for 5ms @ 48kHz */
    if (out_frame_samples == 0u || out_frame_samples > 2880u || channels != 2u) {
        fprintf(stderr, "stream-capture(audio): unsupported audio geometry rate=%u ch=%u frame_ms=%u\n",
                sample_rate, channels, frame_ms);
        return 1;
    }

    gs_alsa_api_t alsa;
    gs_opus_api_t opus;
    if (load_alsa_api(&alsa) != 0) {
        return 1;
    }
    if (load_opus_api(&opus) != 0) {
        dlclose(alsa.handle);
        return 1;
    }

    int opus_err = 0;
    OpusEncoder *enc = opus.encoder_create((int32_t)sample_rate, (int)channels,
                                           GS_OPUS_APP_RESTRICTED_LOWDELAY, &opus_err);
    if (!enc || opus_err != 0) {
        fprintf(stderr, "stream-capture(audio): opus_encoder_create failed (%d)\n", opus_err);
        dlclose(opus.handle);
        dlclose(alsa.handle);
        return 1;
    }

    (void)opus.encoder_ctl(enc, GS_OPUS_SET_BITRATE_REQ, (int32_t)bitrate_bps);
    (void)opus.encoder_ctl(enc, GS_OPUS_SET_VBR_REQ, (int32_t)0); /* CBR for uniform RS-FEC shards */
    (void)opus.encoder_ctl(enc, GS_OPUS_SET_BANDWIDTH_REQ, (int32_t)GS_OPUS_BANDWIDTH_FULLBAND);
    (void)opus.encoder_ctl(enc, GS_OPUS_SET_COMPLEXITY_REQ, (int32_t)7);
    (void)opus.encoder_ctl(enc, GS_OPUS_SET_SIGNAL_REQ, (int32_t)GS_OPUS_SIGNAL_MUSIC);

    int sock_fd = connect_audio_socket(audio_sock_path, stop_fd, 3000);
    if (sock_fd < 0) {
        fprintf(stderr, "stream-capture(audio): failed to connect %s: %s\n",
                audio_sock_path ? audio_sock_path : "(null)", strerror(errno));
        opus.encoder_destroy(enc);
        dlclose(opus.handle);
        dlclose(alsa.handle);
        return 1;
    }

    snd_pcm_t *pcm = open_alsa_capture(&alsa, audio_dev, sample_rate, channels,
                                       GS_ALSA_CAPTURE_PERIOD, GS_ALSA_CAPTURE_BUFFER);
    if (!pcm) {
        close(sock_fd);
        opus.encoder_destroy(enc);
        dlclose(opus.handle);
        dlclose(alsa.handle);
        return 1;
    }

    /* Contiguous work buffer: [11 history stereo frames] + [GS_ALSA_CAPTURE_PERIOD new stereo frames]
     * so 12-tap Kaiser windowed-sinc interpolation across chunk boundaries is strictly branch-free. */
    int16_t work_buf[(GS_ALSA_CAPTURE_PERIOD + (uint32_t)GS_SINC_HIST) * 2u];
    memset(work_buf, 0, sizeof(work_buf));
    int16_t *in_buf = work_buf + (size_t)GS_SINC_HIST * 2u;

    int16_t out_buf[2880 * 2];
    size_t out_fill = 0;
    uint8_t opus_buf[1276];
    uint32_t seq = 0;
    int err_streak = 0;

    /* Because TC358743 is I2S clock master, its actual LRCK frequency can differ from the nominal
     * 48kHz ALSA parameter (e.g. ~30.3kHz or 44.1kHz depending on HDMI source/NCO clock).
     * Measure the true wall-clock hardware sample rate over a ~200ms calibration window, then
     * resample to exact 48kHz with 12-tap Kaiser windowed-sinc Q15 LUT and ultra-gentle PLL. */
    double est_hw_rate = (double)sample_rate;

    /* Discard 2 initial warm-up chunks so DMA buffer priming doesn't skew rate measurement */
    for (int w = 0; w < 2 && !atomic_load(stop_requested); w++) {
        if (read_alsa_chunk(&alsa, pcm, in_buf, GS_ALSA_CAPTURE_PERIOD, channels,
                            stop_requested, &err_streak) != 0) {
            goto cleanup;
        }
    }
    uint64_t cal_start_us = gs_monotonic_us();
    uint64_t cal_frames = 0;
    while (cal_frames < 12288u && !atomic_load(stop_requested)) {
        if (read_alsa_chunk(&alsa, pcm, in_buf, GS_ALSA_CAPTURE_PERIOD, channels,
                            stop_requested, &err_streak) != 0) {
            goto cleanup;
        }
        cal_frames += GS_ALSA_CAPTURE_PERIOD;
        uint64_t dt_us = gs_monotonic_us() - cal_start_us;
        if (dt_us >= 200000u && cal_frames >= 2048u) {
            break;
        }
    }
    {
        uint64_t cal_dt = gs_monotonic_us() - cal_start_us;
        if (cal_dt > 20000u && cal_frames > 0u) {
            double r = ((double)cal_frames * 1000000.0) / (double)cal_dt;
            if (r >= 8000.0 && r <= 192000.0) {
                est_hw_rate = r;
            }
        }
    }

    int16_t sinc_lut[GS_SINC_PHASES][GS_SINC_TAPS];
    double init_step = est_hw_rate / (double)sample_rate;
    double lut_cutoff = (init_step > 1.0) ? (0.90 / init_step) : 0.90;
    build_kaiser_sinc_lut(sinc_lut, lut_cutoff);

    /* Seed 11-frame sinc history from tail of last calibration chunk */
    memcpy(work_buf,
           in_buf + (GS_ALSA_CAPTURE_PERIOD - (uint32_t)GS_SINC_HIST) * 2u,
           (size_t)GS_SINC_HIST * 2u * sizeof(int16_t));
    double phase = (double)(GS_SINC_HALF - 1); /* 5.0: reads work_buf[0..11] */

    bool resample_needed = fabs(est_hw_rate - (double)sample_rate) > 150.0;
    fprintf(stderr,
            "stream-capture(audio): calibrated hw rate=%.1f Hz -> target=%u Hz bitrate=%u bps (kaiser12_sinc=%s)\n",
            est_hw_rate, sample_rate, bitrate_bps, resample_needed ? "on" : "off");

    uint64_t win_start_us = gs_monotonic_us();
    uint64_t win_in_frames = 0;
    uint64_t pll_origin_us = win_start_us;
    uint64_t total_out_frames = 0;

    while (!atomic_load(stop_requested)) {
        int rrc = read_alsa_chunk(&alsa, pcm, in_buf, GS_ALSA_CAPTURE_PERIOD, channels,
                                  stop_requested, &err_streak);
        if (rrc != 0) {
            break;
        }

        uint64_t now_us = gs_monotonic_us();
        win_in_frames += GS_ALSA_CAPTURE_PERIOD;
        uint64_t win_dt = now_us - win_start_us;
        if (win_dt >= 2000000u) {
            /* 2-second rate window eliminates per-chunk quantization flutter */
            double measured = ((double)win_in_frames * 1000000.0) / (double)win_dt;
            if (measured >= 8000.0 && measured <= 192000.0) {
                if (fabs(measured - est_hw_rate) > 1000.0) {
                    est_hw_rate = measured;
                    pll_origin_us = now_us;
                    total_out_frames = 0;
                    double new_step = est_hw_rate / (double)sample_rate;
                    build_kaiser_sinc_lut(sinc_lut, (new_step > 1.0) ? (0.90 / new_step) : 0.90);
                } else {
                    est_hw_rate = 0.95 * est_hw_rate + 0.05 * measured;
                }
            }
            win_start_us = now_us;
            win_in_frames = 0;
        }

        double step = est_hw_rate / (double)sample_rate;
        if (fabs(est_hw_rate - (double)sample_rate) <= 150.0) {
            step = 1.0;
        } else {
            double expected_out = ((double)(now_us - pll_origin_us) * (double)sample_rate) / 1000000.0;
            double err_frames = expected_out - (double)total_out_frames;
            /* Ultra-gentle +/-0.15% PLL trim (completely inaudible pitch, zero long-term drift) */
            double trim = 1.0 - (err_frames * 0.000005);
            if (trim < 0.9985) trim = 0.9985;
            if (trim > 1.0015) trim = 1.0015;
            step *= trim;
        }

        const int n = (int)GS_ALSA_CAPTURE_PERIOD;
        if (step == 1.0) {
            for (int i = 0; i < n; i++) {
                out_buf[out_fill * 2u]      = in_buf[i * 2];
                out_buf[out_fill * 2u + 1u] = in_buf[i * 2 + 1];
                out_fill++;
                total_out_frames++;
                if (out_fill == out_frame_samples) {
                    int32_t encoded_len = opus.encode(enc, out_buf, (int)out_frame_samples,
                                                      opus_buf, (int32_t)sizeof(opus_buf));
                    out_fill = 0;
                    if (encoded_len > 0) {
                        if (send_audio_packet(sock_fd, stop_fd, ++seq, now_us,
                                              out_frame_samples, opus_buf, (uint32_t)encoded_len) < 0) {
                            goto cleanup;
                        }
                    }
                }
            }
            phase = (double)(GS_SINC_HALF - 1);
        } else {
            const double limit = (double)(n + (GS_SINC_HALF - 1));
            while (phase < limit) {
                int idx = (int)phase; /* Strictly in [5, 132], so idx-5..idx+6 in [0, 138] */
                int p = (int)((phase - (double)idx) * (double)GS_SINC_PHASES);
                if (p < 0) p = 0;
                if (p >= GS_SINC_PHASES) p = GS_SINC_PHASES - 1;
                const int16_t *h = sinc_lut[p];
                const int16_t *s = work_buf + (idx - (GS_SINC_HALF - 1)) * 2;
                int32_t acc_l = GS_SINC_SCALE / 2;
                int32_t acc_r = GS_SINC_SCALE / 2;
                for (int k = 0; k < GS_SINC_TAPS; k++) {
                    int32_t c = h[k];
                    acc_l += c * (int32_t)s[k * 2];
                    acc_r += c * (int32_t)s[k * 2 + 1];
                }

                out_buf[out_fill * 2u]      = clamp_i16_i32(acc_l >> GS_SINC_Q);
                out_buf[out_fill * 2u + 1u] = clamp_i16_i32(acc_r >> GS_SINC_Q);
                out_fill++;
                total_out_frames++;

                if (out_fill == out_frame_samples) {
                    int32_t encoded_len = opus.encode(enc, out_buf, (int)out_frame_samples,
                                                      opus_buf, (int32_t)sizeof(opus_buf));
                    out_fill = 0;
                    if (encoded_len > 0) {
                        if (send_audio_packet(sock_fd, stop_fd, ++seq, now_us,
                                              out_frame_samples, opus_buf, (uint32_t)encoded_len) < 0) {
                            goto cleanup;
                        }
                    }
                }
                phase += step;
            }
            phase -= (double)n;
        }
        /* Shift tail 11 frames into history slot for next chunk */
        memmove(work_buf, work_buf + n * 2, (size_t)GS_SINC_HIST * 2u * sizeof(int16_t));
    }

cleanup:
    (void)alsa.pcm_drop(pcm);
    (void)alsa.pcm_close(pcm);
    close(sock_fd);
    opus.encoder_destroy(enc);
    dlclose(opus.handle);
    dlclose(alsa.handle);
    return 0;
}
