#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# One-command hardware validation workflow for Luckfox PicoKVM:
#   1) Validate arguments upfront (codec, bounded duration)
#   2) Read-only board probe
#   3) Deploy verified ARMv7 bundle to /userdata/gamestream (preserving existing streamd.toml)
#   4) Safe, operation-scoped takeover of vendor kvm_app/kvm_video
#   5) Hardware HDMI capture test + download + local strict ffprobe/ffmpeg decode check
#   6) Operation-scoped restore (restores ONLY state owned by this run; never touches pre-existing
#      deployments if takeover refused before creating state)
#
# Usage:
#   KVM_HOST=192.168.1.50 bash scripts/e2e-board-validate.sh [h264|h265] [duration_secs]

set -euo pipefail

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
# shellcheck source=scripts/_common.sh
source "${SCRIPT_DIR}/_common.sh"

CODEC="${1:-h264}"
DURATION="${2:-10}"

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

OP_ID="e2e-$(date +%s)-$$"
TAKEOVER_ATTEMPTED=0

cleanup() {
    local rc=$?
    if [ "$TAKEOVER_ATTEMPTED" -eq 1 ]; then
        echo ""
        echo "=== [Cleanup] Restoring vendor PicoKVM service for op=${OP_ID} ==="
        if ! bash "${SCRIPT_DIR}/restore.sh" --op-id "${OP_ID}"; then
            echo "ERROR: restore.sh failed; inspect board manually and check /run/gamestream/takeover.state." >&2
            if [ "$rc" -eq 0 ]; then
                rc=1
            fi
        fi
    fi
    exit "$rc"
}
trap cleanup EXIT

require_kvm_host

echo "=== Step 1/5: Read-only board probe ==="
bash "${SCRIPT_DIR}/probe-board.sh"

echo ""
echo "=== Step 2/5: Deploy bundle to ${KVM_DEPLOY_DIR} ==="
bash "${SCRIPT_DIR}/deploy.sh"

echo ""
echo "=== Step 3/5: Safe vendor takeover (op=${OP_ID}) ==="
TAKEOVER_ATTEMPTED=1
TAKEOVER_OP_ID="${OP_ID}" bash "${SCRIPT_DIR}/takeover.sh"

echo ""
echo "=== Step 4/5: Hardware HDMI capture test (${CODEC}, ${DURATION}s) + local decode verify ==="
bash "${SCRIPT_DIR}/test-hdmi.sh" "${CODEC}" "${DURATION}"

echo ""
echo "=== Step 5/5: Vendor service will be restored automatically on exit ==="
