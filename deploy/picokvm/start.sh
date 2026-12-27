#!/bin/sh
# SPDX-License-Identifier: MIT OR Apache-2.0
# Start streamd on Luckfox PicoKVM with authenticated root-owned 0700 runtime state
# and complete PID/start-time/UID/executable identity tracking.

set -eu

if [ "$(id -u)" -ne 0 ]; then
    echo "ERROR: start.sh must run as root." >&2
    exit 1
fi

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
CONFIG="${1:-$SCRIPT_DIR/streamd.toml}"

read_toml_section_str() {
    sec="$1"
    key="$2"
    default_val="$3"
    if [ -r "$CONFIG" ]; then
        raw_line="$(awk -v s="$sec" -v k="$key" '
            $0 ~ "^[ \t]*\\[" s "\\][ \t]*(#.*)?$" { in_sec=1; next }
            /^[ \t]*\[/ { in_sec=0 }
            in_sec && $0 ~ "^[ \t]*" k "[ \t]*=" { print $0; exit }
        ' "$CONFIG" 2>/dev/null || true)"
        if [ -n "$raw_line" ]; then
            val="$(printf '%s\n' "$raw_line" | sed -n 's/^[ \t]*[^=]*=[ \t]*"\([^"\\]*\)"[ \t]*\(#.*\)\{0,1\}$/\1/p')"
            if [ -z "$val" ]; then
                echo "ERROR: Unsupported TOML syntax for [${sec}].${key} in $CONFIG: $raw_line" >&2
                exit 1
            fi
            echo "$val"
            return 0
        fi
    fi
    echo "$default_val"
}

VIDEO_DEV="${VIDEO_DEV:-$(read_toml_section_str rv1106 video_device /dev/video0)}"
SUBDEV_DEV="${SUBDEV_DEV:-$(read_toml_section_str rv1106 subdev_device /dev/v4l-subdev2)}"
INPUT_SINK="${INPUT_SINK:-$(read_toml_section_str input sink log)}"

base="/run"
[ -d "$base" ] || base="/var/run"
RUNTIME_DIR="${base}/gamestream"
if [ -L "$RUNTIME_DIR" ]; then
    echo "ERROR: Refusing symlink runtime dir $RUNTIME_DIR" >&2
    exit 1
fi
if [ ! -d "$RUNTIME_DIR" ]; then
    umask 077
    mkdir -p "$RUNTIME_DIR"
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

PIDFILE="${RUNTIME_DIR}/streamd.pid"
LOGFILE="${RUNTIME_DIR}/streamd.log"
STREAMD_EXE="${SCRIPT_DIR}/streamd"

if [ -L "$PIDFILE" ] || [ -L "$LOGFILE" ]; then
    echo "ERROR: Refusing symlink PID/log file under $RUNTIME_DIR" >&2
    exit 1
fi

proc_start_time() {
    sed 's/.*) //' "/proc/$1/stat" 2>/dev/null | awk '{print $20}' || true
}

if [ ! -x "$STREAMD_EXE" ] || [ ! -x "$SCRIPT_DIR/stream-capture" ]; then
    echo "ERROR: streamd or stream-capture missing/not executable in $SCRIPT_DIR" >&2
    exit 1
fi

if [ -f "$PIDFILE" ]; then
    p_uid="$(stat -c '%u' "$PIDFILE" 2>/dev/null || ls -ln "$PIDFILE" | awk '{print $3}')"
    if [ "${p_uid:-999}" != "0" ]; then
        echo "ERROR: Refusing non-root owned PID file $PIDFILE (uid=${p_uid})." >&2
        exit 1
    fi
    old_pid=""
    old_start=""
    while IFS='=' read -r k v; do
        case "$k" in
            PID) old_pid="$v" ;;
            START_TIME) old_start="$v" ;;
        esac
    done < "$PIDFILE"
    case "$old_pid:$old_start" in
        [0-9]*:[0-9]*)
            if kill -0 "$old_pid" 2>/dev/null; then
                cur_start="$(proc_start_time "$old_pid")"
                cur_comm="$(cat "/proc/${old_pid}/comm" 2>/dev/null || true)"
                cur_exe="$(readlink "/proc/${old_pid}/exe" 2>/dev/null || true)"
                if [ "$cur_start" = "$old_start" ] && [ "$cur_comm" = "streamd" ] && \
                   { [ "$cur_exe" = "$STREAMD_EXE" ] || [ "$cur_exe" = "${STREAMD_EXE} (deleted)" ]; }; then
                    echo "streamd is already running (PID $old_pid)."
                    exit 0
                fi
            fi
            ;;
    esac
    rm -f "$PIDFILE"
fi

# Verify BOTH configured video_device and subdev_device are currently free (single-fork scan)
for dev in "$VIDEO_DEV" "$SUBDEV_DEV"; do
    holder_pid="$(ls -l /proc/[0-9]*/fd 2>/dev/null | awk -v target="$dev" '
        /^\/proc\/[0-9]+\/fd:/ {
            pid = $1
            sub(/^\/proc\//, "", pid)
            sub(/\/fd:$/, "", pid)
            next
        }
        {
            idx = index($0, " -> ")
            if (idx > 0 && substr($0, idx + 4) == target) {
                print pid
                exit
            }
        }
    ')"
    if [ -n "$holder_pid" ]; then
        comm="$(cat "/proc/${holder_pid}/comm" 2>/dev/null || echo unknown)"
        echo "ERROR: $dev is currently held by PID ${holder_pid} ($comm)." >&2
        echo "Run $SCRIPT_DIR/takeover.sh first." >&2
        exit 1
    fi
done

if [ "$INPUT_SINK" = "usb-gadget" ] && [ -x "$SCRIPT_DIR/usb-gamepad.sh" ]; then
    "$SCRIPT_DIR/usb-gamepad.sh" enable
fi

mkdir -p "$SCRIPT_DIR/data"
cd "$SCRIPT_DIR"

export LD_LIBRARY_PATH="/oem/usr/lib:/oem/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"

echo "Starting streamd with config: $CONFIG"
umask 077
nohup "$STREAMD_EXE" --config "$CONFIG" >> "$LOGFILE" 2>&1 </dev/null &
pid=$!

sleep 1
if ! kill -0 "$pid" 2>/dev/null; then
    echo "ERROR: streamd exited immediately. Recent log:" >&2
    tail -n 30 "$LOGFILE" >&2 || true
    exit 1
fi

start_time="$(proc_start_time "$pid")"
exe_real="$(readlink "/proc/${pid}/exe" 2>/dev/null || true)"
case "$start_time" in
    ''|*[!0-9]*)
        echo "ERROR: Failed to record numeric process start time for PID $pid." >&2
        exit 1
        ;;
esac
if [ -z "$exe_real" ]; then
    echo "ERROR: Failed to resolve /proc/${pid}/exe for PID $pid." >&2
    exit 1
fi

umask 077
printf 'PID=%s\nSTART_TIME=%s\nUID=0\nEXE=%s\n' "$pid" "$start_time" "$exe_real" > "${PIDFILE}.tmp"
mv "${PIDFILE}.tmp" "$PIDFILE"

echo "streamd started (PID $pid). Logs: $LOGFILE"
echo "Note: For first-time Moonlight PIN pairing, run foreground ('./streamd --config ./streamd.toml') or enable loopback management_port + SSH port forwarding."
