/* SPDX-License-Identifier: MIT OR Apache-2.0 */
#define _POSIX_C_SOURCE 200809L
#include "capture_config.h"
#include "ipc_client.h"
#include "ipc_proto.h"
#include "metrics.h"

#include <assert.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>

uint64_t gs_monotonic_us(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000u + (uint64_t)ts.tv_nsec / 1000u;
}

static void test_header_roundtrip_and_bounds(void) {
    gs_ipc_header_t in = {
        .magic = GS_IPC_MAGIC,
        .version = GS_IPC_VERSION,
        .msg_type = GS_MSG_VIDEO_FRAME,
        .seq = 0x11223344u,
        .payload_len = 65536u
    };
    uint8_t wire[GS_IPC_HEADER_SIZE];
    gs_ipc_encode_header(wire, &in);

    gs_ipc_header_t out;
    assert(gs_ipc_decode_header(wire, GS_IPC_MAX_DATA_PAYLOAD, &out) == 0);
    assert(out.magic == GS_IPC_MAGIC);
    assert(out.version == GS_IPC_VERSION);
    assert(out.msg_type == GS_MSG_VIDEO_FRAME);
    assert(out.seq == 0x11223344u);
    assert(out.payload_len == 65536u);

    assert(gs_ipc_decode_header(wire, 1024u, &out) == -4);

    wire[0] ^= 0xFFu;
    assert(gs_ipc_decode_header(wire, GS_IPC_MAX_DATA_PAYLOAD, &out) == -2);

    gs_ipc_encode_header(wire, &in);
    wire[4] = 99u;
    assert(gs_ipc_decode_header(wire, GS_IPC_MAX_DATA_PAYLOAD, &out) == -3);
}

static void test_configure_status_signal_frame_roundtrip(void) {
    gs_ipc_configure_t cfg_in = {
        .codec = GS_CODEC_H265,
        .rc_mode = GS_RC_CBR,
        .low_latency = 1,
        .allow_hw_scale = 0,
        .width = 1920,
        .height = 1080,
        .fps = 60,
        .bitrate_kbps = 15000,
        .max_bitrate_kbps = 20000,
        .gop = 60,
        .capture_buffers = 3,
        .encoder_buffers = 3,
        .venc_channel = 0,
        .reserved = 0
    };
    uint8_t cbuf[GS_IPC_CONFIG_SIZE];
    gs_ipc_encode_configure(cbuf, &cfg_in);
    gs_ipc_configure_t cfg_out;
    assert(gs_ipc_decode_configure(cbuf, sizeof(cbuf), &cfg_out) == 0);
    assert(memcmp(&cfg_in, &cfg_out, sizeof(cfg_in)) == 0);

    gs_ipc_frame_meta_t fm_in = {
        .frame_seq = 42,
        .codec = GS_CODEC_H264,
        .is_keyframe = 1,
        .flags = GS_FRAME_FLAG_HAS_PARAM_SETS,
        .width = 1920,
        .height = 1080,
        .fps_milli = 60000,
        .reserved = 0,
        .pts_us = 9876543210ULL,
        .capture_us = 410,
        .encode_us = 3850,
        .data_len = 131072,
        .reserved2 = 0
    };
    uint8_t fbuf[GS_IPC_FRAME_META_SIZE];
    gs_ipc_encode_frame_meta(fbuf, &fm_in);
    gs_ipc_frame_meta_t fm_out;
    assert(gs_ipc_decode_frame_meta(fbuf, sizeof(fbuf), &fm_out) == 0);
    assert(fm_out.pts_us == fm_in.pts_us);
    assert(fm_out.data_len == 131072);
    assert(fm_out.is_keyframe == 1);
}

static void test_metrics_percentiles(void) {
    uint32_t samples[100];
    for (uint32_t i = 0; i < 100; i++) {
        samples[i] = (i + 1u) * 100u;
    }
    gs_percentile_us_t p = gs_metrics_percentiles(samples, 100);
    assert(p.p50 == 5000u);
    assert(p.p95 == 9500u);
    assert(p.p99 == 9900u);
    assert(p.max == 10000u);
}

/* Verify concurrent ACK + Event writes never interleave on the control socket. */
typedef struct {
    gs_ipc_client_t *cli;
    int count;
} writer_arg_t;

static void *ack_writer(void *p) {
    writer_arg_t *a = (writer_arg_t *)p;
    for (int i = 0; i < a->count; i++) {
        assert(gs_ipc_client_send_ack(a->cli, (uint32_t)(i + 1), 0, "ack_ok") == 0);
    }
    return NULL;
}

static void *evt_writer(void *p) {
    writer_arg_t *a = (writer_arg_t *)p;
    gs_ipc_signal_event_t ev;
    memset(&ev, 0, sizeof(ev));
    ev.locked = 1;
    ev.width = 1920;
    ev.height = 1080;
    ev.fps_milli = 60000;
    for (int i = 0; i < a->count; i++) {
        assert(gs_ipc_client_send_signal_evt(a->cli, &ev) == 0);
    }
    return NULL;
}

static void recv_exact_blocking(int fd, uint8_t *buf, size_t n) {
    size_t got = 0;
    while (got < n) {
        ssize_t r = recv(fd, buf + got, n - got, 0);
        assert(r > 0);
        got += (size_t)r;
    }
}

static void test_concurrent_ctrl_serialization(void) {
    int sv[2];
    assert(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0);

    gs_ipc_client_t cli;
    gs_ipc_client_init(&cli);
    assert(gs_ipc_client_attach_fds(&cli, sv[0], -1) == 0);

    writer_arg_t a = { .cli = &cli, .count = 50 };
    pthread_t t1, t2;
    assert(pthread_create(&t1, NULL, ack_writer, &a) == 0);
    assert(pthread_create(&t2, NULL, evt_writer, &a) == 0);

    int acks = 0, evts = 0;
    uint8_t raw_hdr[GS_IPC_HEADER_SIZE];
    uint8_t body[GS_IPC_MAX_CTRL_PAYLOAD];
    for (int i = 0; i < 100; i++) {
        recv_exact_blocking(sv[1], raw_hdr, sizeof(raw_hdr));
        gs_ipc_header_t hdr;
        assert(gs_ipc_decode_header(raw_hdr, GS_IPC_MAX_CTRL_PAYLOAD, &hdr) == 0);
        if (hdr.payload_len > 0) {
            recv_exact_blocking(sv[1], body, hdr.payload_len);
        }
        if (hdr.msg_type == GS_MSG_ACK) acks++;
        else if (hdr.msg_type == GS_MSG_EVT_SIGNAL) evts++;
        else assert(0 && "unexpected interleaved msg_type");
    }
    assert(acks == 50 && evts == 50);

    pthread_join(t1, NULL);
    pthread_join(t2, NULL);
    gs_ipc_client_close(&cli);
    close(sv[1]);
}

/* Verify stalled 2 MiB video write respects 25ms deadline instead of stalling 1000ms+. */
static void test_large_frame_backpressure_deadline(void) {
    int sv[2];
    assert(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0);
    int small_buf = 65536;
    (void)setsockopt(sv[0], SOL_SOCKET, SO_SNDBUF, &small_buf, sizeof(small_buf));
    (void)setsockopt(sv[1], SOL_SOCKET, SO_RCVBUF, &small_buf, sizeof(small_buf));

    gs_ipc_client_t cli;
    gs_ipc_client_init(&cli);
    assert(gs_ipc_client_attach_fds(&cli, -1, sv[0]) == 0);

    size_t big_len = 2u * 1024u * 1024u;
    uint8_t *big = (uint8_t *)malloc(big_len);
    assert(big != NULL);
    memset(big, 0x65, big_len);

    gs_ipc_frame_meta_t meta;
    memset(&meta, 0, sizeof(meta));
    meta.frame_seq = 1;
    meta.codec = GS_CODEC_H264;
    meta.is_keyframe = 1;
    meta.width = 1920;
    meta.height = 1080;
    meta.fps_milli = 60000;
    meta.data_len = (uint32_t)big_len;

    uint64_t t0 = gs_monotonic_us();
    int r = gs_ipc_client_send_video_frame(&cli, &meta, big, big_len, 25);
    uint64_t elapsed_ms = (gs_monotonic_us() - t0) / 1000u;

    /* Must fail/drop promptly within deadline (never 500-1000ms blocking stall) */
    assert(r != 0);
    assert(elapsed_ms < 200u);

    free(big);
    gs_ipc_client_close(&cli);
    close(sv[1]);
}

/* H7 regression: concurrent blocked recv_ctrl + failed event send wakes receiver cleanly without closing fd. */
typedef struct {
    gs_ipc_client_t *cli;
    int              recv_rc;
} recv_race_arg_t;

static void *blocked_recv_thread(void *p) {
    recv_race_arg_t *a = (recv_race_arg_t *)p;
    gs_ipc_header_t hdr;
    uint8_t buf[GS_IPC_MAX_CTRL_PAYLOAD];
    a->recv_rc = gs_ipc_client_recv_ctrl(a->cli, -1, 2000, &hdr, buf, sizeof(buf));
    return NULL;
}

static void test_concurrent_recv_and_failed_send_shutdown(void) {
    int sv[2];
    assert(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0);

    gs_ipc_client_t cli;
    gs_ipc_client_init(&cli);
    assert(gs_ipc_client_attach_fds(&cli, sv[0], -1) == 0);

    recv_race_arg_t arg = { .cli = &cli, .recv_rc = 99 };
    pthread_t t;
    assert(pthread_create(&t, NULL, blocked_recv_thread, &arg) == 0);

    struct timespec ts = { .tv_sec = 0, .tv_nsec = 30 * 1000 * 1000L };
    (void)nanosleep(&ts, NULL);

    /* Close peer so event send fails with EPIPE, triggering shutdown(SHUT_RDWR) without closing ctrl_fd */
    close(sv[1]);
    int send_rc = gs_ipc_client_send_error_evt(&cli, -5, 1, "peer_gone");
    assert(send_rc < 0);

    pthread_join(t, NULL);
    assert(arg.recv_rc < 0);
    assert(cli.ctrl_fd == sv[0]); /* fd stayed valid until explicit close after join */
    gs_ipc_client_close(&cli);
}

/* M3 regression: stop_fd immediately cancels a backpressured send well before a 2000ms deadline. */
static void *trigger_stop_pipe(void *p) {
    int wfd = *(int *)p;
    struct timespec ts = { .tv_sec = 0, .tv_nsec = 40 * 1000 * 1000L };
    (void)nanosleep(&ts, NULL);
    uint8_t b = 1;
    ssize_t r = write(wfd, &b, 1);
    (void)r;
    return NULL;
}

static void test_stop_fd_cancels_stalled_send(void) {
    int sv[2], sp[2];
    assert(socketpair(AF_UNIX, SOCK_STREAM, 0, sv) == 0);
    assert(pipe(sp) == 0);
    int small_buf = 32768;
    (void)setsockopt(sv[0], SOL_SOCKET, SO_SNDBUF, &small_buf, sizeof(small_buf));
    (void)setsockopt(sv[1], SOL_SOCKET, SO_RCVBUF, &small_buf, sizeof(small_buf));

    gs_ipc_client_t cli;
    gs_ipc_client_init(&cli);
    gs_ipc_client_set_stop_fd(&cli, sp[0]);
    assert(gs_ipc_client_attach_fds(&cli, -1, sv[0]) == 0);

    size_t big_len = 2u * 1024u * 1024u;
    uint8_t *big = (uint8_t *)malloc(big_len);
    assert(big != NULL);
    memset(big, 0x41, big_len);

    gs_ipc_frame_meta_t meta;
    memset(&meta, 0, sizeof(meta));
    meta.frame_seq = 1;
    meta.codec = GS_CODEC_H264;
    meta.data_len = (uint32_t)big_len;

    pthread_t t;
    assert(pthread_create(&t, NULL, trigger_stop_pipe, &sp[1]) == 0);

    uint64_t t0 = gs_monotonic_us();
    int r = gs_ipc_client_send_video_frame(&cli, &meta, big, big_len, 2000);
    uint64_t elapsed_ms = (gs_monotonic_us() - t0) / 1000u;

    pthread_join(t, NULL);
    assert(r < 0);
    assert(elapsed_ms < 500u);

    free(big);
    gs_ipc_client_close(&cli);
    close(sv[1]);
    close(sp[0]);
    close(sp[1]);
}

/* M12 regression: unmatched PTS (timing_valid=false) must NOT inject zero samples into percentiles. */
static void test_metrics_excludes_missing_timing(void) {
    gs_metrics_t m;
    gs_metrics_init(&m);
    uint64_t now = gs_monotonic_us();
    gs_metrics_record_frame(&m, true, 500, 3000, 3500, 10000, true, now);
    gs_metrics_record_frame(&m, false, 0, 0, 0, 10000, false, now + 16000);
    assert(m.frames_encoded == 2u);
    assert(m.sample_count == 1u);
    assert(m.timing_misses == 1u);
    gs_percentile_us_t p = gs_metrics_percentiles(m.pipe_samples, m.sample_count);
    assert(p.p50 == 3500u);
}

int main(void) {
    test_header_roundtrip_and_bounds();
    test_configure_status_signal_frame_roundtrip();
    test_metrics_percentiles();
    test_concurrent_ctrl_serialization();
    test_large_frame_backpressure_deadline();
    test_concurrent_recv_and_failed_send_shutdown();
    test_stop_fd_cancels_stalled_send();
    test_metrics_excludes_missing_timing();
    printf("test_ipc_proto: ALL PASSED\n");
    return 0;
}
