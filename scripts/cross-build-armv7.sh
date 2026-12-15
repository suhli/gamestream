#!/usr/bin/env bash
# Cross-compile streamd for Luckfox PicoKVM Base (RV1106G3, ARMv7-A Cortex-A7, hard-float).
# Usage:
#   ./scripts/cross-build-armv7.sh [gnueabihf|musleabihf]

set -euo pipefail

MODE="${1:-gnueabihf}"

case "$MODE" in
  gnueabihf)
    TARGET="armv7-unknown-linux-gnueabihf"
    export CC_armv7_unknown_linux_gnueabihf="${CROSS_CC:-arm-linux-gnueabihf-gcc}"
    export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_GNUEABIHF_LINKER="${CROSS_CC:-arm-linux-gnueabihf-gcc}"
    ;;
  musleabihf)
    TARGET="armv7-unknown-linux-musleabihf"
    export CC_armv7_unknown_linux_musleabihf="${CROSS_CC:-arm-linux-musleabihf-gcc}"
    export CARGO_TARGET_ARMV7_UNKNOWN_LINUX_MUSLEABIHF_LINKER="${CROSS_CC:-arm-linux-musleabihf-gcc}"
    ;;
  *)
    echo "Unknown target mode: $MODE (expected gnueabihf or musleabihf)" >&2
    exit 1
    ;;
esac

rustup target add "$TARGET"
cargo build --release --target "$TARGET" -p streamd
ls -lh "target/$TARGET/release/streamd"
file "target/$TARGET/release/streamd" || true
