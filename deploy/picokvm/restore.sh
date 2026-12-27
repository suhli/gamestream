#!/bin/sh
# SPDX-License-Identifier: MIT OR Apache-2.0
# Stop GameStream (only if active & verified) and restore the original vendor PicoKVM service.
# Validates root-owned runtime dir, takeover state, optional --op-id ownership, and init script
# BEFORE touching any running processes, and removes state ONLY after verifying restoration.

set -eu

if [ "$(id -u)" -ne 0 ]; then
    echo "ERROR: restore.sh must run as root." >&2
    exit 1
fi

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
EXPECTED_OP_ID=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        --op-id)
            shift
            EXPECTED_OP_ID="${1:-}"
            ;;
        *)
            echo "ERROR: Unknown argument: $1" >&2
            exit 1
            ;;
    esac
    shift
done

base="/run"
[ -d "$base" ] || base="/var/run"
RUNTIME_DIR="${base}/gamestream"
STATE_FILE="${RUNTIME_DIR}/takeover.state"

if [ -L "$RUNTIME_DIR" ] || [ -L "$STATE_FILE" ]; then
    echo "ERROR: Refusing symlink runtime/state path under $RUNTIME_DIR" >&2
    exit 1
fi

if [ ! -d "$RUNTIME_DIR" ]; then
    if [ -n "$EXPECTED_OP_ID" ]; then
        echo "No takeover state recorded for operation ${EXPECTED_OP_ID}; nothing to restore."
        exit 0
    fi
    echo "ERROR: Runtime directory $RUNTIME_DIR does not exist; no takeover state to restore." >&2
    exit 1
fi

rdir_uid="$(stat -c '%u' "$RUNTIME_DIR" 2>/dev/null || ls -ldn "$RUNTIME_DIR" | awk '{print $3}')"
if [ "${rdir_uid:-999}" != "0" ]; then
    echo "ERROR: Runtime dir $RUNTIME_DIR is not owned by root (uid=${rdir_uid})." >&2
    exit 1
fi
chmod 0700 "$RUNTIME_DIR"

LOCK_DIR="${RUNTIME_DIR}/op.lock"
if ! mkdir "$LOCK_DIR" 2>/dev/null; then
    echo "ERROR: Another takeover/restore operation is in progress ($LOCK_DIR exists)." >&2
    exit 1
fi
trap 'rmdir "$LOCK_DIR" 2>/dev/null || true' EXIT

# 1. Validate state file existence & ownership BEFORE stopping anything
if [ ! -f "$STATE_FILE" ]; then
    if [ -n "$EXPECTED_OP_ID" ]; then
        echo "No takeover state recorded for operation ${EXPECTED_OP_ID}; leaving existing services untouched."
        exit 0
    fi
    echo "ERROR: No takeover state file found at $STATE_FILE." >&2
    echo "Refusing to guess which vendor service to start. Inspect /etc/init.d/ manually if needed." >&2
    exit 1
fi

owner_uid="$(stat -c '%u' "$STATE_FILE" 2>/dev/null || ls -ln "$STATE_FILE" | awk '{print $3}')"
if [ "${owner_uid:-999}" != "0" ]; then
    echo "ERROR: Refusing non-root owned takeover state file ($STATE_FILE, uid=${owner_uid})." >&2
    exit 1
fi

OP_ID=""
TAKEOVER_MODE=""
TAKEOVER_STATUS=""
INIT_SCRIPT=""
RKLUNCH_SCRIPT=""
SUPERVISOR_EXE=""
WDOG_FEEDER_PID=""
WDOG_FEEDER_START=""
while IFS='=' read -r k v; do
    case "$k" in
        OP_ID)             OP_ID="$v" ;;
        TAKEOVER_MODE)     TAKEOVER_MODE="$v" ;;
        TAKEOVER_STATUS)   TAKEOVER_STATUS="$v" ;;
        INIT_SCRIPT)       INIT_SCRIPT="$v" ;;
        RKLUNCH_SCRIPT)    RKLUNCH_SCRIPT="$v" ;;
        SUPERVISOR_EXE)    SUPERVISOR_EXE="$v" ;;
        WDOG_FEEDER_PID)   WDOG_FEEDER_PID="$v" ;;
        WDOG_FEEDER_START) WDOG_FEEDER_START="$v" ;;
    esac
done < "$STATE_FILE"

if [ -n "$EXPECTED_OP_ID" ] && [ "$OP_ID" != "$EXPECTED_OP_ID" ]; then
    echo "Takeover state belongs to operation '${OP_ID:-unknown}' (not '${EXPECTED_OP_ID}'); leaving existing services untouched."
    exit 0
fi

echo "=== Restoring Vendor PicoKVM Service (op=${OP_ID:-manual}, status=${TAKEOVER_STATUS:-unknown}) ==="

if [ "$TAKEOVER_MODE" = "already_free" ]; then
    echo "Vendor KVM was not running prior to takeover (already_free); leaving vendor service stopped."
    rm -f "$STATE_FILE"
    exit 0
fi

if [ "$TAKEOVER_MODE" = "init_script" ]; then
    if [ -z "$INIT_SCRIPT" ] || [ -z "$SUPERVISOR_EXE" ]; then
        echo "ERROR: Invalid takeover state (mode='${TAKEOVER_MODE}', init='${INIT_SCRIPT}', exe='${SUPERVISOR_EXE}')." >&2
        exit 1
    fi

    # Restrict init script strictly to root-owned /etc/init.d/S* non-symlink executable
    case "$INIT_SCRIPT" in
        /etc/init.d/S*) ;;
        *)
            echo "ERROR: Refusing untrusted init script path: $INIT_SCRIPT" >&2
            exit 1
            ;;
    esac

    if [ -L "$INIT_SCRIPT" ] || [ ! -f "$INIT_SCRIPT" ] || [ ! -x "$INIT_SCRIPT" ]; then
        echo "ERROR: Saved init script is missing, symlinked, or not executable: $INIT_SCRIPT" >&2
        exit 1
    fi
    init_uid="$(stat -c '%u' "$INIT_SCRIPT" 2>/dev/null || ls -ln "$INIT_SCRIPT" | awk '{print $3}')"
    if [ "${init_uid:-999}" != "0" ]; then
        echo "ERROR: Refusing non-root owned init script $INIT_SCRIPT (uid=${init_uid})." >&2
        exit 1
    fi
elif [ "$TAKEOVER_MODE" = "rklunch_app" ]; then
    if [ "$RKLUNCH_SCRIPT" != "/oem/usr/bin/RkLunch.sh" ] || [ -L "$RKLUNCH_SCRIPT" ] || [ ! -f "$RKLUNCH_SCRIPT" ]; then
        echo "ERROR: Refusing untrusted or missing RkLunch script: '${RKLUNCH_SCRIPT}'." >&2
        exit 1
    fi
    case "$SUPERVISOR_EXE" in
        /userdata/picokvm/bin/*|/usr/bin/*) ;;
        *)
            echo "ERROR: Refusing untrusted supervisor executable path: '${SUPERVISOR_EXE}'." >&2
            exit 1
            ;;
    esac
    if [ -L "$SUPERVISOR_EXE" ] || [ ! -f "$SUPERVISOR_EXE" ] || [ ! -x "$SUPERVISOR_EXE" ]; then
        echo "ERROR: Saved supervisor executable is missing, symlinked, or not executable: $SUPERVISOR_EXE" >&2
        exit 1
    fi
    if ! sed 's/#.*$//' "$RKLUNCH_SCRIPT" 2>/dev/null | grep -qE "(^|[^A-Za-z0-9_/-])${SUPERVISOR_EXE}([^A-Za-z0-9_.-]|$)"; then
        echo "ERROR: $RKLUNCH_SCRIPT no longer references $SUPERVISOR_EXE; refusing blind restart." >&2
        exit 1
    fi
else
    echo "ERROR: Invalid takeover state (mode='${TAKEOVER_MODE}', init='${INIT_SCRIPT}', exe='${SUPERVISOR_EXE}')." >&2
    exit 1
fi

# 2. Stop GameStream ONLY if our verified streamd PID file exists, and propagate any error
if [ -f "${RUNTIME_DIR}/streamd.pid" ] && [ -x "$SCRIPT_DIR/stop.sh" ]; then
    "$SCRIPT_DIR/stop.sh"
fi

# 2.25 Restore original vendor USB gadget if usb-gamepad.sh switched it at runtime
if [ -f "${RUNTIME_DIR}/usb_gadget.state" ] && [ -x "$SCRIPT_DIR/usb-gamepad.sh" ]; then
    "$SCRIPT_DIR/usb-gamepad.sh" restore
fi

# 2.5 Release handoff watchdog feeder (graceful SIGTERM only) right before starting vendor supervisor
proc_start_time() {
    sed 's/.*) //' "/proc/$1/stat" 2>/dev/null | awk '{print $20}' || true
}
case "${WDOG_FEEDER_PID}:${WDOG_FEEDER_START}" in
    [0-9]*:[0-9]*)
        if [ -d "/proc/${WDOG_FEEDER_PID}" ]; then
            cur_comm="$(cat "/proc/${WDOG_FEEDER_PID}/comm" 2>/dev/null || true)"
            cur_start="$(proc_start_time "$WDOG_FEEDER_PID")"
            if [ "$cur_comm" = "watchdog" ] && [ "$cur_start" = "$WDOG_FEEDER_START" ]; then
                echo "Releasing handoff watchdog feeder (PID ${WDOG_FEEDER_PID}) for vendor supervisor..."
                kill -TERM "$WDOG_FEEDER_PID" 2>/dev/null || true
                wi=0
                while [ "$wi" -lt 5 ]; do
                    [ -d "/proc/${WDOG_FEEDER_PID}" ] || break
                    sleep 1
                    wi=$((wi + 1))
                done
            fi
        fi
        ;;
esac

# 3. Restore vendor service and verify the exact expected supervisor executable is running
find_expected_supervisor() {
    expected_base="$(basename "$SUPERVISOR_EXE")"
    for p in /proc/[0-9]*; do
        pid="${p#/proc/}"
        comm="$(cat "$p/comm" 2>/dev/null || true)"
        exe="$(readlink "$p/exe" 2>/dev/null || true)"
        exe="${exe% (deleted)}"
        if [ "$exe" = "$SUPERVISOR_EXE" ] && [ "$comm" = "$expected_base" ]; then
            echo "${pid}:${comm}"
        fi
    done
}

if [ "$TAKEOVER_MODE" = "init_script" ]; then
    echo "Starting vendor service via: $INIT_SCRIPT start"
    if ! "$INIT_SCRIPT" start; then
        echo "ERROR: $INIT_SCRIPT start failed; preserving $STATE_FILE for retry." >&2
        exit 1
    fi
else
    echo "Restarting verified vendor supervisor directly (preserving eth0/udhcpc): $SUPERVISOR_EXE"
    (
        if [ -f /etc/profile.d/RkEnv.sh ]; then
            # shellcheck disable=SC1091
            . /etc/profile.d/RkEnv.sh
        fi
        nohup "$SUPERVISOR_EXE" >/tmp/kvm_app.log 2>&1 </dev/null &
    )
fi

elapsed=0
sup_running=""
while [ "$elapsed" -lt 10 ]; do
    sup_running="$(find_expected_supervisor || true)"
    if [ -n "$sup_running" ]; then
        break
    fi
    sleep 1
    elapsed=$((elapsed + 1))
done

if [ -z "$sup_running" ]; then
    echo "ERROR: Expected vendor supervisor ($SUPERVISOR_EXE) did not appear after '$INIT_SCRIPT start'; preserving $STATE_FILE." >&2
    exit 1
fi

rm -f "$STATE_FILE"
echo "Vendor KVM service restored successfully ($(echo "$sup_running" | tr '\n' ' ' | sed 's/ $//'))."
