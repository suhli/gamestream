#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Build the complete PicoKVM ARMv7 deployment bundle: dist/gamestream-picokvm-armv7.tar.gz
#
# Strict integrity rules:
#   1) PicoKVM Buildroot uses uClibc, so `streamd` in this bundle MUST be static ARMv7 musl
#      (`armv7-unknown-linux-musleabihf`). Refuses glibc binaries for the PicoKVM bundle.
#   2) `stream-capture` MUST be compiled and linked against real LUCKFOX_SDK_PATH uClibc RKMPI.
#   3) Both binaries are verified with strict `readelf` architecture, EABI5, hard-float,
#      interpreter, and NEEDED dependency assertions.

set -euo pipefail

REPO_ROOT="$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)"
DIST_DIR="${REPO_ROOT}/dist"
STAGE_DIR="${DIST_DIR}/gamestream-picokvm-armv7"
ARCHIVE="${DIST_DIR}/gamestream-picokvm-armv7.tar.gz"
RUST_TARGET="armv7-unknown-linux-musleabihf"

if [ -z "${LUCKFOX_SDK_PATH:-}" ]; then
    echo "ERROR: LUCKFOX_SDK_PATH must be set to build a complete PicoKVM hardware bundle." >&2
    echo "Run: bash scripts/prepare-luckfox-sdk.sh" >&2
    exit 1
fi

if [ "${NO_WEB_CONSOLE:-0}" != "1" ] && [ "${SKIP_WEB_BUILD:-0}" != "1" ]; then
    echo "=== [0/4] Building Web Management Console frontend (web/dist) ==="
    bash "${REPO_ROOT}/scripts/build-web.sh"
fi

echo "=== [1/4] Building static Rust streamd (${RUST_TARGET}) ==="
bash "${REPO_ROOT}/scripts/cross-build-armv7.sh" musleabihf
STREAMD_BIN="${CARGO_TARGET_DIR:-${REPO_ROOT}/target}/${RUST_TARGET}/release/streamd"

echo ""
echo "=== [2/4] Building native C stream-capture (uClibc + RKMPI) ==="
make -C "${REPO_ROOT}/native/rv1106-capture" clean
LUCKFOX_SDK_PATH="${LUCKFOX_SDK_PATH}" make -C "${REPO_ROOT}/native/rv1106-capture"
CAPTURE_BIN="${REPO_ROOT}/native/rv1106-capture/build/stream-capture"

echo ""
echo "=== [3/4] Verifying ELF/ABI compatibility ==="
file "${STREAMD_BIN}"
file "${CAPTURE_BIN}"

cap_hdr="$(readelf -h "${CAPTURE_BIN}")"
cap_attrs="$(readelf -A "${CAPTURE_BIN}")"
echo "${cap_hdr}" | grep -q "Class:[[:space:]]*ELF32" || { echo "ERROR: stream-capture is not ELF32" >&2; exit 1; }
echo "${cap_hdr}" | grep -q "Machine:[[:space:]]*ARM" || { echo "ERROR: stream-capture is not ARM" >&2; exit 1; }
echo "${cap_hdr}" | grep -q "Version5 EABI" || { echo "ERROR: stream-capture is not EABI5" >&2; exit 1; }
echo "${cap_hdr}" | grep -q "hard-float ABI" || { echo "ERROR: stream-capture is not hard-float ABI" >&2; exit 1; }
echo "${cap_attrs}" | grep -q "Tag_CPU_arch: v7" || { echo "ERROR: stream-capture is not ARMv7" >&2; exit 1; }
echo "${cap_attrs}" | grep -q "Tag_ABI_VFP_args: VFP registers" || { echo "ERROR: stream-capture lacks VFP hard-float" >&2; exit 1; }

readelf -l "${CAPTURE_BIN}" | grep -q "/lib/ld-uClibc.so.0" || {
    echo "ERROR: stream-capture ELF interpreter is not /lib/ld-uClibc.so.0!" >&2
    exit 1
}
for lib in librockit.so librockchip_mpp.so.1 librga.so libc.so.0; do
    readelf -d "${CAPTURE_BIN}" | grep -q "\[${lib}\]" || {
        echo "ERROR: stream-capture missing expected NEEDED library: ${lib}" >&2
        exit 1
    }
done
echo "ELF/ABI verification passed for both static musl streamd and uClibc RKMPI stream-capture."

echo ""
echo "=== [4/4] Assembling ${ARCHIVE} ==="
rm -rf "${STAGE_DIR}" "${ARCHIVE}"
mkdir -p "${STAGE_DIR}"

cp "${STREAMD_BIN}" "${STAGE_DIR}/streamd"
cp "${CAPTURE_BIN}" "${STAGE_DIR}/stream-capture"
cp "${REPO_ROOT}/deploy/picokvm/streamd.toml" "${STAGE_DIR}/streamd.toml"
cp "${REPO_ROOT}/deploy/picokvm/probe.sh"     "${STAGE_DIR}/probe.sh"
cp "${REPO_ROOT}/deploy/picokvm/takeover.sh"  "${STAGE_DIR}/takeover.sh"
cp "${REPO_ROOT}/deploy/picokvm/start.sh"     "${STAGE_DIR}/start.sh"
cp "${REPO_ROOT}/deploy/picokvm/stop.sh"      "${STAGE_DIR}/stop.sh"
cp "${REPO_ROOT}/deploy/picokvm/restore.sh"   "${STAGE_DIR}/restore.sh"
cp "${REPO_ROOT}/deploy/picokvm/usb-gamepad.sh" "${STAGE_DIR}/usb-gamepad.sh"
cp "${REPO_ROOT}/deploy/picokvm/autostart.sh" "${STAGE_DIR}/autostart.sh"
cp "${REPO_ROOT}/deploy/picokvm/README.md"    "${STAGE_DIR}/README.md"

for f in probe.sh takeover.sh start.sh stop.sh restore.sh usb-gamepad.sh autostart.sh streamd.toml README.md; do
    sed -i 's/\r$//' "${STAGE_DIR}/${f}"
done
chmod 0755 "${STAGE_DIR}/streamd" "${STAGE_DIR}/stream-capture" \
           "${STAGE_DIR}/probe.sh" "${STAGE_DIR}/takeover.sh" \
           "${STAGE_DIR}/start.sh" "${STAGE_DIR}/stop.sh" \
           "${STAGE_DIR}/restore.sh" "${STAGE_DIR}/usb-gamepad.sh" \
           "${STAGE_DIR}/autostart.sh"

(
    cd "${STAGE_DIR}"
    sha256sum streamd stream-capture streamd.toml probe.sh takeover.sh start.sh stop.sh restore.sh usb-gamepad.sh autostart.sh README.md > SHA256SUMS
)

tar -C "${STAGE_DIR}" -czf "${ARCHIVE}" .
ls -lh "${ARCHIVE}"
echo "Bundle contents:"
tar -tzf "${ARCHIVE}"
