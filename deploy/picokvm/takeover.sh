#!/bin/sh
# SPDX-License-Identifier: MIT OR Apache-2.0
# Safely and reversibly release vendor PicoKVM video capture so GameStream can use HDMI/VENC.
#
# Strict safety design (fail-closed):
# - Requires root and a verified root-owned non-symlink 0700 runtime directory with exclusive lock.
# - Never permanently modifies /etc/init.d, /etc/inittab, EDID, kernel, driver, DTB, or firmware.
# - Never touches SSH or network interfaces.
# - NEVER sends SIGKILL (kill -9) to kvm_app or any /dev/watchdog* holder.
# - Identifies the vendor supervisor by BOTH exact comm AND canonical executable basename
#   (kvm_app|picokvm|jetkvm), verifies device-holder ancestry, and requires a UNIQUE verified
#   root-owned /etc/init.d/S* script (non-comment lines bound to the supervisor executable,
#   explicit start)/stop), no SIGKILL/kill -9) before executing anything.
# - Fails closed on any init-script error, surviving supervisor, or lingering device/watchdog holder.
#
# Note on hardware watchdog:
#   Graceful stop relies on kvm_app handling SIGTERM and writing magic 'V' to /dev/watchdog.
#   Closing the fd alone does not independently prove hardware disarm; verify on real board hardware.

set -eu

if [ "$(id -u)" -ne 0 ]; then
    echo "ERROR: takeover.sh must run as root." >&2
    exit 1
fi

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
CONFIG_FILE="${1:-$SCRIPT_DIR/streamd.toml}"
OP_ID="${TAKEOVER_OP_ID:-manual-$(date +%s)-$$}"
WAIT_SECS=15

read_toml_rv1106_str() {
    key="$1"
    default_val="$2"
    if [ -r "$CONFIG_FILE" ]; then
        raw_line="$(awk -v k="$key" '
            /^[ \t]*\[rv1106\][ \t]*(#.*)?$/ { in_sec=1; next }
            /^[ \t]*\[/ { in_sec=0 }
            in_sec && $0 ~ "^[ \t]*" k "[ \t]*=" { print $0; exit }
        ' "$CONFIG_FILE" 2>/dev/null || true)"
        if [ -n "$raw_line" ]; then
            # Accept only single-line double-quoted strings without escapes; refuse ambiguous TOML syntax.
            val="$(printf '%s\n' "$raw_line" | sed -n 's/^[ \t]*[^=]*=[ \t]*"\([^"\\]*\)"[ \t]*\(#.*\)\{0,1\}$/\1/p')"
            if [ -z "$val" ]; then
                echo "ERROR: Unsupported TOML syntax for [rv1106].${key} in $CONFIG_FILE: $raw_line" >&2
                exit 1
            fi
            echo "$val"
            return 0
        fi
    fi
    echo "$default_val"
}

VIDEO_DEV="${VIDEO_DEV:-$(read_toml_rv1106_str video_device /dev/video0)}"
SUBDEV_DEV="${SUBDEV_DEV:-$(read_toml_rv1106_str subdev_device /dev/v4l-subdev2)}"

ensure_verified_runtime_dir() {
    base="/run"
    [ -d "$base" ] || base="/var/run"
    rdir="${base}/gamestream"
    if [ -L "$rdir" ]; then
        echo "ERROR: Refusing symlink runtime dir $rdir" >&2
        exit 1
    fi
    if [ ! -d "$rdir" ]; then
        umask 077
        mkdir -p "$rdir"
    fi
    owner_uid="$(stat -c '%u' "$rdir" 2>/dev/null || ls -ldn "$rdir" | awk '{print $3}')"
    if [ "${owner_uid:-999}" != "0" ]; then
        echo "ERROR: Runtime dir $rdir is not owned by root (uid=${owner_uid})." >&2
        exit 1
    fi
    chmod 0700 "$rdir"
    echo "$rdir"
}

RUNTIME_DIR="$(ensure_verified_runtime_dir)"
STATE_FILE="${RUNTIME_DIR}/takeover.state"
LOCK_DIR="${RUNTIME_DIR}/op.lock"

if ! mkdir "$LOCK_DIR" 2>/dev/null; then
    echo "ERROR: Another takeover/restore operation is in progress ($LOCK_DIR exists)." >&2
    exit 1
fi
trap 'rmdir "$LOCK_DIR" 2>/dev/null || true' EXIT

find_fd_holder_pids() {
    target="$1"
    for p in /proc/[0-9]*; do
        [ -d "$p" ] || continue
        if [ ! -r "$p/fd" ] || [ ! -x "$p/fd" ]; then
            echo "ERROR: Cannot inspect $p/fd while checking holders of $target; refusing blind takeover." >&2
            return 2
        fi
    done
    # Single-fork fd scan (critical on single-core RV1106 so watchdog handoff completes well within dw_wdt timeout)
    ls -l /proc/[0-9]*/fd 2>/dev/null | awk -v target="$target" '
        /^\/proc\/[0-9]+\/fd:/ {
            pid = $1
            sub(/^\/proc\//, "", pid)
            sub(/\/fd:$/, "", pid)
            next
        }
        {
            idx = index($0, " -> ")
            if (idx > 0 && substr($0, idx + 4) == target && !seen[pid]++) {
                print pid
            }
        }
    '
    return 0
}

describe_pids() {
    out=""
    for pid in $1; do
        comm="$(cat "/proc/${pid}/comm" 2>/dev/null || echo unknown)"
        out="${out} ${pid}:${comm}"
    done
    echo "$out" | sed 's/^ //'
}

get_ppid() {
    awk '/^PPid:/ {print $2; exit}' "/proc/$1/status" 2>/dev/null || echo 0
}

proc_start_time() {
    sed 's/.*) //' "/proc/$1/stat" 2>/dev/null | awk '{print $20}' || true
}

is_exact_supervisor_pid() {
    pid="$1"
    [ -r "/proc/${pid}/comm" ] || return 1
    # Read comm via shell built-in first (zero forks for non-matching PIDs on single-core RV1106)
    IFS= read -r comm < "/proc/${pid}/comm" 2>/dev/null || return 1
    case "$comm" in
        kvm_app|picokvm|jetkvm) ;;
        *) return 1 ;;
    esac
    exe="$(readlink "/proc/${pid}/exe" 2>/dev/null || true)"
    [ -n "$exe" ] || return 1
    exe_clean="${exe% (deleted)}"
    base_exe="${exe_clean##*/}"
    case "$base_exe" in
        kvm_app|picokvm|jetkvm) return 0 ;;
        *) return 1 ;;
    esac
}

find_supervisor_pids() {
    for p in /proc/[0-9]*; do
        pid="${p#/proc/}"
        if is_exact_supervisor_pid "$pid"; then
            echo "$pid"
        fi
    done
}

find_unique_verified_init_script() {
    sup_exe="$1"
    sup_base="$(basename "$sup_exe")"
    matches=""
    match_count=0
    for f in /etc/init.d/S*; do
        [ -f "$f" ] && [ -x "$f" ] && [ ! -L "$f" ] || continue
        f_uid="$(stat -c '%u' "$f" 2>/dev/null || ls -ln "$f" | awk '{print $3}')"
        [ "${f_uid:-999}" = "0" ] || continue
        # Strip full-line comments and blank lines before checking binding & stop policy
        stripped="$(sed 's/#.*$//' "$f" 2>/dev/null || true)"
        # Must explicitly reference the running supervisor executable path or exact basename word
        if ! printf '%s\n' "$stripped" | grep -qE "(^|[^A-Za-z0-9_/-])(${sup_exe}|${sup_base})([^A-Za-z0-9_.-]|$)"; then
            continue
        fi
        # Must define explicit case arms for start) and stop) (not merely restart))
        if ! printf '%s\n' "$stripped" | grep -qE '^[[:space:]]*start[[:space:]]*\)' || \
           ! printf '%s\n' "$stripped" | grep -qE '^[[:space:]]*stop[[:space:]]*\)'; then
            continue
        fi
        # Refuse any init script that issues SIGKILL / kill -9
        if printf '%s\n' "$stripped" | grep -qE 'kill[[:space:]]+(-9|-KILL|-s[[:space:]]+(KILL|9))'; then
            echo "WARNING: Rejecting init script $f because it contains SIGKILL/kill -9." >&2
            continue
        fi
        match_count=$((match_count + 1))
        matches="${matches} ${f}"
    done
    if [ "$match_count" -eq 1 ]; then
        printf '%s\n' "${matches# }"
        return 0
    fi
    if [ "$match_count" -gt 1 ]; then
        echo "ERROR: Ambiguous vendor init scripts matched (${match_count}):${matches}" >&2
    fi
    return 1
}

find_verified_rklunch_app() {
    sup_exe="$1"
    sup_base="$(basename "$sup_exe")"
    init_f="/etc/init.d/S21appinit"
    lunch_f="/oem/usr/bin/RkLunch.sh"
    stop_f="/oem/usr/bin/RkLunch-stop.sh"

    [ -f "$init_f" ] && [ -x "$init_f" ] && [ ! -L "$init_f" ] || return 1
    [ -f "$lunch_f" ] && [ ! -L "$lunch_f" ] || return 1
    [ -f "$stop_f" ] && [ ! -L "$stop_f" ] || return 1

    # Verify S21appinit delegates start/stop to RkLunch.sh and RkLunch-stop.sh
    init_stripped="$(sed 's/#.*$//' "$init_f" 2>/dev/null || true)"
    printf '%s\n' "$init_stripped" | grep -q '/oem/usr/bin/RkLunch\.sh' || return 1
    printf '%s\n' "$init_stripped" | grep -q '/oem/usr/bin/RkLunch-stop\.sh' || return 1

    # Verify RkLunch.sh explicitly launches the exact running supervisor executable
    lunch_stripped="$(sed 's/#.*$//' "$lunch_f" 2>/dev/null || true)"
    printf '%s\n' "$lunch_stripped" | grep -qE "(^|[^A-Za-z0-9_/-])${sup_exe}([^A-Za-z0-9_.-]|$)" || return 1

    # Verify RkLunch-stop.sh references graceful stop of supervisor basename without SIGKILL
    stop_stripped="$(sed 's/#.*$//' "$stop_f" 2>/dev/null || true)"
    printf '%s\n' "$stop_stripped" | grep -qE "(^|[^A-Za-z0-9_/-])${sup_base}([^A-Za-z0-9_.-]|$)" || return 1
    if printf '%s\n' "$stop_stripped" | grep -qE 'kill(all)?[[:space:]]+(-9|-KILL|-s[[:space:]]+(KILL|9))'; then
        echo "WARNING: Rejecting $stop_f because it contains SIGKILL/kill -9." >&2
        return 1
    fi

    printf '%s\n' "$init_f"
    return 0
}

echo "=== GameStream Safe Vendor Takeover (op=${OP_ID}) ==="

# 0. Refuse to overwrite an active state file from another operation
if [ -L "$STATE_FILE" ]; then
    echo "ERROR: Refusing symlink state file $STATE_FILE" >&2
    exit 1
fi
if [ -f "$STATE_FILE" ]; then
    echo "ERROR: Existing takeover state file found at $STATE_FILE." >&2
    echo "Run ./restore.sh first before starting another takeover." >&2
    exit 1
fi

# 1. Fail closed if /etc/inittab respawns vendor KVM
if [ -r /etc/inittab ]; then
    inittab_kvm="$(grep -E '^[^#]*respawn.*(kvm_app|picokvm|jetkvm|kvm_video)' /etc/inittab 2>/dev/null || true)"
    if [ -n "$inittab_kvm" ]; then
        echo "ERROR: Detected respawn entry in /etc/inittab:" >&2
        echo "  $inittab_kvm" >&2
        echo "Refusing blind takeover without modifying /etc/inittab." >&2
        exit 1
    fi
fi

video_holder_pids="$(find_fd_holder_pids "$VIDEO_DEV")"
subdev_holder_pids="$(find_fd_holder_pids "$SUBDEV_DEV")"
wdog0_pids="$(find_fd_holder_pids /dev/watchdog)"
wdog1_pids="$(find_fd_holder_pids /dev/watchdog0)"
all_wdog_pids="$(printf '%s\n%s\n' "$wdog0_pids" "$wdog1_pids" | awk 'NF && !seen[$0]++')"

sup_pids="$(find_supervisor_pids || true)"

echo "Supervisor PIDs      : $(describe_pids "$sup_pids")"
echo "Holders $VIDEO_DEV   : $(describe_pids "$video_holder_pids")"
echo "Holders $SUBDEV_DEV  : $(describe_pids "$subdev_holder_pids")"
echo "Holders watchdog*    : $(describe_pids "$all_wdog_pids")"

# 2. If video devices are already completely free AND no supervisor needs stopping:
if [ -z "$video_holder_pids" ] && [ -z "$subdev_holder_pids" ] && [ -z "$sup_pids" ]; then
    echo "Video devices are already free and no vendor supervisor is running."
    umask 077
    printf 'OP_ID=%s\nTAKEOVER_MODE=already_free\nTAKEOVER_STATUS=complete\nINIT_SCRIPT=\nSUPERVISOR_EXE=\n' "$OP_ID" > "${STATE_FILE}.tmp"
    mv "${STATE_FILE}.tmp" "$STATE_FILE"
    exit 0
fi

# 3. Require verified supervisor(s) sharing a single canonical executable path
if [ -z "$sup_pids" ]; then
    echo "ERROR: $VIDEO_DEV/$SUBDEV_DEV is held by [$(describe_pids "$video_holder_pids $subdev_holder_pids")], but no exact kvm_app/picokvm supervisor process was found." >&2
    echo "Refusing blind stop of unrecognized device holders." >&2
    exit 1
fi

sup_exe=""
for spid in $sup_pids; do
    cur_exe="$(readlink "/proc/${spid}/exe" 2>/dev/null || true)"
    cur_exe="${cur_exe% (deleted)}"
    if [ -z "$cur_exe" ]; then
        echo "ERROR: Cannot resolve canonical executable for supervisor PID $spid." >&2
        exit 1
    fi
    if [ -z "$sup_exe" ]; then
        sup_exe="$cur_exe"
    elif [ "$sup_exe" != "$cur_exe" ]; then
        echo "ERROR: Multiple distinct supervisor executables detected ($sup_exe vs $cur_exe); refusing ambiguous takeover." >&2
        exit 1
    fi
done

# Locate UNIQUE verified /etc/init.d/S* script bound to this exact supervisor executable,
# or fall back to verified Luckfox PicoKVM S21appinit + /oem/usr/bin/RkLunch.sh topology.
TAKEOVER_MODE=""
kvm_init="$(find_unique_verified_init_script "$sup_exe" || true)"
rklunch_script=""
if [ -n "$kvm_init" ]; then
    TAKEOVER_MODE="init_script"
    echo "Verified init script : ${kvm_init} (mode=init_script)"
else
    kvm_init="$(find_verified_rklunch_app "$sup_exe" || true)"
    if [ -n "$kvm_init" ]; then
        TAKEOVER_MODE="rklunch_app"
        rklunch_script="/oem/usr/bin/RkLunch.sh"
        echo "Verified init script : ${kvm_init} -> ${rklunch_script} (mode=rklunch_app; avoiding udhcpc/eth0 disruption)"
    fi
fi

if [ -z "$TAKEOVER_MODE" ]; then
    echo "ERROR: Could not locate a unique verified /etc/init.d/S* init script or verified RkLunch.sh binding for '$sup_exe'." >&2
    echo "Refusing blind stop because safe stop and restoration cannot be guaranteed." >&2
    exit 1
fi

# Verify every video/subdev holder is either the supervisor itself or a direct child of the supervisor
for hpid in $video_holder_pids $subdev_holder_pids; do
    matched=0
    hppid="$(get_ppid "$hpid")"
    for spid in $sup_pids; do
        if [ "$hpid" = "$spid" ] || [ "$hppid" = "$spid" ]; then
            matched=1
            break
        fi
    done
    if [ "$matched" -ne 1 ]; then
        echo "ERROR: Device holder PID $hpid ($(cat "/proc/$hpid/comm" 2>/dev/null || echo unknown), PPid=$hppid) is not a verified child of supervisor [$sup_pids]." >&2
        echo "Refusing blind takeover." >&2
        exit 1
    fi
done

# Verify any watchdog holder is the exact supervisor we are gracefully stopping
for wpid in $all_wdog_pids; do
    if ! is_exact_supervisor_pid "$wpid"; then
        echo "ERROR: /dev/watchdog* is held by unrelated process PID $wpid ($(cat "/proc/$wpid/comm" 2>/dev/null || echo unknown))." >&2
        echo "Refusing takeover to avoid hardware watchdog hazard." >&2
        exit 1
    fi
done

if [ -n "$all_wdog_pids" ]; then
    echo "NOTE: /dev/watchdog* is held by supervisor [$(describe_pids "$all_wdog_pids")]."
    echo "Using verified graceful stop ONLY (never SIGKILL). Verify board watchdog disarm behavior on real hardware."
fi

# 4. Record verified recovery state BEFORE stopping (atomic write in 0700 dir)
umask 077
printf 'OP_ID=%s\nTAKEOVER_MODE=%s\nTAKEOVER_STATUS=stopping\nINIT_SCRIPT=%s\nRKLUNCH_SCRIPT=%s\nSUPERVISOR_EXE=%s\n' \
    "$OP_ID" "$TAKEOVER_MODE" "$kvm_init" "$rklunch_script" "$sup_exe" > "${STATE_FILE}.tmp"
mv "${STATE_FILE}.tmp" "$STATE_FILE"

# 5. Stop gracefully; NEVER send SIGKILL and NEVER downgrade non-zero exit to success
if [ "$TAKEOVER_MODE" = "init_script" ]; then
    echo "Stopping vendor service via: $kvm_init stop"
    if ! "$kvm_init" stop; then
        printf 'OP_ID=%s\nTAKEOVER_MODE=%s\nTAKEOVER_STATUS=partial\nINIT_SCRIPT=%s\nRKLUNCH_SCRIPT=%s\nSUPERVISOR_EXE=%s\n' \
            "$OP_ID" "$TAKEOVER_MODE" "$kvm_init" "$rklunch_script" "$sup_exe" > "${STATE_FILE}.tmp"
        mv "${STATE_FILE}.tmp" "$STATE_FILE"
        echo "ERROR: $kvm_init stop exited non-zero. State marked partial at $STATE_FILE; run ./restore.sh or inspect manually." >&2
        exit 1
    fi
else
    # rklunch_app mode: send graceful SIGTERM ONLY to verified supervisor PID(s),
    # avoiding RkLunch-stop.sh's 'killall udhcpc' which disrupts board networking.
    echo "Stopping verified vendor supervisor via graceful SIGTERM (PIDs: $sup_pids)..."
    for spid in $sup_pids; do
        if ! kill -TERM "$spid"; then
            printf 'OP_ID=%s\nTAKEOVER_MODE=%s\nTAKEOVER_STATUS=partial\nINIT_SCRIPT=%s\nRKLUNCH_SCRIPT=%s\nSUPERVISOR_EXE=%s\n' \
                "$OP_ID" "$TAKEOVER_MODE" "$kvm_init" "$rklunch_script" "$sup_exe" > "${STATE_FILE}.tmp"
            mv "${STATE_FILE}.tmp" "$STATE_FILE"
            echo "ERROR: Failed to send SIGTERM to supervisor PID $spid. State marked partial at $STATE_FILE." >&2
            exit 1
        fi
    done
fi

# Wait up to WAIT_SECS for supervisor, video/subdev holders, AND watchdog holders to exit cleanly
elapsed=0
while [ "$elapsed" -lt "$WAIT_SECS" ]; do
    rem_sup="$(find_supervisor_pids || true)"
    rem_v="$(find_fd_holder_pids "$VIDEO_DEV")"
    rem_s="$(find_fd_holder_pids "$SUBDEV_DEV")"
    rem_w0="$(find_fd_holder_pids /dev/watchdog)"
    rem_w1="$(find_fd_holder_pids /dev/watchdog0)"
    if [ -z "$rem_sup" ] && [ -z "$rem_v" ] && [ -z "$rem_s" ] && [ -z "$rem_w0" ] && [ -z "$rem_w1" ]; then
        break
    fi
    sleep 1
    elapsed=$((elapsed + 1))
done

# Final strict verification: supervisor, both video devices, AND both watchdog nodes MUST be clear
final_sup="$(find_supervisor_pids || true)"
final_v="$(find_fd_holder_pids "$VIDEO_DEV")"
final_s="$(find_fd_holder_pids "$SUBDEV_DEV")"
final_wd0="$(find_fd_holder_pids /dev/watchdog)"
final_wd1="$(find_fd_holder_pids /dev/watchdog0)"

if [ -n "$final_sup" ] || [ -n "$final_v" ] || [ -n "$final_s" ] || [ -n "$final_wd0" ] || [ -n "$final_wd1" ]; then
    printf 'OP_ID=%s\nTAKEOVER_MODE=%s\nTAKEOVER_STATUS=partial\nINIT_SCRIPT=%s\nRKLUNCH_SCRIPT=%s\nSUPERVISOR_EXE=%s\n' \
        "$OP_ID" "$TAKEOVER_MODE" "$kvm_init" "$rklunch_script" "$sup_exe" > "${STATE_FILE}.tmp"
    mv "${STATE_FILE}.tmp" "$STATE_FILE"
    echo "ERROR: Graceful takeover incomplete after ${WAIT_SECS}s!" >&2
    echo "  Remaining supervisor : $(describe_pids "$final_sup")" >&2
    echo "  Holders $VIDEO_DEV   : $(describe_pids "$final_v")" >&2
    echo "  Holders $SUBDEV_DEV  : $(describe_pids "$final_s")" >&2
    echo "  Holders watchdog*    : $(describe_pids "$final_wd0 $final_wd1")" >&2
    echo "Refusing SIGKILL to prevent hardware watchdog reboot. Run ./restore.sh or inspect manually." >&2
    exit 1
fi

wdog_feeder_pid=""
wdog_feeder_start=""
if [ -n "$all_wdog_pids" ]; then
    wdog_bin=""
    if [ -x /sbin/watchdog ]; then
        wdog_bin="/sbin/watchdog"
    elif command -v watchdog >/dev/null 2>&1; then
        wdog_bin="$(command -v watchdog)"
    fi
    if [ -n "$wdog_bin" ] && [ -c /dev/watchdog ]; then
        echo "Starting handoff watchdog feeder ($wdog_bin -F -t 5 /dev/watchdog) to prevent dw_wdt hardware reboot..."
        nohup "$wdog_bin" -F -t 5 /dev/watchdog >/dev/null 2>&1 </dev/null &
        wdog_feeder_pid=$!
        sleep 1
        if kill -0 "$wdog_feeder_pid" 2>/dev/null; then
            wdog_feeder_start="$(proc_start_time "$wdog_feeder_pid")"
            echo "Watchdog feeder active (PID ${wdog_feeder_pid}, feeding /dev/watchdog every 5s)."
        else
            echo "WARNING: Watchdog feeder exited immediately; board may reboot if dw_wdt cannot be disarmed." >&2
            wdog_feeder_pid=""
        fi
    else
        echo "WARNING: /sbin/watchdog not found; cannot hand off hardware watchdog feeding." >&2
    fi
fi

printf 'OP_ID=%s\nTAKEOVER_MODE=%s\nTAKEOVER_STATUS=complete\nINIT_SCRIPT=%s\nRKLUNCH_SCRIPT=%s\nSUPERVISOR_EXE=%s\nWDOG_FEEDER_PID=%s\nWDOG_FEEDER_START=%s\n' \
    "$OP_ID" "$TAKEOVER_MODE" "$kvm_init" "$rklunch_script" "$sup_exe" "$wdog_feeder_pid" "$wdog_feeder_start" > "${STATE_FILE}.tmp"
mv "${STATE_FILE}.tmp" "$STATE_FILE"

echo "Takeover complete: supervisor exited cleanly and $VIDEO_DEV / $SUBDEV_DEV are free."
echo "Recovery state saved : $STATE_FILE (run ./restore.sh to restore vendor KVM)."
