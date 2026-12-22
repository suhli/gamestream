#!/bin/sh
# SPDX-License-Identifier: MIT OR Apache-2.0
# Read-only hardware, vendor KVM service, watchdog, and library probe for Luckfox PicoKVM.
# Safe to run at any time; does NOT stop or modify any vendor service or system file.

set -eu

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
CONFIG_FILE="${1:-$SCRIPT_DIR/streamd.toml}"

read_toml_rv1106_str() {
    key="$1"
    default_val="$2"
    if [ -r "$CONFIG_FILE" ]; then
        val="$(awk -v k="$key" '
            /^\[rv1106\]/ { in_sec=1; next }
            /^\[/ { in_sec=0 }
            in_sec && $0 ~ "^[ \t]*" k "[ \t]*=" {
                sub(/^[^=]*=[ \t]*"/, "", $0);
                sub(/".*$/, "", $0);
                print $0;
                exit
            }' "$CONFIG_FILE" 2>/dev/null || true)"
        if [ -n "$val" ]; then
            echo "$val"
            return 0
        fi
    fi
    echo "$default_val"
}

VIDEO_DEV="${VIDEO_DEV:-$(read_toml_rv1106_str video_device /dev/video0)}"
SUBDEV_DEV="${SUBDEV_DEV:-$(read_toml_rv1106_str subdev_device /dev/v4l-subdev2)}"
HDMI_STATUS_FILE="${HDMI_STATUS_FILE:-$(read_toml_rv1106_str hdmi_status_file /sys/kernel/debug/4-0050/hdmirx/status)}"

find_fd_holders() {
    target="$1"
    found=""
    for p in /proc/[0-9]*; do
        pid="${p#/proc/}"
        [ -d "$p/fd" ] || continue
        for fd in "$p/fd/"*; do
            [ -L "$fd" ] || continue
            link="$(readlink "$fd" 2>/dev/null || true)"
            if [ "$link" = "$target" ]; then
                comm="$(cat "$p/comm" 2>/dev/null || echo unknown)"
                found="${found} pid=${pid}(${comm})"
                break
            fi
        done
    done
    if [ -n "$found" ]; then
        echo "$found" | sed 's/^ //'
    else
        echo "none"
    fi
}

echo "=== PicoKVM Read-Only Hardware & Service Probe ==="
echo "Date / Hostname : $(date) / $(hostname 2>/dev/null || echo unknown)"
echo "Kernel          : $(uname -a)"
echo "Memory          :"
free -m 2>/dev/null || free 2>/dev/null || head -n 5 /proc/meminfo
echo "Storage (/userdata):"
df -h /userdata 2>/dev/null || df -h .

echo ""
echo "--- Network & SSH ---"
ip -4 addr show 2>/dev/null | grep -E "inet |^[0-9]+:" || ifconfig 2>/dev/null | head -n 20 || true
echo "SSH processes   : $(ps 2>/dev/null | grep -E 'dropbear|sshd' | grep -v grep || echo 'none detected')"

echo ""
echo "--- Vendor Init & Supervision ---"
echo "Init scripts referencing kvm_app / picokvm:"
grep -lE 'kvm_app|picokvm|jetkvm' /etc/init.d/S* 2>/dev/null || echo "  (none matched in /etc/init.d/S*)"
echo "inittab KVM/watchdog entries:"
grep -E "kvm|pico|watchdog" /etc/inittab 2>/dev/null || echo "  (none in /etc/inittab)"
echo "Running vendor KVM processes:"
ps 2>/dev/null | grep -E 'kvm_app|kvm_video|kvm_audio|kvm_display|kvm_vpn|picokvm' | grep -v grep || echo "  (none running)"

echo ""
echo "--- Watchdog Risk Check ---"
for wd in /dev/watchdog /dev/watchdog0; do
    if [ -e "$wd" ]; then
        echo "$wd : present (holders: $(find_fd_holders "$wd"))"
    else
        echo "$wd : not present"
    fi
done

echo ""
echo "--- Video / HDMI Nodes & Occupancy ---"
for dev in "$VIDEO_DEV" "$SUBDEV_DEV"; do
    if [ -e "$dev" ]; then
        echo "$dev : present (holders: $(find_fd_holders "$dev"))"
    else
        echo "$dev : MISSING"
    fi
done
if [ -r "$HDMI_STATUS_FILE" ]; then
    echo "HDMI debugfs    : $HDMI_STATUS_FILE (present)"
    head -n 10 "$HDMI_STATUS_FILE"
else
    echo "HDMI debugfs    : $HDMI_STATUS_FILE unavailable"
fi

echo ""
echo "--- Required Shared Libraries (uClibc + RKMPI) ---"
for lib in /lib/ld-uClibc.so.0 libc.so.0 librockit.so librockchip_mpp.so.1 librga.so; do
    if [ -e "$lib" ]; then
        echo "  OK  $lib"
    else
        found="$(find /lib /usr/lib /oem/usr/lib /userdata -maxdepth 3 -name "$lib" 2>/dev/null | head -n 1 || true)"
        if [ -n "$found" ]; then
            echo "  OK  $lib -> $found"
        else
            echo "  MISSING  $lib"
        fi
    fi
done

echo ""
echo "--- stream-capture Hardware Probe ---"
if [ -x "$SCRIPT_DIR/stream-capture" ]; then
    holders="$(find_fd_holders "$VIDEO_DEV")"
    if [ "$holders" != "none" ]; then
        echo "SKIP stream-capture --probe: $VIDEO_DEV is currently held by: $holders"
        echo "Run $SCRIPT_DIR/takeover.sh first to release vendor video capture safely."
    else
        "$SCRIPT_DIR/stream-capture" --probe --video-dev "$VIDEO_DEV" --subdev "$SUBDEV_DEV" --hdmi-status-file "$HDMI_STATUS_FILE" || true
    fi
else
    echo "stream-capture binary not present in $SCRIPT_DIR yet."
fi
echo "=== Probe Complete ==="
