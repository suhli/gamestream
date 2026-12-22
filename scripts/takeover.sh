#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Safely release vendor KVM video capture on the remote PicoKVM board.

set -euo pipefail

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
# shellcheck source=scripts/_common.sh
source "${SCRIPT_DIR}/_common.sh"

require_kvm_host
if [ -n "${TAKEOVER_OP_ID:-}" ]; then
    kvm_ssh "TAKEOVER_OP_ID='${TAKEOVER_OP_ID}' '${KVM_DEPLOY_DIR}/takeover.sh'"
else
    kvm_ssh "'${KVM_DEPLOY_DIR}/takeover.sh'"
fi
