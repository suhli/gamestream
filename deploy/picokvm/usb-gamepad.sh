#!/bin/sh
# SPDX-License-Identifier: MIT OR Apache-2.0
# Reversible, runtime-only Linux ConfigFS USB HID gamepad switcher for Luckfox PicoKVM.
#
# Hardware note (verified on RV1106G3 Linux 5.10 dwc3 + Nintendo Switch 2 Dock):
# - Rockchip 5.10 android_configfs requires reusing the primary gadget directory
#   (`/sys/kernel/config/usb_gadget/kvm`); binding a second gadget directory stalls EP0.
# - This script NEVER modifies /etc/init.d, /etc/inittab, DTB, or firmware.
# - All original `/sys/kernel/config/usb_gadget/kvm` attributes and function symlinks
#   are snapshotted to /run/gamestream/usb_gadget.state before switching and fully
#   restored by `./usb-gamepad.sh restore` (also called automatically by `./restore.sh`).
#
# Usage:
#   ./usb-gamepad.sh enable   # Switch OTG gadget to Switch-compatible wired HID gamepad
#   ./usb-gamepad.sh restore  # Restore original vendor PicoKVM USB gadget
#   ./usb-gamepad.sh status   # Show current UDC and HID gadget status

set -eu

if [ "$(id -u)" -ne 0 ]; then
    echo "ERROR: usb-gamepad.sh must run as root." >&2
    exit 1
fi

CMD="${1:-status}"
GADGET_DIR="${USB_GADGET_DIR:-/sys/kernel/config/usb_gadget/kvm}"
FUNC_NAME="hid.gs0"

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

STATE_FILE="${RUNTIME_DIR}/usb_gadget.state"
HIDG_LINK="${RUNTIME_DIR}/hidg-gamepad"
LOCK_DIR="${RUNTIME_DIR}/usb-gadget.lock"

if [ -L "$STATE_FILE" ]; then
    echo "ERROR: Refusing symlink state file $STATE_FILE" >&2
    exit 1
fi

detect_udc() {
    if [ -n "${USB_UDC:-}" ] && [ -d "/sys/class/udc/${USB_UDC}" ]; then
        echo "$USB_UDC"
        return 0
    fi
    for d in /sys/class/udc/*; do
        [ -e "$d" ] || continue
        basename "$d"
        return 0
    done
    return 1
}

find_hidg_dev() {
    dev_mm="$(cat "${GADGET_DIR}/functions/${FUNC_NAME}/dev" 2>/dev/null || true)"
    case "$dev_mm" in
        *:*)
            minor="${dev_mm#*:}"
            candidate="/dev/hidg${minor}"
            i=0
            while [ "$i" -lt 30 ]; do
                if [ -c "$candidate" ]; then
                    echo "$candidate"
                    return 0
                fi
                sleep 0.1
                i=$((i + 1))
            done
            ;;
    esac
    return 1
}

write_switch_hid_report_desc() {
    # Clean-room 90-byte Switch-compatible wired HID gamepad report descriptor:
    # 14 buttons + 2-bit padding, 4-bit HAT switch + 4-bit padding, 4x 8-bit axes
    # (LX, LY, RX, RY), 1x vendor input byte, 8x vendor output bytes.
    # Must be written in a single open/write to ConfigFS bin_attribute `report_desc`.
    printf '\x05\x01\x09\x05\xa1\x01\x15\x00\x25\x01\x35\x00\x45\x01\x75\x01\x95\x0e\x05\x09\x19\x01\x29\x0e\x81\x02\x95\x02\x81\x01\x05\x01\x25\x07\x46\x3b\x01\x75\x04\x95\x01\x65\x14\x09\x39\x81\x42\x65\x00\x95\x01\x81\x01\x26\xff\x00\x46\xff\x00\x09\x30\x09\x31\x09\x32\x09\x35\x75\x08\x95\x04\x81\x02\x06\x00\xff\x09\x20\x95\x01\x81\x02\x0a\x21\x26\x95\x08\x91\x02\xc0' \
        > "${GADGET_DIR}/functions/${FUNC_NAME}/report_desc"
}

show_status() {
    udc="$(detect_udc || true)"
    echo "Gadget dir  : ${GADGET_DIR}"
    echo "UDC         : ${udc:-none}"
    if [ -n "$udc" ] && [ -r "/sys/class/udc/${udc}/state" ]; then
        echo "UDC state   : $(cat "/sys/class/udc/${udc}/state") ($(cat "/sys/class/udc/${udc}/current_speed" 2>/dev/null || echo unknown))"
    fi
    if [ -d "$GADGET_DIR" ]; then
        echo "Bound UDC   : $(cat "${GADGET_DIR}/UDC" 2>/dev/null || true)"
        echo "VID:PID     : $(cat "${GADGET_DIR}/idVendor" 2>/dev/null || true):$(cat "${GADGET_DIR}/idProduct" 2>/dev/null || true)"
        echo "Product     : $(cat "${GADGET_DIR}/strings/0x409/product" 2>/dev/null || true)"
    fi
    if [ -L "$HIDG_LINK" ]; then
        echo "HID link    : ${HIDG_LINK} -> $(readlink "$HIDG_LINK" 2>/dev/null || true)"
    else
        echo "HID link    : not active"
    fi
    if [ -f "$STATE_FILE" ]; then
        echo "Saved state : ${STATE_FILE}"
    else
        echo "Saved state : none (vendor defaults active)"
    fi
}

if [ "$CMD" = "status" ]; then
    show_status
    exit 0
fi

if ! mkdir "$LOCK_DIR" 2>/dev/null; then
    echo "ERROR: Another usb-gamepad operation is in progress ($LOCK_DIR exists)." >&2
    exit 1
fi
trap 'rmdir "$LOCK_DIR" 2>/dev/null || true' EXIT

case "$CMD" in
    enable)
        if [ ! -d "$GADGET_DIR" ]; then
            echo "ERROR: ConfigFS gadget directory not found: $GADGET_DIR" >&2
            exit 1
        fi
        udc="$(detect_udc || true)"
        if [ -z "$udc" ]; then
            echo "ERROR: No USB Device Controller found under /sys/class/udc/" >&2
            exit 1
        fi

        # Snapshot original vendor gadget state once before any modification.
        if [ ! -f "$STATE_FILE" ]; then
            orig_udc="$(cat "${GADGET_DIR}/UDC" 2>/dev/null || true)"
            orig_vid="$(cat "${GADGET_DIR}/idVendor" 2>/dev/null || true)"
            orig_pid="$(cat "${GADGET_DIR}/idProduct" 2>/dev/null || true)"
            orig_bcd="$(cat "${GADGET_DIR}/bcdDevice" 2>/dev/null || true)"
            orig_bmattr="$(cat "${GADGET_DIR}/configs/c.1/bmAttributes" 2>/dev/null || true)"
            orig_maxp="$(cat "${GADGET_DIR}/configs/c.1/MaxPower" 2>/dev/null || true)"
            orig_mfg="$(cat "${GADGET_DIR}/strings/0x409/manufacturer" 2>/dev/null || true)"
            orig_prod="$(cat "${GADGET_DIR}/strings/0x409/product" 2>/dev/null || true)"
            orig_ser="$(cat "${GADGET_DIR}/strings/0x409/serialnumber" 2>/dev/null || true)"
            orig_funcs=""
            for entry in "${GADGET_DIR}/configs/c.1/"*; do
                [ -L "$entry" ] || continue
                fname="$(basename "$entry")"
                [ "$fname" = "$FUNC_NAME" ] && continue
                orig_funcs="${orig_funcs:+${orig_funcs} }${fname}"
            done
            # If kvm/UDC was previously unbound manually, remember the detected UDC for restore.
            if [ -z "$orig_udc" ]; then
                orig_udc="$udc"
            fi
            umask 077
            {
                printf 'ORIG_UDC=%s\n' "$orig_udc"
                printf 'ORIG_VID=%s\n' "$orig_vid"
                printf 'ORIG_PID=%s\n' "$orig_pid"
                printf 'ORIG_BCD_DEV=%s\n' "$orig_bcd"
                printf 'ORIG_BM_ATTR=%s\n' "$orig_bmattr"
                printf 'ORIG_MAX_POWER=%s\n' "$orig_maxp"
                printf 'ORIG_MFG=%s\n' "$orig_mfg"
                printf 'ORIG_PROD=%s\n' "$orig_prod"
                printf 'ORIG_SER=%s\n' "$orig_ser"
                printf 'ORIG_FUNCS=%s\n' "$orig_funcs"
            } > "${STATE_FILE}.tmp"
            mv "${STATE_FILE}.tmp" "$STATE_FILE"
        fi

        # Fast-path idempotency: if already bound with hid.gs0 and 0f0d:0092, just refresh symlink.
        cur_udc="$(cat "${GADGET_DIR}/UDC" 2>/dev/null || true)"
        cur_vid="$(cat "${GADGET_DIR}/idVendor" 2>/dev/null || true)"
        cur_pid="$(cat "${GADGET_DIR}/idProduct" 2>/dev/null || true)"
        if [ "$cur_udc" = "$udc" ] && [ "$cur_vid" = "0x0f0d" ] && [ "$cur_pid" = "0x0092" ] && \
           [ -L "${GADGET_DIR}/configs/c.1/${FUNC_NAME}" ]; then
            hidg_dev="$(find_hidg_dev || true)"
            if [ -n "$hidg_dev" ]; then
                ln -sfn "$hidg_dev" "$HIDG_LINK"
                echo "Switch HID gamepad already active on ${hidg_dev} (${HIDG_LINK}, UDC state=$(cat "/sys/class/udc/${udc}/state" 2>/dev/null || echo unknown))."
                exit 0
            fi
        fi

        echo "" > "${GADGET_DIR}/UDC" 2>/dev/null || true

        for entry in "${GADGET_DIR}/configs/c.1/"*; do
            [ -L "$entry" ] || continue
            rm -f "$entry"
        done

        if [ ! -d "${GADGET_DIR}/functions/${FUNC_NAME}" ]; then
            mkdir -p "${GADGET_DIR}/functions/${FUNC_NAME}"
            echo 0 > "${GADGET_DIR}/functions/${FUNC_NAME}/protocol"
            echo 0 > "${GADGET_DIR}/functions/${FUNC_NAME}/subclass"
            echo 8 > "${GADGET_DIR}/functions/${FUNC_NAME}/report_length"
            echo 0 > "${GADGET_DIR}/functions/${FUNC_NAME}/no_out_endpoint"
            write_switch_hid_report_desc
        fi

        echo 0x0f0d > "${GADGET_DIR}/idVendor"
        echo 0x0092 > "${GADGET_DIR}/idProduct"
        echo 0x0100 > "${GADGET_DIR}/bcdDevice"
        mkdir -p "${GADGET_DIR}/strings/0x409"
        echo "HORI CO.,LTD." > "${GADGET_DIR}/strings/0x409/manufacturer"
        echo "POKKEN CONTROLLER" > "${GADGET_DIR}/strings/0x409/product"
        echo "000000000001" > "${GADGET_DIR}/strings/0x409/serialnumber"
        echo 0x80 > "${GADGET_DIR}/configs/c.1/bmAttributes"
        echo 250 > "${GADGET_DIR}/configs/c.1/MaxPower"

        ln -s "${GADGET_DIR}/functions/${FUNC_NAME}" "${GADGET_DIR}/configs/c.1/${FUNC_NAME}"
        echo "$udc" > "${GADGET_DIR}/UDC"

        hidg_dev="$(find_hidg_dev || true)"
        if [ -z "$hidg_dev" ]; then
            echo "ERROR: Switch HID gadget bound to ${udc}, but /dev/hidg* node did not appear." >&2
            exit 1
        fi
        ln -sfn "$hidg_dev" "$HIDG_LINK"

        i=0
        udc_state="unknown"
        while [ "$i" -lt 30 ]; do
            udc_state="$(cat "/sys/class/udc/${udc}/state" 2>/dev/null || echo unknown)"
            [ "$udc_state" = "configured" ] && break
            sleep 0.1
            i=$((i + 1))
        done

        echo "Switch HID gamepad enabled: ${HIDG_LINK} -> ${hidg_dev} (UDC=${udc}, state=${udc_state})."
        ;;

    restore)
        if [ ! -f "$STATE_FILE" ]; then
            rm -f "$HIDG_LINK"
            echo "No saved USB gadget state at ${STATE_FILE}; nothing to restore."
            exit 0
        fi
        owner_uid="$(stat -c '%u' "$STATE_FILE" 2>/dev/null || ls -ln "$STATE_FILE" | awk '{print $3}')"
        if [ "${owner_uid:-999}" != "0" ]; then
            echo "ERROR: Refusing non-root owned USB gadget state file ($STATE_FILE, uid=${owner_uid})." >&2
            exit 1
        fi

        ORIG_UDC=""
        ORIG_VID=""
        ORIG_PID=""
        ORIG_BCD_DEV=""
        ORIG_BM_ATTR=""
        ORIG_MAX_POWER=""
        ORIG_MFG=""
        ORIG_PROD=""
        ORIG_SER=""
        ORIG_FUNCS=""
        while IFS='=' read -r k v; do
            case "$k" in
                ORIG_UDC)       ORIG_UDC="$v" ;;
                ORIG_VID)       ORIG_VID="$v" ;;
                ORIG_PID)       ORIG_PID="$v" ;;
                ORIG_BCD_DEV)   ORIG_BCD_DEV="$v" ;;
                ORIG_BM_ATTR)   ORIG_BM_ATTR="$v" ;;
                ORIG_MAX_POWER) ORIG_MAX_POWER="$v" ;;
                ORIG_MFG)       ORIG_MFG="$v" ;;
                ORIG_PROD)      ORIG_PROD="$v" ;;
                ORIG_SER)       ORIG_SER="$v" ;;
                ORIG_FUNCS)     ORIG_FUNCS="$v" ;;
            esac
        done < "$STATE_FILE"

        rm -f "$HIDG_LINK"

        if [ -d "$GADGET_DIR" ]; then
            echo "" > "${GADGET_DIR}/UDC" 2>/dev/null || true
            sleep 0.2
            rm -f "${GADGET_DIR}/configs/c.1/${FUNC_NAME}"
            # Note: intentionally keep functions/${FUNC_NAME} directory instead of rmdir
            # to avoid a Linux 5.10 f_hid/dwc3 teardown UAF after active HID IN transfers.

            [ -n "$ORIG_VID" ] && echo "$ORIG_VID" > "${GADGET_DIR}/idVendor"
            [ -n "$ORIG_PID" ] && echo "$ORIG_PID" > "${GADGET_DIR}/idProduct"
            [ -n "$ORIG_BCD_DEV" ] && echo "$ORIG_BCD_DEV" > "${GADGET_DIR}/bcdDevice"
            [ -n "$ORIG_BM_ATTR" ] && echo "$ORIG_BM_ATTR" > "${GADGET_DIR}/configs/c.1/bmAttributes"
            [ -n "$ORIG_MAX_POWER" ] && echo "$ORIG_MAX_POWER" > "${GADGET_DIR}/configs/c.1/MaxPower"
            [ -n "$ORIG_MFG" ] && echo "$ORIG_MFG" > "${GADGET_DIR}/strings/0x409/manufacturer"
            [ -n "$ORIG_PROD" ] && echo "$ORIG_PROD" > "${GADGET_DIR}/strings/0x409/product"
            [ -n "$ORIG_SER" ] && echo "$ORIG_SER" > "${GADGET_DIR}/strings/0x409/serialnumber"

            for fname in $ORIG_FUNCS; do
                if [ -d "${GADGET_DIR}/functions/${fname}" ] && [ ! -e "${GADGET_DIR}/configs/c.1/${fname}" ]; then
                    ln -s "${GADGET_DIR}/functions/${fname}" "${GADGET_DIR}/configs/c.1/${fname}"
                fi
            done

            if [ -n "$ORIG_UDC" ] && [ -d "/sys/class/udc/${ORIG_UDC}" ]; then
                echo "$ORIG_UDC" > "${GADGET_DIR}/UDC"
            fi
        fi

        rm -f "$STATE_FILE"
        echo "Original PicoKVM USB gadget restored (VID:PID=${ORIG_VID:-?}:${ORIG_PID:-?}, funcs='${ORIG_FUNCS}')."
        ;;

    *)
        echo "Usage: $0 {enable|restore|status}" >&2
        exit 1
        ;;
esac
