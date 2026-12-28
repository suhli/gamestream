#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Cross-compile Rust `streamd` for Luckfox PicoKVM Base (RV1106G3, ARMv7-A Cortex-A7, hard-float)
# and enforce strict ELF/ABI assertions via `readelf` and `file`.
#
# Usage:
#   bash scripts/cross-build-armv7.sh [musleabihf|gnueabihf]

set -euo pipefail

MODE="${1:-musleabihf}"

case "$MODE" in
  musleabihf)
    TARGET="armv7-unknown-linux-musleabihf"
    CROSS_CC="${CROSS_CC:-$(command -v arm-linux-musleabihf-gcc || command -v arm-linux-gcc || echo arm-linux-musleabihf-gcc)}"
    export CC_armv7_unknown_linux_musleabihf="$CROSS_CC"
    export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_MUSLEABIHF_LINKER="$CROSS_CC"
    ;;
  gnueabihf)
    TARGET="armv7-unknown-linux-gnueabihf"
    CROSS_CC="${CROSS_CC:-$(command -v arm-linux-gnueabihf-gcc || command -v arm-linux-gcc || echo arm-linux-gnueabihf-gcc)}"
    export CC_armv7_unknown_linux_gnueabihf="$CROSS_CC"
    export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_LINKER="$CROSS_CC"
    ;;
  *)
    echo "Unknown target mode: $MODE (expected musleabihf or gnueabihf)" >&2
    exit 1
    ;;
esac

if ! command -v "$CROSS_CC" >/dev/null 2>&1 && [ ! -x "$CROSS_CC" ]; then
    echo "ERROR: ARMv7 cross-compiler not found: $CROSS_CC" >&2
    exit 1
fi

rustup target add "$TARGET"
if [ "${NO_WEB_CONSOLE:-0}" = "1" ]; then
    echo "Building minimal headless streamd (web-console feature disabled)"
    cargo build --release --target "$TARGET" -p streamd --no-default-features --features "backend-test,backend-rv1106,backend-usb-gadget"
else
    cargo build --release --target "$TARGET" -p streamd
fi

OUT_BIN="${CARGO_TARGET_DIR:-target}/${TARGET}/release/streamd"
ls -lh "$OUT_BIN"
file "$OUT_BIN"

hdr="$(readelf -h "$OUT_BIN")"
attrs="$(readelf -A "$OUT_BIN")"
echo "$hdr" | grep -q "Class:[[:space:]]*ELF32" || { echo "ERROR: streamd is not ELF32" >&2; exit 1; }
echo "$hdr" | grep -q "Machine:[[:space:]]*ARM" || { echo "ERROR: streamd is not ARM" >&2; exit 1; }
echo "$hdr" | grep -q "Version5 EABI" || { echo "ERROR: streamd is not EABI5" >&2; exit 1; }
echo "$hdr" | grep -q "hard-float ABI" || { echo "ERROR: streamd is not hard-float ABI" >&2; exit 1; }
echo "$attrs" | grep -q "Tag_CPU_arch: v7" || { echo "ERROR: streamd is not ARMv7" >&2; exit 1; }
echo "$attrs" | grep -q "Tag_ABI_VFP_args: VFP registers" || { echo "ERROR: streamd lacks VFP hard-float ABI" >&2; exit 1; }

if [ "$MODE" = "musleabihf" ]; then
    prog_hdrs="$(readelf -l "$OUT_BIN")"
    dyn_sec="$(readelf -d "$OUT_BIN")"
    if printf '%s\n' "$prog_hdrs" | grep -q "INTERP"; then
        echo "ERROR: Expected static musl binary, but ELF INTERP segment exists!" >&2
        exit 1
    fi
    if printf '%s\n' "$dyn_sec" | grep -q "NEEDED"; then
        echo "ERROR: Expected static musl binary, but dynamic NEEDED entries exist!" >&2
        exit 1
    fi
    echo "Verified: streamd ($TARGET) is fully statically linked ARMv7 EABI5 hard-float."
else
    prog_hdrs="$(readelf -l "$OUT_BIN")"
    printf '%s\n' "$prog_hdrs" | grep -q "/lib/ld-linux-armhf.so.3" || {
        echo "ERROR: Expected /lib/ld-linux-armhf.so.3 interpreter for gnueabihf!" >&2
        exit 1
    }
    echo "Verified: streamd ($TARGET) is dynamic GNU ARMv7 EABI5 hard-float."
fi
