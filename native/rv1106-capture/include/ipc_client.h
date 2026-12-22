/* SPDX-License-Identifier: MIT OR Apache-2.0 */
#ifndef GS_RV1106_IPC_CLIENT_H
#define GS_RV1106_IPC_CLIENT_H

#include <pthread.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#include "ipc_proto.h"

typedef struct gs_ipc_client {
    int             ctrl_fd;       /* Immutable while worker threads run; closed only in gs_ipc_client_close */
    int             data_fd;       /* Immutable while worker threads run; closed only in gs_ipc_client_close */
    int             stop_fd;       /* Optional stop-only wakeup fd polled during blocking waits/sends */
    atomic_bool     ctrl_broken;
    atomic_bool     data_broken;
    pthread_mutex_t ctrl_tx_lock;
    bool            lock_inited;
    uint32_t        evt_seq;
    uint32_t        data_seq;
    uint64_t        data_send_drops;
} gs_ipc_client_t;

void gs_ipc_client_init(gs_ipc_client_t *cli);
void gs_ipc_client_set_stop_fd(gs_ipc_client_t *cli, int stop_fd);
int  gs_ipc_client_connect(gs_ipc_client_t *cli, const char *ctrl_path, const char *data_path, int timeout_ms);
/* Attach pre-connected sockets (used by socketpair unit tests). */
int  gs_ipc_client_attach_fds(gs_ipc_client_t *cli, int ctrl_fd, int data_fd);
void gs_ipc_client_close(gs_ipc_client_t *cli);

/* Receive one control command with bounded deadline and stop_fd cancellation.
 * Returns: 1=message read, 0=idle timeout/woken before any byte arrived, -1=disconnected/error/stalled partial read. */
int  gs_ipc_client_recv_ctrl(gs_ipc_client_t *cli, int wakeup_fd, int timeout_ms,
                             gs_ipc_header_t *hdr, uint8_t *payload_buf, size_t payload_cap);

int  gs_ipc_client_send_ack(gs_ipc_client_t *cli, uint32_t req_seq, int32_t status_code, const char *detail);
int  gs_ipc_client_send_status(gs_ipc_client_t *cli, uint32_t req_seq, const gs_ipc_status_t *st, bool is_event);
int  gs_ipc_client_send_signal_evt(gs_ipc_client_t *cli, const gs_ipc_signal_event_t *ev);
int  gs_ipc_client_send_error_evt(gs_ipc_client_t *cli, int32_t error_code, uint8_t fatal, const char *msg);

/* Send one encoded Annex-B video frame on the non-blocking data socket under one monotonic deadline
 * (interruptible by stop_fd).
 * Returns: 0=sent, 1=dropped cleanly at frame boundary (0 bytes written), -1=disconnected/canceled/stalled partial write. */
int  gs_ipc_client_send_video_frame(gs_ipc_client_t *cli,
                                    const gs_ipc_frame_meta_t *meta,
                                    const uint8_t *annexb_data,
                                    size_t annexb_len,
                                    int send_timeout_ms);

#endif /* GS_RV1106_IPC_CLIENT_H */
