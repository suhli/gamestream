#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# View or follow streamd logs on the remote PicoKVM board.
# Usage: KVM_HOST=192.168.1.50 bash scripts/logs.sh [-f]

set -euo pipefail

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
# shellcheck source=scripts/_common.sh
source "${SCRIPT_DIR}/_common.sh"

require_kvm_host
if [ "${1:-}" = "-f" ]; then
    kvm_ssh 'log=/run/gamestream/streamd.log; [ -f "$log" ] || log=/var/run/gamestream/streamd.log; tail -n 100 -f "$log"'
else
    kvm_ssh 'log=/run/gamestream/streamd.log; [ -f "$log" ] || log=/var/run/gamestream/streamd.log; tail -n 100 "$log" 2>/dev/null || echo "No streamd.log yet."'
fi
