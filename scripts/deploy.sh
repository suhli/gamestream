#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Deploy dist/gamestream-picokvm-armv7.tar.gz to Luckfox PicoKVM (/userdata/gamestream)
# using BusyBox-compatible SSH + `scp -O`.
# Stages into a private per-run directory and verifies SHA256SUMS BEFORE activating,
# preserving any existing board streamd.toml unless OVERWRITE_CONFIG=1 is set.

set -euo pipefail

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
# shellcheck source=scripts/_common.sh
source "${SCRIPT_DIR}/_common.sh"

ARCHIVE="${1:-${SCRIPT_DIR}/../dist/gamestream-picokvm-armv7.tar.gz}"
MIN_FREE_KB="${MIN_FREE_KB:-32768}"
OVERWRITE_CONFIG="${OVERWRITE_CONFIG:-0}"

require_kvm_host
if [ ! -f "${ARCHIVE}" ]; then
    echo "ERROR: Deployment bundle not found: ${ARCHIVE}" >&2
    echo "Run bash scripts/build-package.sh first (with LUCKFOX_SDK_PATH set)." >&2
    exit 1
fi

echo "=== Pre-flight checks on ${KVM_USER}@${KVM_HOST} ==="
kvm_ssh "sh -eu" <<EOF
parent_dir="\$(dirname '${KVM_DEPLOY_DIR}')"
mkdir -p "\$parent_dir"
avail_kb="\$(df -k "\$parent_dir" | awk 'NR==2 {print \$4}')"
echo "Available space on \$parent_dir: \${avail_kb} KiB (required >= ${MIN_FREE_KB} KiB)"
if [ "\${avail_kb:-0}" -lt "${MIN_FREE_KB}" ]; then
    echo "ERROR: Insufficient free space on target device." >&2
    exit 1
fi

missing=""
for lib in librockit.so librockchip_mpp.so.1 librga.so libc.so.0; do
    if ! find /lib /usr/lib /oem/usr/lib -maxdepth 3 -name "\$lib" 2>/dev/null | grep -q .; then
        missing="\${missing} \${lib}"
    fi
done
if [ -n "\$missing" ]; then
    echo "ERROR: Missing required vendor runtime libraries on board:\${missing}" >&2
    exit 1
fi
echo "Required uClibc + RKMPI libraries verified on board."
EOF

REMOTE_STAGE="$(kvm_ssh "umask 077 && mktemp -d /tmp/gamestream-deploy.XXXXXX")"
cleanup_remote() {
    if [ -n "${REMOTE_STAGE:-}" ]; then
        kvm_ssh "rm -rf '${REMOTE_STAGE}'" >/dev/null 2>&1 || true
    fi
}
trap cleanup_remote EXIT

REMOTE_ARCHIVE="${REMOTE_STAGE}/bundle.tar.gz"
echo "=== Uploading ${ARCHIVE} to private staging dir via scp -O ==="
kvm_scp_put "${ARCHIVE}" "${REMOTE_ARCHIVE}"

echo "=== Verifying SHA256SUMS in staging dir BEFORE activating ${KVM_DEPLOY_DIR} ==="
kvm_ssh "sh -eu" <<EOF
mkdir -p '${REMOTE_STAGE}/unpacked'
gzip -dc '${REMOTE_ARCHIVE}' | tar -xf - -C '${REMOTE_STAGE}/unpacked'
cd '${REMOTE_STAGE}/unpacked'
chmod 0755 streamd stream-capture probe.sh takeover.sh start.sh stop.sh restore.sh usb-gamepad.sh autostart.sh
sha256sum -c SHA256SUMS

mkdir -p '${KVM_DEPLOY_DIR}'
for item in streamd stream-capture probe.sh takeover.sh start.sh stop.sh restore.sh usb-gamepad.sh autostart.sh README.md SHA256SUMS; do
    cp -f "\$item" '${KVM_DEPLOY_DIR}/'"\$item.new"
    mv -f '${KVM_DEPLOY_DIR}/'"\$item.new" '${KVM_DEPLOY_DIR}/'"\$item"
done
if [ -f '${KVM_DEPLOY_DIR}/streamd.toml' ] && [ '${OVERWRITE_CONFIG}' != '1' ]; then
    cp -f streamd.toml '${KVM_DEPLOY_DIR}/streamd.toml.default'
    echo "Preserved existing ${KVM_DEPLOY_DIR}/streamd.toml (saved new defaults to streamd.toml.default; set OVERWRITE_CONFIG=1 to replace)."
else
    cp -f streamd.toml '${KVM_DEPLOY_DIR}/streamd.toml.new'
    mv -f '${KVM_DEPLOY_DIR}/streamd.toml.new' '${KVM_DEPLOY_DIR}/streamd.toml'
fi
sync
ls -lh '${KVM_DEPLOY_DIR}'
EOF

echo "Deployment complete: ${KVM_DEPLOY_DIR}"
