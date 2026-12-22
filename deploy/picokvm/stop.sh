#!/bin/sh
# SPDX-License-Identifier: MIT OR Apache-2.0
# Gracefully stop streamd and its owned stream-capture child.
# Fail-closed identity verification before EVERY signal (SIGTERM and SIGKILL):
#   - Requires root & verified root-owned non-symlink 0700 runtime dir + exclusive lock.
#   - Requires numeric PID, numeric START_TIME matching /proc/<pid>/stat, process UID == 0,
#     exact comm, readable /proc/<pid>/exe matching the pinned install path, AND readable
#     /proc/<pid>/fd with zero /dev/watchdog* descriptors.
#   - Refuses incomplete evidence, preserves PID file on refusal/failure, and propagates errors.

set -eu

if [ "$(id -u)" -ne 0 ]; then
    echo "ERROR: stop.sh must run as root." >&2
    exit 1
fi

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
STREAMD_EXE="${SCRIPT_DIR}/streamd"
CAPTURE_EXE="${SCRIPT_DIR}/stream-capture"

base="/run"
[ -d "$base" ] || base="/var/run"
RUNTIME_DIR="${base}/gamestream"
PIDFILE="${RUNTIME_DIR}/streamd.pid"

if [ -L "$RUNTIME_DIR" ]; then
    echo "ERROR: Refusing symlink runtime dir $RUNTIME_DIR" >&2
    exit 1
fi
if [ ! -d "$RUNTIME_DIR" ]; then
    echo "streamd is not running (runtime dir absent)."
    exit 0
fi
rdir_uid="$(stat -c '%u' "$RUNTIME_DIR" 2>/dev/null || ls -ldn "$RUNTIME_DIR" | awk '{print $3}')"
if [ "${rdir_uid:-999}" != "0" ]; then
    echo "ERROR: Runtime dir $RUNTIME_DIR is not owned by root (uid=${rdir_uid})." >&2
    exit 1
fi
chmod 0700 "$RUNTIME_DIR"

LOCK_DIR="${RUNTIME_DIR}/streamd.lock"
if ! mkdir "$LOCK_DIR" 2>/dev/null; then
    echo "ERROR: Another start/stop operation is in progress ($LOCK_DIR exists)." >&2
    exit 1
fi
trap 'rmdir "$LOCK_DIR" 2>/dev/null || true' EXIT

is_uint() {
    case "$1" in
        ''|*[!0-9]*) return 1 ;;
        *) return 0 ;;
    esac
}

proc_start_time() {
    sed 's/.*) //' "/proc/$1/stat" 2>/dev/null | awk '{print $20}' || true
}

proc_ppid() {
    awk '/^PPid:/ {print $2; exit}' "/proc/$1/status" 2>/dev/null || echo 0
}

proc_uid() {
    awk '/^Uid:/ {print $2; exit}' "/proc/$1/status" 2>/dev/null || true
}

check_no_watchdog() {
    pid="$1"
    if [ ! -d "/proc/${pid}/fd" ] || [ ! -r "/proc/${pid}/fd" ] || [ ! -x "/proc/${pid}/fd" ]; then
        echo "SAFETY REFUSAL: Cannot read /proc/${pid}/fd to verify watchdog absence." >&2
        return 1
    fi
    for fd in "/proc/${pid}/fd/"*; do
        [ -L "$fd" ] || continue
        link="$(readlink "$fd" 2>/dev/null || true)"
        case "$link" in
            /dev/watchdog|/dev/watchdog0)
                echo "SAFETY REFUSAL: PID $pid holds ${link}; refusing to signal!" >&2
                return 1
                ;;
        esac
    done
    return 0
}

verify_pid_identity() {
    pid="$1"
    expected_start="$2"
    expected_comm="$3"
    pinned_exe="$4"

    if ! is_uint "$pid" || ! is_uint "$expected_start"; then
        echo "SAFETY REFUSAL: Incomplete numeric PID/START_TIME record (pid='${pid}', start='${expected_start}')." >&2
        return 1
    fi
    [ -d "/proc/${pid}" ] || return 1

    check_no_watchdog "$pid" || return 1

    cur_uid="$(proc_uid "$pid")"
    if [ "$cur_uid" != "0" ]; then
        echo "SAFETY REFUSAL: PID $pid real UID is '${cur_uid:-unknown}', expected 0." >&2
        return 1
    fi

    cur_start="$(proc_start_time "$pid")"
    if ! is_uint "$cur_start" || [ "$cur_start" != "$expected_start" ]; then
        echo "SAFETY REFUSAL: PID $pid start time mismatch (cur='${cur_start}', saved='${expected_start}')." >&2
        return 1
    fi

    cur_comm="$(cat "/proc/${pid}/comm" 2>/dev/null || true)"
    if [ "$cur_comm" != "$expected_comm" ]; then
        echo "SAFETY REFUSAL: PID $pid comm is '${cur_comm}', expected '${expected_comm}'." >&2
        return 1
    fi

    cur_exe="$(readlink "/proc/${pid}/exe" 2>/dev/null || true)"
    if [ -z "$cur_exe" ]; then
        echo "SAFETY REFUSAL: Cannot read /proc/${pid}/exe; refusing to signal." >&2
        return 1
    fi
    if [ "$cur_exe" != "$pinned_exe" ] && [ "$cur_exe" != "${pinned_exe} (deleted)" ]; then
        echo "SAFETY REFUSAL: PID $pid exe is '${cur_exe}', expected pinned '${pinned_exe}'." >&2
        return 1
    fi
    return 0
}

saved_pid=""
saved_start=""
saved_exe=""
stop_failed=0

if [ -L "$PIDFILE" ]; then
    echo "ERROR: Refusing symlink PID file $PIDFILE" >&2
    exit 1
fi

if [ -f "$PIDFILE" ]; then
    p_uid="$(stat -c '%u' "$PIDFILE" 2>/dev/null || ls -ln "$PIDFILE" | awk '{print $3}')"
    if [ "${p_uid:-999}" != "0" ]; then
        echo "ERROR: Refusing non-root owned PID file $PIDFILE (uid=${p_uid})." >&2
        exit 1
    fi
    while IFS='=' read -r k v; do
        case "$k" in
            PID) saved_pid="$v" ;;
            START_TIME) saved_start="$v" ;;
            EXE) saved_exe="$v" ;;
        esac
    done < "$PIDFILE"

    if ! is_uint "$saved_pid" || ! is_uint "$saved_start"; then
        echo "ERROR: Incomplete or corrupt PID file $PIDFILE (PID='${saved_pid}', START_TIME='${saved_start}'); preserving file and refusing to signal." >&2
        exit 1
    fi
    if [ -n "$saved_exe" ] && [ "$saved_exe" != "$STREAMD_EXE" ] && [ "$saved_exe" != "${STREAMD_EXE} (deleted)" ]; then
        echo "ERROR: PID file EXE '${saved_exe}' does not match pinned '${STREAMD_EXE}'; refusing to signal." >&2
        exit 1
    fi

    if [ -d "/proc/${saved_pid}" ]; then
        if ! verify_pid_identity "$saved_pid" "$saved_start" "streamd" "$STREAMD_EXE"; then
            echo "ERROR: Refusing to signal unverified PID $saved_pid; preserving $PIDFILE." >&2
            exit 1
        fi

        echo "Stopping streamd (PID $saved_pid)..."
        if ! kill -TERM "$saved_pid"; then
            echo "ERROR: Failed to send SIGTERM to PID $saved_pid; preserving $PIDFILE." >&2
            exit 1
        fi

        i=0
        while [ "$i" -lt 10 ]; do
            [ -d "/proc/${saved_pid}" ] || break
            sleep 1
            i=$((i + 1))
        done

        if [ -d "/proc/${saved_pid}" ]; then
            if ! verify_pid_identity "$saved_pid" "$saved_start" "streamd" "$STREAMD_EXE"; then
                echo "ERROR: Identity re-check failed before SIGKILL on PID $saved_pid; preserving $PIDFILE." >&2
                exit 1
            fi
            echo "streamd did not exit in 10s; sending SIGKILL to verified PID $saved_pid"
            if ! kill -KILL "$saved_pid"; then
                echo "ERROR: Failed to send SIGKILL to PID $saved_pid; preserving $PIDFILE." >&2
                exit 1
            fi
            sleep 1
            if [ -d "/proc/${saved_pid}" ]; then
                echo "ERROR: PID $saved_pid still exists after SIGKILL; preserving $PIDFILE." >&2
                exit 1
            fi
        fi
    fi

    rm -f "$PIDFILE"
fi

# Clean up ONLY stream-capture children owned by this streamd instance (matching PPid == saved_pid,
# or reparented to init with IPC daemon flag --ctrl-sock). Never kill standalone --capture-test/--probe.
for p in /proc/[0-9]*; do
    cpid="${p#/proc/}"
    [ -r "$p/comm" ] || continue
    [ "$(cat "$p/comm" 2>/dev/null || true)" = "stream-capture" ] || continue
    cppid="$(proc_ppid "$cpid")"
    cmdline="$(tr '\0' ' ' < "$p/cmdline" 2>/dev/null || true)"
    owned=0
    if is_uint "$saved_pid" && [ "$cppid" = "$saved_pid" ]; then
        owned=1
    elif [ "$cppid" = "1" ]; then
        case "$cmdline" in
            *--ctrl-sock*) owned=1 ;;
        esac
    fi
    [ "$owned" -eq 1 ] || continue

    cstart="$(proc_start_time "$cpid")"
    if ! verify_pid_identity "$cpid" "$cstart" "stream-capture" "$CAPTURE_EXE"; then
        stop_failed=1
        continue
    fi
    echo "Stopping owned stream-capture (PID $cpid)..."
    if ! kill -TERM "$cpid"; then
        stop_failed=1
        continue
    fi
    sleep 1
    if [ -d "/proc/${cpid}" ]; then
        if verify_pid_identity "$cpid" "$cstart" "stream-capture" "$CAPTURE_EXE"; then
            if ! kill -KILL "$cpid"; then
                stop_failed=1
                continue
            fi
            sleep 1
        else
            stop_failed=1
            continue
        fi
    fi
    if [ -d "/proc/${cpid}" ]; then
        echo "ERROR: Owned stream-capture PID $cpid still alive." >&2
        stop_failed=1
    fi
done

if [ "$stop_failed" -ne 0 ]; then
    echo "ERROR: Failed to stop one or more owned stream-capture processes." >&2
    exit 1
fi

echo "streamd and owned stream-capture stopped."
