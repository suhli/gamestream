#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Gracefully stop streamd and stream-capture on the remote PicoKVM board.

set -euo pipefail

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
# shellcheck source=scripts/_common.sh
source "${SCRIPT_DIR}/_common.sh"

require_kvm_host
kvm_ssh "'${KVM_DEPLOY_DIR}/stop.sh'"
