#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Run standalone hardware HDMI capture test on PicoKVM, download the raw Annex-B stream
# via `scp -O`, and strictly verify real decodability locally with `ffprobe` and `ffmpeg`.
#
# Usage:
#   KVM_HOST=192.168.1.50 bash scripts/test-hdmi.sh [h264|h265] [duration_secs] [bitrate_kbps]

set -euo pipefail

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
# shellcheck source=scripts/_common.sh
source "${SCRIPT_DIR}/_common.sh"

CODEC="${1:-h264}"
DURATION="${2:-10}"
BITRATE="${3:-15000}"
REQUIRE_FFMPEG="${REQUIRE_FFMPEG:-1}"

case "${CODEC}" in
    h264|h265) ;;
    *)
        echo "ERROR: Invalid codec '${CODEC}' (expected h264 or h265)." >&2
        exit 1
        ;;
esac
if ! [[ "${DURATION}" =~ ^[1-9][0-9]*$ ]] || [ "${DURATION}" -gt 3600 ]; then
    echo "ERROR: Invalid duration '${DURATION}' (expected integer 1..3600 seconds)." >&2
    exit 1
fi
if ! [[ "${BITRATE}" =~ ^[1-9][0-9]*$ ]] || [ "${BITRATE}" -lt 100 ] || [ "${BITRATE}" -gt 200000 ]; then
    echo "ERROR: Invalid bitrate '${BITRATE}' (expected integer 100..200000 kbps)." >&2
    exit 1
fi

EXT="${CODEC}"
LOCAL_OUT="${LOCAL_CAPTURE_DIR:-${SCRIPT_DIR}/../dist}/capture_${CODEC}_$(date +%Y%m%d_%H%M%S).${EXT}"

require_kvm_host
mkdir -p "$(dirname "${LOCAL_OUT}")"

# Read device overrides from env or board streamd.toml so probe/capture match takeover
read_remote_toml_str() {
    local key="$1"
    local def="$2"
    kvm_ssh "sh -eu" <<EOF
cfg='${KVM_DEPLOY_DIR}/streamd.toml'
if [ -r "\$cfg" ]; then
    raw="\$(awk -v k='${key}' '
        /^[ \t]*\[rv1106\][ \t]*(#.*)?\$/ { in_sec=1; next }
        /^[ \t]*\[/ { in_sec=0 }
        in_sec && \$0 ~ "^[ \t]*" k "[ \t]*=" { print \$0; exit }
    ' "\$cfg" 2>/dev/null || true)"
    if [ -n "\$raw" ]; then
        val="\$(printf '%s\n' "\$raw" | sed -n 's/^[ \t]*[^=]*=[ \t]*"\([^"\\\\]*\)"[ \t]*\(#.*\)\{0,1\}\$/\1/p')"
        if [ -z "\$val" ]; then
            echo "ERROR: Unsupported TOML syntax for [rv1106].${key}" >&2
            exit 1
        fi
        printf '%s\n' "\$val"
        exit 0
    fi
fi
printf '%s\n' '${def}'
EOF
}

VIDEO_DEV="${VIDEO_DEV:-$(read_remote_toml_str video_device /dev/video0)}"
SUBDEV_DEV="${SUBDEV_DEV:-$(read_remote_toml_str subdev_device /dev/v4l-subdev2)}"
HDMI_STATUS_FILE="${HDMI_STATUS_FILE:-$(read_remote_toml_str hdmi_status_file /sys/kernel/debug/4-0050/hdmirx/status)}"

REMOTE_TMP_DIR="$(kvm_ssh "umask 077 && mktemp -d /tmp/gamestream-cap.XXXXXX")"
REMOTE_OUT="${REMOTE_TMP_DIR}/capture.${EXT}"
cleanup_remote() {
    if [ -n "${REMOTE_TMP_DIR:-}" ]; then
        kvm_ssh "rm -rf '${REMOTE_TMP_DIR}'" >/dev/null 2>&1 || true
    fi
}
trap cleanup_remote EXIT

echo "=== [1/4] Running stream-capture --probe on ${KVM_HOST} (${VIDEO_DEV}, ${SUBDEV_DEV}) ==="
kvm_ssh "'${KVM_DEPLOY_DIR}/stream-capture' --probe --codec '${CODEC}' --video-dev '${VIDEO_DEV}' --subdev '${SUBDEV_DEV}' --hdmi-status-file '${HDMI_STATUS_FILE}'"

echo ""
echo "=== [2/4] Capturing ${DURATION}s of ${CODEC} @ ${BITRATE}kbps to ${REMOTE_OUT} ==="
kvm_ssh "'${KVM_DEPLOY_DIR}/stream-capture' --capture-test --codec '${CODEC}' --duration '${DURATION}' --bitrate '${BITRATE}' --video-dev '${VIDEO_DEV}' --subdev '${SUBDEV_DEV}' --hdmi-status-file '${HDMI_STATUS_FILE}' --output '${REMOTE_OUT}'"

echo ""
echo "=== [3/4] Downloading ${REMOTE_OUT} -> ${LOCAL_OUT} via scp -O ==="
kvm_scp_get "${REMOTE_OUT}" "${LOCAL_OUT}"
if [ ! -s "${LOCAL_OUT}" ]; then
    echo "ERROR: Downloaded bitstream is empty: ${LOCAL_OUT}" >&2
    exit 1
fi
ls -lh "${LOCAL_OUT}"

echo ""
echo "=== [4/4] Strictly verifying real decodability with ffprobe & ffmpeg ==="
if ! command -v ffprobe >/dev/null 2>&1 || ! command -v ffmpeg >/dev/null 2>&1; then
    if [ "${REQUIRE_FFMPEG}" = "1" ]; then
        echo "ERROR: ffprobe/ffmpeg not installed locally; cannot verify decodability (set REQUIRE_FFMPEG=0 to skip)." >&2
        exit 1
    fi
    echo "SKIPPED: ffprobe/ffmpeg not installed locally (REQUIRE_FFMPEG=0)."
    exit 0
fi

ffprobe -v error -count_frames -show_streams -show_format "${LOCAL_OUT}"
decoded_frames="$(ffprobe -v error -count_frames -select_streams v:0 -show_entries stream=nb_read_frames -of default=nw=1:nk=1 "${LOCAL_OUT}" | tr -d '\r')"
if ! [[ "${decoded_frames}" =~ ^[1-9][0-9]*$ ]]; then
    echo "ERROR: ffprobe reported invalid/zero decoded frame count ('${decoded_frames:-empty}') for ${LOCAL_OUT}" >&2
    exit 1
fi

ffmpeg -v error -xerror -err_detect explode -i "${LOCAL_OUT}" -f null -
echo "SUCCESS: ffmpeg strictly decoded ${decoded_frames} frames from ${LOCAL_OUT} with zero errors."
