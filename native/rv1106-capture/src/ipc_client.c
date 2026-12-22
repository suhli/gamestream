/* SPDX-License-Identifier: MIT OR Apache-2.0 */
#define _POSIX_C_SOURCE 200809L

#include "ipc_client.h"
#include "capture_config.h"

#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/uio.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

static void sleep_ms(int ms) {
    struct timespec ts;
    ts.tv_sec = ms / 1000;
    ts.tv_nsec = (long)(ms % 1000) * 1000000L;
    (void)nanosleep(&ts, NULL);
}

static int set_nonblocking_and_cloexec(int fd) {
    int fl = fcntl(fd, F_GETFL, 0);
    if (fl < 0 || fcntl(fd, F_SETFL, fl | O_NONBLOCK) < 0) {
        return -1;
    }
    int fdfl = fcntl(fd, F_GETFD, 0);
    if (fdfl >= 0) {
        (void)fcntl(fd, F_SETFD, fdfl | FD_CLOEXEC);
    }
    return 0;
}

static int connect_unix_stream(const char *path, int stop_fd, int timeout_ms) {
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

    uint64_t deadline = gs_monotonic_us() + (uint64_t)(timeout_ms > 0 ? timeout_ms : 1000) * 1000u;

    for (;;) {
        if (gs_monotonic_us() >= deadline) {
            errno = ETIMEDOUT;
            return -1;
        }
        int fd = socket(AF_UNIX, SOCK_STREAM, 0);
        if (fd < 0) {
            return -1;
        }
        /* Set O_NONBLOCK + FD_CLOEXEC BEFORE connect() so connect() is never unboundedly blocking. */
        if (set_nonblocking_and_cloexec(fd) != 0) {
            int err = errno;
            close(fd);
            errno = err;
            return -1;
        }

        int rc = connect(fd, (struct sockaddr *)&addr, sizeof(addr));
        if (rc == 0) {
            int sndbuf = 512 * 1024;
            (void)setsockopt(fd, SOL_SOCKET, SO_SNDBUF, &sndbuf, sizeof(sndbuf));
            return fd;
        }
        int err = errno;
        if (err == EINPROGRESS) {
            for (;;) {
                uint64_t now = gs_monotonic_us();
                if (now >= deadline) {
                    close(fd);
                    errno = ETIMEDOUT;
                    return -1;
                }
                int rem_ms = (int)((deadline - now + 999u) / 1000u);
                if (rem_ms < 1) rem_ms = 1;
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
                int pr = poll(pfds, nfds, rem_ms);
                if (pr < 0 && errno == EINTR) {
                    continue;
                }
                if (pr <= 0 || (nfds == 2 && (pfds[1].revents & POLLIN))) {
                    close(fd);
                    errno = (nfds == 2 && (pfds[1].revents & POLLIN)) ? ECANCELED : ETIMEDOUT;
                    return -1;
                }
                int so_err = 0;
                socklen_t slen = sizeof(so_err);
                if (getsockopt(fd, SOL_SOCKET, SO_ERROR, &so_err, &slen) == 0 && so_err == 0) {
                    int sndbuf = 512 * 1024;
                    (void)setsockopt(fd, SOL_SOCKET, SO_SNDBUF, &sndbuf, sizeof(sndbuf));
                    return fd;
                }
                err = (so_err != 0) ? so_err : ECONNREFUSED;
                break;
            }
        }
        close(fd);
        if (err == EINTR) {
            continue;
        }
        if ((err == ENOENT || err == ECONNREFUSED || err == EAGAIN) && gs_monotonic_us() < deadline) {
            if (stop_fd >= 0) {
                struct pollfd sp = { .fd = stop_fd, .events = POLLIN, .revents = 0 };
                if (poll(&sp, 1, 20) > 0 && (sp.revents & POLLIN)) {
                    errno = ECANCELED;
                    return -1;
                }
            } else {
                sleep_ms(20);
            }
            continue;
        }
        errno = err;
        return -1;
    }
}

/* Vectored non-blocking send with a single monotonic deadline covering poll, progress, EINTR,
 * AND explicit stop_fd cancellation.
 * Returns:
 *   0  -> all bytes sent
 *   1  -> boundary backpressure (0 bytes written before deadline; framing intact)
 *  -1  -> fatal error, canceled, or stalled mid-message partial write
 */
static int send_iov_deadline(int fd, int stop_fd, struct iovec *iov, int iovcnt, uint64_t deadline_us) {
    size_t total = 0;
    for (int i = 0; i < iovcnt; i++) {
        total += iov[i].iov_len;
    }
    size_t sent = 0;
    int idx = 0;

    while (sent < total) {
        if (stop_fd >= 0) {
            struct pollfd sp = { .fd = stop_fd, .events = POLLIN, .revents = 0 };
            if (poll(&sp, 1, 0) > 0 && (sp.revents & POLLIN)) {
                errno = ECANCELED;
                return -1;
            }
        }
        uint64_t now = gs_monotonic_us();
        if (now >= deadline_us) {
            errno = ETIMEDOUT;
            return (sent == 0u) ? 1 : -1;
        }

        struct msghdr msg;
        memset(&msg, 0, sizeof(msg));
        msg.msg_iov = &iov[idx];
        msg.msg_iovlen = (size_t)(iovcnt - idx);

        ssize_t n = sendmsg(fd, &msg, MSG_NOSIGNAL | MSG_DONTWAIT);
        if (n > 0) {
            sent += (size_t)n;
            size_t adv = (size_t)n;
            while (idx < iovcnt && adv >= iov[idx].iov_len) {
                adv -= iov[idx].iov_len;
                idx++;
            }
            if (idx < iovcnt && adv > 0u) {
                iov[idx].iov_base = (uint8_t *)iov[idx].iov_base + adv;
                iov[idx].iov_len -= adv;
            }
            continue;
        }
        if (n < 0 && errno == EINTR) {
            continue;
        }
        if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK)) {
            now = gs_monotonic_us();
            if (now >= deadline_us) {
                errno = ETIMEDOUT;
                return (sent == 0u) ? 1 : -1;
            }
            int rem_ms = (int)((deadline_us - now + 999u) / 1000u);
            if (rem_ms < 1) rem_ms = 1;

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
            int pr = poll(pfds, nfds, rem_ms);
            if (pr < 0) {
                if (errno == EINTR) continue;
                return -1;
            }
            if (pr == 0) {
                errno = ETIMEDOUT;
                return (sent == 0u) ? 1 : -1;
            }
            if (nfds == 2 && (pfds[1].revents & POLLIN)) {
                errno = ECANCELED;
                return -1;
            }
            if (pfds[0].revents & (POLLERR | POLLHUP | POLLNVAL)) {
                errno = EPIPE;
                return -1;
            }
            continue;
        }
        return -1;
    }
    return 0;
}

/* Non-blocking exact read with single monotonic deadline and stop_fd cancellation. */
static int read_exact_deadline(int fd, int stop_fd, uint8_t *buf, size_t len, uint64_t deadline_us) {
    size_t got = 0;
    while (got < len) {
        uint64_t now = gs_monotonic_us();
        if (now >= deadline_us) {
            errno = ETIMEDOUT;
            return -1;
        }
        ssize_t n = recv(fd, buf + got, len - got, MSG_DONTWAIT);
        if (n > 0) {
            got += (size_t)n;
            continue;
        }
        if (n == 0) {
            errno = ECONNRESET;
            return -1;
        }
        if (errno == EINTR) {
            continue;
        }
        if (errno == EAGAIN || errno == EWOULDBLOCK) {
            now = gs_monotonic_us();
            if (now >= deadline_us) {
                errno = ETIMEDOUT;
                return -1;
            }
            int rem_ms = (int)((deadline_us - now + 999u) / 1000u);
            if (rem_ms < 1) rem_ms = 1;

            struct pollfd pfds[2];
            nfds_t nfds = 1;
            pfds[0].fd = fd;
            pfds[0].events = POLLIN;
            pfds[0].revents = 0;
            if (stop_fd >= 0) {
                pfds[1].fd = stop_fd;
                pfds[1].events = POLLIN;
                pfds[1].revents = 0;
                nfds = 2;
            }
            int pr = poll(pfds, nfds, rem_ms);
            if (pr < 0) {
                if (errno == EINTR) continue;
                return -1;
            }
            if (pr == 0) {
                errno = ETIMEDOUT;
                return -1;
            }
            if (nfds == 2 && (pfds[1].revents & POLLIN)) {
                errno = ECANCELED;
                return -1;
            }
            if ((pfds[0].revents & (POLLERR | POLLHUP | POLLNVAL)) && !(pfds[0].revents & POLLIN)) {
                errno = ECONNRESET;
                return -1;
            }
            continue;
        }
        return -1;
    }
    return 0;
}

void gs_ipc_client_init(gs_ipc_client_t *cli) {
    memset(cli, 0, sizeof(*cli));
    cli->ctrl_fd = -1;
    cli->data_fd = -1;
    cli->stop_fd = -1;
    atomic_init(&cli->ctrl_broken, false);
    atomic_init(&cli->data_broken, false);
    pthread_mutex_init(&cli->ctrl_tx_lock, NULL);
    cli->lock_inited = true;
}

void gs_ipc_client_set_stop_fd(gs_ipc_client_t *cli, int stop_fd) {
    if (cli) {
        cli->stop_fd = stop_fd;
    }
}

int gs_ipc_client_attach_fds(gs_ipc_client_t *cli, int ctrl_fd, int data_fd) {
    if (ctrl_fd >= 0 && set_nonblocking_and_cloexec(ctrl_fd) != 0) {
        return -1;
    }
    if (data_fd >= 0 && set_nonblocking_and_cloexec(data_fd) != 0) {
        return -1;
    }
    cli->ctrl_fd = ctrl_fd;
    cli->data_fd = data_fd;
    atomic_store(&cli->ctrl_broken, false);
    atomic_store(&cli->data_broken, false);
    return 0;
}

int gs_ipc_client_connect(gs_ipc_client_t *cli, const char *ctrl_path, const char *data_path, int timeout_ms) {
    if (cli->ctrl_fd >= 0) { close(cli->ctrl_fd); cli->ctrl_fd = -1; }
    if (cli->data_fd >= 0) { close(cli->data_fd); cli->data_fd = -1; }
    atomic_store(&cli->ctrl_broken, false);
    atomic_store(&cli->data_broken, false);

    cli->ctrl_fd = connect_unix_stream(ctrl_path, cli->stop_fd, timeout_ms);
    if (cli->ctrl_fd < 0) {
        return -1;
    }
    cli->data_fd = connect_unix_stream(data_path, cli->stop_fd, timeout_ms);
    if (cli->data_fd < 0) {
        int err = errno;
        close(cli->ctrl_fd);
        cli->ctrl_fd = -1;
        errno = err;
        return -1;
    }
    return 0;
}

/* Must be called only after all worker threads using cli have joined. */
void gs_ipc_client_close(gs_ipc_client_t *cli) {
    if (cli->lock_inited) {
        pthread_mutex_lock(&cli->ctrl_tx_lock);
    }
    atomic_store(&cli->ctrl_broken, true);
    atomic_store(&cli->data_broken, true);
    if (cli->ctrl_fd >= 0) {
        close(cli->ctrl_fd);
        cli->ctrl_fd = -1;
    }
    if (cli->lock_inited) {
        pthread_mutex_unlock(&cli->ctrl_tx_lock);
    }
    if (cli->data_fd >= 0) {
        close(cli->data_fd);
        cli->data_fd = -1;
    }
    if (cli->lock_inited) {
        pthread_mutex_destroy(&cli->ctrl_tx_lock);
        cli->lock_inited = false;
    }
}

int gs_ipc_client_recv_ctrl(gs_ipc_client_t *cli, int wakeup_fd, int timeout_ms,
                            gs_ipc_header_t *hdr, uint8_t *payload_buf, size_t payload_cap) {
    int fd = cli->ctrl_fd;
    if (fd < 0 || atomic_load(&cli->ctrl_broken)) {
        return -1;
    }

    int eff_wake = (wakeup_fd >= 0) ? wakeup_fd : cli->stop_fd;
    uint64_t wait_deadline = gs_monotonic_us() + (uint64_t)(timeout_ms > 0 ? timeout_ms : 1) * 1000u;

    for (;;) {
        if (atomic_load(&cli->ctrl_broken)) {
            return -1;
        }
        uint64_t now = gs_monotonic_us();
        if (now >= wait_deadline) {
            return 0;
        }
        int rem_ms = (int)((wait_deadline - now + 999u) / 1000u);
        if (rem_ms < 1) rem_ms = 1;

        struct pollfd pfds[2];
        nfds_t nfds = 1;
        pfds[0].fd = fd;
        pfds[0].events = POLLIN;
        pfds[0].revents = 0;
        if (eff_wake >= 0) {
            pfds[1].fd = eff_wake;
            pfds[1].events = POLLIN;
            pfds[1].revents = 0;
            nfds = 2;
        }

        int pr = poll(pfds, nfds, rem_ms);
        if (pr < 0) {
            if (errno == EINTR) continue;
            return -1;
        }
        if (pr == 0) {
            return 0;
        }
        if (nfds == 2 && (pfds[1].revents & POLLIN)) {
            return 0;
        }
        if ((pfds[0].revents & (POLLERR | POLLHUP | POLLNVAL)) && !(pfds[0].revents & POLLIN)) {
            return -1;
        }
        break;
    }

    /* Single bounded deadline for reading the entire control message once bytes arrive */
    uint64_t msg_deadline = gs_monotonic_us() + 1000u * 1000u;
    uint8_t raw_hdr[GS_IPC_HEADER_SIZE];
    if (read_exact_deadline(fd, eff_wake, raw_hdr, sizeof(raw_hdr), msg_deadline) != 0) {
        return -1;
    }
    if (gs_ipc_decode_header(raw_hdr, GS_IPC_MAX_CTRL_PAYLOAD, hdr) != 0) {
        return -1;
    }
    if (hdr->payload_len > payload_cap) {
        return -1;
    }
    if (hdr->payload_len > 0u) {
        if (read_exact_deadline(fd, eff_wake, payload_buf, hdr->payload_len, msg_deadline) != 0) {
            return -1;
        }
    }
    return 1;
}

/* Serialized whole-message control send.
 * On failure, marks ctrl_broken and calls shutdown(SHUT_RDWR) WITHOUT closing ctrl_fd, so a
 * concurrent receiver thread never races on fd lifetime or fd reuse (close happens once after join). */
static int send_ctrl_msg(gs_ipc_client_t *cli, uint16_t msg_type, uint32_t seq,
                         bool auto_evt_seq, const uint8_t *payload, uint32_t payload_len) {
    if (!cli->lock_inited) {
        return -1;
    }
    pthread_mutex_lock(&cli->ctrl_tx_lock);
    if (cli->ctrl_fd < 0 || atomic_load(&cli->ctrl_broken)) {
        pthread_mutex_unlock(&cli->ctrl_tx_lock);
        return -1;
    }

    gs_ipc_header_t hdr;
    hdr.magic = GS_IPC_MAGIC;
    hdr.version = GS_IPC_VERSION;
    hdr.msg_type = msg_type;
    hdr.seq = auto_evt_seq ? ++cli->evt_seq : seq;
    hdr.payload_len = payload_len;

    uint8_t raw_hdr[GS_IPC_HEADER_SIZE];
    gs_ipc_encode_header(raw_hdr, &hdr);

    struct iovec iov[2];
    int iovcnt = 1;
    iov[0].iov_base = raw_hdr;
    iov[0].iov_len  = sizeof(raw_hdr);
    if (payload_len > 0u && payload) {
        iov[1].iov_base = (void *)payload;
        iov[1].iov_len  = payload_len;
        iovcnt = 2;
    }

    uint64_t deadline = gs_monotonic_us() + 500u * 1000u;
    int r = send_iov_deadline(cli->ctrl_fd, cli->stop_fd, iov, iovcnt, deadline);
    if (r != 0) {
        atomic_store(&cli->ctrl_broken, true);
        (void)shutdown(cli->ctrl_fd, SHUT_RDWR);
        pthread_mutex_unlock(&cli->ctrl_tx_lock);
        return -1;
    }
    pthread_mutex_unlock(&cli->ctrl_tx_lock);
    return 0;
}

int gs_ipc_client_send_ack(gs_ipc_client_t *cli, uint32_t req_seq, int32_t status_code, const char *detail) {
    uint8_t buf[512];
    size_t n = gs_ipc_encode_ack(buf, sizeof(buf), status_code, detail);
    return send_ctrl_msg(cli, GS_MSG_ACK, req_seq, false, buf, (uint32_t)n);
}

int gs_ipc_client_send_status(gs_ipc_client_t *cli, uint32_t req_seq, const gs_ipc_status_t *st, bool is_event) {
    uint8_t buf[GS_IPC_STATUS_SIZE];
    gs_ipc_encode_status(buf, st);
    uint16_t type = is_event ? GS_MSG_EVT_STATS : GS_MSG_STATUS;
    return send_ctrl_msg(cli, type, req_seq, is_event, buf, sizeof(buf));
}

int gs_ipc_client_send_signal_evt(gs_ipc_client_t *cli, const gs_ipc_signal_event_t *ev) {
    uint8_t buf[GS_IPC_SIGNAL_SIZE];
    gs_ipc_encode_signal(buf, ev);
    return send_ctrl_msg(cli, GS_MSG_EVT_SIGNAL, 0, true, buf, sizeof(buf));
}

int gs_ipc_client_send_error_evt(gs_ipc_client_t *cli, int32_t error_code, uint8_t fatal, const char *msg) {
    uint8_t buf[512];
    size_t n = gs_ipc_encode_error_evt(buf, sizeof(buf), error_code, fatal, msg);
    return send_ctrl_msg(cli, GS_MSG_EVT_ERROR, 0, true, buf, (uint32_t)n);
}

int gs_ipc_client_send_video_frame(gs_ipc_client_t *cli,
                                   const gs_ipc_frame_meta_t *meta,
                                   const uint8_t *annexb_data,
                                   size_t annexb_len,
                                   int send_timeout_ms) {
    if (cli->data_fd < 0 || atomic_load(&cli->data_broken) || !meta || !annexb_data || annexb_len == 0u) {
        return -1;
    }
    if (annexb_len > (GS_IPC_MAX_DATA_PAYLOAD - GS_IPC_FRAME_META_SIZE)) {
        cli->data_send_drops++;
        return 1;
    }

    int eff_ms = (send_timeout_ms > 0) ? send_timeout_ms : 25;
    uint64_t deadline = gs_monotonic_us() + (uint64_t)eff_ms * 1000u;

    gs_ipc_header_t hdr;
    hdr.magic = GS_IPC_MAGIC;
    hdr.version = GS_IPC_VERSION;
    hdr.msg_type = GS_MSG_VIDEO_FRAME;
    hdr.seq = ++cli->data_seq;
    hdr.payload_len = (uint32_t)(GS_IPC_FRAME_META_SIZE + annexb_len);

    uint8_t raw_hdr[GS_IPC_HEADER_SIZE];
    uint8_t raw_meta[GS_IPC_FRAME_META_SIZE];
    gs_ipc_encode_header(raw_hdr, &hdr);
    gs_ipc_encode_frame_meta(raw_meta, meta);

    struct iovec iov[3];
    iov[0].iov_base = raw_hdr;
    iov[0].iov_len  = sizeof(raw_hdr);
    iov[1].iov_base = raw_meta;
    iov[1].iov_len  = sizeof(raw_meta);
    iov[2].iov_base = (void *)annexb_data;
    iov[2].iov_len  = annexb_len;

    int r = send_iov_deadline(cli->data_fd, cli->stop_fd, iov, 3, deadline);
    if (r == 1) {
        cli->data_send_drops++;
        return 1;
    }
    if (r < 0) {
        atomic_store(&cli->data_broken, true);
        (void)shutdown(cli->data_fd, SHUT_RDWR);
        return -1;
    }
    return 0;
}
