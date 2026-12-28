#!/bin/sh
# SPDX-License-Identifier: MIT OR Apache-2.0
# Reversible boot-time autostart manager for GameStream on Luckfox PicoKVM.
#
# Safety & anti-storm design:
# - Never modifies any existing vendor /etc/init.d/* script, /oem/usr/bin/RkLunch.sh,
#   /etc/inittab, DTB, or firmware. Only installs/removes a standalone /etc/init.d/S99gamestream.
# - Runs asynchronously in the background during boot so S50sshd / console are never blocked.
# - Waits for vendor kvm_app to initialize /sys/kernel/config/usb_gadget/kvm/UDC (0.2s poll),
#   then IMMEDIATELY switches OTG to Switch HID gamepad (`usb-gamepad.sh enable`) to stop the
#   125 Hz Switch 2 Dock uevent storm within ~1s of boot before udevd can consume RAM.
# - Starts configured tailscaled early (right before the 2s takeover safety wait) so WireGuard /
#   control-plane bring-up overlaps with takeover, post-wake tap, and DHCP; starts any Tailscale-only
#   management proxy late once tailscale0 is ready.
# - Gracefully hands off video & /dev/watchdog via takeover.sh (NEVER SIGKILL).
# - Waits for eth0 DHCP IPv4 before launching streamd so mDNS/RTSP advertise the LAN IP.
#
# Usage:
#   ./autostart.sh install    # Install standalone /etc/init.d/S99gamestream
#   ./autostart.sh uninstall  # Remove /etc/init.d/S99gamestream (restores stock boot)
#   ./autostart.sh disable    # Temporarily skip autostart via autostart.disabled marker
#   ./autostart.sh enable     # Remove autostart.disabled marker
#   ./autostart.sh status     # Show autostart installation & runtime status
#   ./autostart.sh boot       # Internal boot worker (called by /etc/init.d/S99gamestream)

set -eu

if [ "$(id -u)" -ne 0 ]; then
    echo "ERROR: autostart.sh must run as root." >&2
    exit 1
fi

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
INIT_LINK="/etc/init.d/S99gamestream"
INIT_MARKER="# GAMESTREAM_AUTOSTART_INIT"
DISABLE_FLAG="${SCRIPT_DIR}/autostart.disabled"
GADGET_DIR="${USB_GADGET_DIR:-/sys/kernel/config/usb_gadget/kvm}"

base="/run"
[ -d "$base" ] || base="/var/run"
RUNTIME_DIR="${base}/gamestream"
LOGFILE="${RUNTIME_DIR}/autostart.log"

ensure_runtime_dir() {
    if [ -L "$RUNTIME_DIR" ]; then
        echo "ERROR: Refusing symlink runtime dir $RUNTIME_DIR" >&2
        exit 1
    fi
    if [ ! -d "$RUNTIME_DIR" ]; then
        umask 077
        mkdir -p "$RUNTIME_DIR"
    fi
    chmod 0700 "$RUNTIME_DIR"
}

log() {
    _log_up=""
    if [ -r /proc/uptime ]; then
        IFS=' ' read -r _log_up _log_rest < /proc/uptime 2>/dev/null || true
    fi
    printf '%s [up=%ss] [autostart] %s\n' "$(date '+%Y-%m-%d %H:%M:%S')" "${_log_up:-?}" "$*"
}

has_lan_ipv4() {
    if command -v ip >/dev/null 2>&1; then
        ip -4 addr show dev eth0 2>/dev/null | grep -q 'inet ' && return 0
    fi
    if command -v ifconfig >/dev/null 2>&1; then
        ifconfig eth0 2>/dev/null | grep -q 'inet addr:' && return 0
    fi
    return 1
}

is_valid_tailscale_ipv4() {
    case "$1" in
        ''|.*|*.|*..*|0.*|127.*|*[!0-9.]*|[0-9]*.[0-9]*.[0-9]*.[0-9]*.*) return 1 ;;
        [0-9]*.[0-9]*.[0-9]*.[0-9]*) return 0 ;;
        *) return 1 ;;
    esac
}

tailscale_iface_ipv4() {
    [ -d /sys/class/net/tailscale0 ] || return 1
    _ts_ip=""
    if command -v ip >/dev/null 2>&1; then
        _ts_ip="$(ip -4 addr show dev tailscale0 2>/dev/null | awk '$1 == "inet" { split($2, a, "/"); print a[1]; exit }' || true)"
    fi
    if [ -z "$_ts_ip" ] && command -v ifconfig >/dev/null 2>&1; then
        _ts_ip="$(ifconfig tailscale0 2>/dev/null | awk '/[ \t]inet addr:/ { sub(/^.*inet addr:/, ""); print $1; exit } $1 == "inet" { print $2; exit }' || true)"
    fi
    if is_valid_tailscale_ipv4 "$_ts_ip"; then
        printf '%s\n' "$_ts_ip"
        return 0
    fi
    return 1
}

start_tailscaled_if_configured() {
    ts_state="/userdata/tailscale/tailscaled.state"
    ts_sock="/run/tailscale/tailscaled.sock"
    ts_log="/run/tailscale/tailscaled.log"

    if [ ! -x /usr/bin/tailscaled ] || [ ! -s "$ts_state" ]; then
        return 0
    fi
    ts_pids="$(pidof tailscaled 2>/dev/null || true)"
    if [ -n "$ts_pids" ]; then
        log "tailscaled already running (PID ${ts_pids})."
        return 0
    fi
    if ! mkdir -p /run/tailscale 2>/dev/null; then
        log "WARNING: Failed to create /run/tailscale; skipping tailscaled startup."
        return 0
    fi
    log "Starting tailscaled (state=${ts_state}, GOMEMLIMIT=32MiB)..."
    GOGC=20 GOMEMLIMIT=32MiB nohup /usr/bin/tailscaled \
        --state="$ts_state" \
        --socket="$ts_sock" \
        --port=41641 \
        >"$ts_log" 2>&1 </dev/null &
}

start_tailscale_mgmt_proxy_if_configured() {
    ts_state="/userdata/tailscale/tailscaled.state"
    ts_sock="/run/tailscale/tailscaled.sock"

    if [ ! -x /usr/bin/tailscaled ] || [ ! -s "$ts_state" ]; then
        return 0
    fi

    # If management_port is enabled on loopback, expose it strictly on the tailscale0 IPv4
    # as well (never on LAN eth0) once tailscale0 comes up.
    mgmt_port="$(awk -F= '/^[[:space:]]*management_port[[:space:]]*=/{gsub(/[^0-9]/,"",$2); print $2; exit}' "${SCRIPT_DIR}/streamd.toml" 2>/dev/null || true)"
    if [ -n "$mgmt_port" ] && [ "$mgmt_port" -gt 0 ] 2>/dev/null && command -v socat >/dev/null 2>&1; then
        has_iface_tool=0
        if command -v ip >/dev/null 2>&1 || command -v ifconfig >/dev/null 2>&1; then
            has_iface_tool=1
        fi
        (
            proxy_pid_file="${RUNTIME_DIR}/ts-mgmt-proxy.pid"
            k=0
            ts_ip=""
            while [ "$k" -lt 40 ]; do
                if [ -d /sys/class/net/tailscale0 ]; then
                    ts_ip="$(tailscale_iface_ipv4 || true)"
                    if [ -z "$ts_ip" ] && [ "$has_iface_tool" -eq 0 ] && [ -S "$ts_sock" ] && [ -x /usr/bin/tailscale ]; then
                        ts_ip="$(/usr/bin/tailscale --socket="$ts_sock" ip -4 2>/dev/null | head -n 1 || true)"
                    fi
                    if is_valid_tailscale_ipv4 "$ts_ip"; then
                        break
                    fi
                    ts_ip=""
                fi
                sleep 0.5
                k=$((k + 1))
            done
            if is_valid_tailscale_ipv4 "$ts_ip"; then
                if [ -f "$proxy_pid_file" ]; then
                    old_pid="$(cat "$proxy_pid_file" 2>/dev/null || true)"
                    [ -n "$old_pid" ] && kill "$old_pid" 2>/dev/null || true
                fi
                nohup socat "TCP4-LISTEN:${mgmt_port},bind=${ts_ip},reuseaddr,fork" "TCP4:127.0.0.1:${mgmt_port}" \
                    >/dev/null 2>&1 </dev/null &
                echo "$!" > "$proxy_pid_file"
            fi
        ) </dev/null >/dev/null 2>&1 &
    fi
}

do_boot() {
    ensure_runtime_dir
    if [ -f "$DISABLE_FLAG" ]; then
        log "autostart.disabled present at ${DISABLE_FLAG}; leaving vendor PicoKVM active."
        exit 0
    fi

    log "=== GameStream boot autostart begin (dir=${SCRIPT_DIR}) ==="

    # 1. Wait up to 30s (0.2s poll) for vendor kvm_app to initialize /sys/kernel/config/usb_gadget/kvm
    #    and bind UDC, then IMMEDIATELY switch to HORI Pokken HID gamepad to cut off any 125 Hz
    #    Switch 2 Dock uevent storm before udevd consumes CPU/RAM.
    i=0
    gadget_ready=0
    while [ "$i" -lt 150 ]; do
        if [ -d "${GADGET_DIR}/configs/c.1" ]; then
            cur_udc="$(cat "${GADGET_DIR}/UDC" 2>/dev/null || true)"
            if [ -n "$cur_udc" ]; then
                gadget_ready=1
                break
            fi
        fi
        sleep 0.2
        i=$((i + 1))
    done

    if [ "$gadget_ready" -eq 1 ]; then
        log "Detected vendor USB gadget bound to UDC (${cur_udc}) after $((i / 5))s; switching to Switch HID gamepad immediately..."
        if [ -x "${SCRIPT_DIR}/usb-gamepad.sh" ]; then
            if "${SCRIPT_DIR}/usb-gamepad.sh" enable; then
                log "USB HID gamepad enabled (uevent storm prevented)."
            else
                log "WARNING: usb-gamepad.sh enable failed; continuing boot sequence."
            fi
        fi
    else
        log "WARNING: Vendor USB gadget did not appear within 30s; proceeding to takeover."
    fi

    # 1b. If Tailscale/Headscale state exists, start tailscaled asynchronously right before the
    #     2s safety wait so daemon/network startup overlaps with takeover, post-wake tap, and DHCP.
    start_tailscaled_if_configured

    # 2. Give kvm_app ~2s to finish initializing its SIGTERM handler & children before graceful takeover.
    sleep 2
    if [ -x "${SCRIPT_DIR}/takeover.sh" ]; then
        log "Running safe takeover.sh (graceful SIGTERM + watchdog handoff)..."
        if ! "${SCRIPT_DIR}/takeover.sh" "${SCRIPT_DIR}/streamd.toml"; then
            log "ERROR: takeover.sh failed; aborting streamd startup to preserve board safety."
            exit 1
        fi
        log "takeover.sh completed."
    else
        log "ERROR: ${SCRIPT_DIR}/takeover.sh missing or not executable."
        exit 1
    fi

    # 2b. Re-assert Switch HID gamepad AFTER kvm_app has exited (prevents early-boot race where
    #     kvm_app resets /sys/kernel/config/usb_gadget/kvm and removes /dev/hidg3), then perform
    #     any pending one-shot post-BLE-wake A-button tap before waiting for DHCP/Tailscale.
    if [ -x "${SCRIPT_DIR}/usb-gamepad.sh" ]; then
        "${SCRIPT_DIR}/usb-gamepad.sh" enable || log "WARNING: post-takeover usb-gamepad.sh enable failed."
    fi
    wake_marker="${SCRIPT_DIR}/data/wake_pending_tap_a"
    if [ -f "$wake_marker" ]; then
        tap_mode="$(tr -d ' \r\n' < "$wake_marker" 2>/dev/null || echo 1)"
        rm -f "$wake_marker"
        sync
        tap_count=1
        case "$tap_mode" in
            0|none|off|false) tap_count=0 ;;
            3|triple|unlock)  tap_count=3 ;;
            *)                tap_count=1 ;;
        esac
        if [ "$tap_count" -gt 0 ] && [ -x "${SCRIPT_DIR}/wake" ]; then
            tap_udc="${cur_udc:-}"
            if [ -z "$tap_udc" ]; then
                for d in /sys/class/udc/*; do
                    [ -d "$d" ] || continue
                    tap_udc="$(basename "$d")"
                    break
                done
            fi
            u_wait=0
            udc_state="unknown"
            while [ "$u_wait" -lt 16 ]; do
                if [ -n "$tap_udc" ]; then
                    udc_state="$(cat "/sys/class/udc/${tap_udc}/state" 2>/dev/null || echo unknown)"
                fi
                if [ "$udc_state" = "configured" ] && [ -c "/run/gamestream/hidg-gamepad" ]; then
                    break
                fi
                sleep 0.5
                u_wait=$((u_wait + 1))
            done
            if [ "$udc_state" = "configured" ] && [ -c "/run/gamestream/hidg-gamepad" ]; then
                log "Post-BLE-wake marker detected (mode=${tap_mode}, taps=${tap_count}) with UDC=configured & HID ready; tapping A..."
                sleep 1
                n=1
                while [ "$n" -le "$tap_count" ]; do
                    if "${SCRIPT_DIR}/wake" a; then
                        log "Post-wake A tap ${n}/${tap_count} succeeded."
                    else
                        log "WARNING: post-wake A tap ${n}/${tap_count} failed (non-fatal)."
                    fi
                    if [ "$n" -lt "$tap_count" ]; then
                        usleep 250000 2>/dev/null || sleep 0.25
                    fi
                    n=$((n + 1))
                done
            else
                log "Cleared stale post-BLE-wake marker after wait (UDC state=${udc_state}, hidg=$(ls -l /run/gamestream/hidg-gamepad 2>/dev/null || echo missing))."
            fi
        else
            log "Post-BLE-wake A tap disabled by marker (mode=${tap_mode})."
        fi
    fi

    # 3. Wait up to 25s for eth0 to receive a DHCP IPv4 address so mDNS/RTSP advertise LAN IP.
    j=0
    while [ "$j" -lt 50 ]; do
        if has_lan_ipv4; then
            log "eth0 IPv4 ready after $((j / 2))s."
            break
        fi
        sleep 0.5
        j=$((j + 1))
    done
    if ! has_lan_ipv4; then
        log "WARNING: eth0 has no IPv4 yet after 25s; starting streamd anyway (bound to 0.0.0.0)."
    fi

    # 3b. Late-stage Tailscale-only management proxy (avoid early CLI polling on single-core RV1106).
    start_tailscale_mgmt_proxy_if_configured

    # 4. Re-assert Switch HID gadget (idempotent) and launch streamd.
    if [ -x "${SCRIPT_DIR}/start.sh" ]; then
        log "Launching streamd via start.sh..."
        "${SCRIPT_DIR}/start.sh" "${SCRIPT_DIR}/streamd.toml"
        log "=== GameStream boot autostart complete ==="
    else
        log "ERROR: ${SCRIPT_DIR}/start.sh missing or not executable."
        exit 1
    fi
}

do_install() {
    if [ -e "$INIT_LINK" ] && ! grep -q "$INIT_MARKER" "$INIT_LINK" 2>/dev/null; then
        echo "ERROR: $INIT_LINK already exists and is not managed by GameStream; refusing to overwrite." >&2
        exit 1
    fi
    rm -f "$DISABLE_FLAG"
    cat > "${INIT_LINK}.tmp" <<EOF
#!/bin/sh
${INIT_MARKER}
# Standalone reversible GameStream autostart hook (does not modify any vendor init script).
# Remove with: ${SCRIPT_DIR}/autostart.sh uninstall
# Or temporarily disable with: touch ${DISABLE_FLAG}

GAMESTREAM_DIR="${SCRIPT_DIR}"
BASE="/run"
[ -d "\$BASE" ] || BASE="/var/run"
RDIR="\${BASE}/gamestream"

case "\$1" in
    start)
        if [ -x "\${GAMESTREAM_DIR}/autostart.sh" ] && [ ! -f "\${GAMESTREAM_DIR}/autostart.disabled" ]; then
            umask 077
            mkdir -p "\$RDIR"
            chmod 0700 "\$RDIR"
            nohup "\${GAMESTREAM_DIR}/autostart.sh" boot >> "\${RDIR}/autostart.log" 2>&1 </dev/null &
        fi
        ;;
    stop)
        if [ -x "\${GAMESTREAM_DIR}/stop.sh" ]; then
            "\${GAMESTREAM_DIR}/stop.sh" || true
        fi
        ;;
    restart)
        "\$0" stop
        "\$0" start
        ;;
    status)
        if [ -x "\${GAMESTREAM_DIR}/autostart.sh" ]; then
            "\${GAMESTREAM_DIR}/autostart.sh" status
        fi
        ;;
    *)
        echo "Usage: \$0 {start|stop|restart|status}" >&2
        exit 1
        ;;
esac
exit 0
EOF
    chmod 0755 "${INIT_LINK}.tmp"
    mv -f "${INIT_LINK}.tmp" "$INIT_LINK"
    sync
    echo "Installed standalone autostart init script: ${INIT_LINK}"
    echo "  Disable temporarily : ${SCRIPT_DIR}/autostart.sh disable"
    echo "  Uninstall completely: ${SCRIPT_DIR}/autostart.sh uninstall"
}

do_uninstall() {
    if [ ! -e "$INIT_LINK" ]; then
        echo "Autostart init script is not installed (${INIT_LINK} absent)."
        exit 0
    fi
    if ! grep -q "$INIT_MARKER" "$INIT_LINK" 2>/dev/null; then
        echo "ERROR: ${INIT_LINK} does not carry GameStream marker; refusing to delete." >&2
        exit 1
    fi
    rm -f "$INIT_LINK"
    sync
    echo "Removed ${INIT_LINK}. Board will boot stock PicoKVM on next reboot."
}

do_status() {
    if [ -x "$INIT_LINK" ] && grep -q "$INIT_MARKER" "$INIT_LINK" 2>/dev/null; then
        echo "Init script : installed (${INIT_LINK})"
    else
        echo "Init script : NOT installed"
    fi
    if [ -f "$DISABLE_FLAG" ]; then
        echo "Boot switch : DISABLED (${DISABLE_FLAG} exists)"
    else
        echo "Boot switch : enabled"
    fi
    if [ -f "${RUNTIME_DIR}/streamd.pid" ]; then
        echo "streamd PID : $(grep '^PID=' "${RUNTIME_DIR}/streamd.pid" 2>/dev/null | cut -d= -f2 || echo unknown)"
    else
        echo "streamd PID : not running"
    fi
    if pidof tailscaled >/dev/null 2>&1; then
        ts_ip="$(/usr/bin/tailscale --socket=/run/tailscale/tailscaled.sock ip -4 2>/dev/null | head -n 1 || true)"
        echo "tailscaled  : PID $(pidof tailscaled) (IP: ${ts_ip:-connecting})"
    elif [ -s /userdata/tailscale/tailscaled.state ]; then
        echo "tailscaled  : not running (state present; will auto-start on boot)"
    fi
    if [ -x "${SCRIPT_DIR}/usb-gamepad.sh" ]; then
        "${SCRIPT_DIR}/usb-gamepad.sh" status
    fi
    if [ -f "$LOGFILE" ]; then
        echo "=== Recent ${LOGFILE} ==="
        tail -n 20 "$LOGFILE"
    fi
}

CMD="${1:-status}"
case "$CMD" in
    install)   do_install ;;
    uninstall) do_uninstall ;;
    disable)   touch "$DISABLE_FLAG" && sync && echo "Autostart disabled (${DISABLE_FLAG})." ;;
    enable)    rm -f "$DISABLE_FLAG" && sync && echo "Autostart enabled." ;;
    status)    do_status ;;
    boot)      do_boot ;;
    *)
        echo "Usage: $0 {install|uninstall|enable|disable|status|boot}" >&2
        exit 1
        ;;
esac
