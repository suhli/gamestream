#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Remotely run a read-only hardware, service, watchdog, and library probe on Luckfox PicoKVM.
# Works even BEFORE deploying /userdata/gamestream.

set -euo pipefail

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
# shellcheck source=scripts/_common.sh
source "${SCRIPT_DIR}/_common.sh"

require_kvm_host

echo "Probing PicoKVM board at ${KVM_USER}@${KVM_HOST}:${KVM_PORT} (read-only)..."
if kvm_ssh "[ -x '${KVM_DEPLOY_DIR}/probe.sh' ]"; then
    kvm_ssh "'${KVM_DEPLOY_DIR}/probe.sh'"
else
    # Pipe local BusyBox-compatible probe.sh directly over SSH without leaving files behind
    tr -d '\r' < "${SCRIPT_DIR}/../deploy/picokvm/probe.sh" | kvm_ssh "sh -s"
fi
