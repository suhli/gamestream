#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Build and pre-compress the Svelte 5 Web Management Console static bundle (`web/dist`).
# Must run BEFORE compiling Rust `streamd` with the `web-console` feature so `crates/web-console/build.rs`
# embeds fresh pre-compressed `.gz` assets into the binary.

set -euo pipefail

REPO_ROOT="$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)"
WEB_DIR="${REPO_ROOT}/web"

if ! command -v node >/dev/null 2>&1 || ! command -v npm >/dev/null 2>&1; then
    echo "ERROR: node and npm are required on the build host to build the Web Management Console." >&2
    echo "To build a minimal headless streamd without Web Console, run:" >&2
    echo "  cargo build --release -p streamd --no-default-features --features \"backend-test,backend-rv1106,backend-usb-gadget\"" >&2
    exit 1
fi

echo "=== Building Web Management Console (${WEB_DIR}) ==="
cd "${WEB_DIR}"
if [ -f package-lock.json ]; then
    npm ci
else
    npm install
fi
npm run check
npm run build
