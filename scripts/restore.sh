#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Stop GameStream and restore the original vendor PicoKVM service on the remote board.

set -euo pipefail

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
# shellcheck source=scripts/_common.sh
source "${SCRIPT_DIR}/_common.sh"

require_kvm_host
if [ "$#" -gt 0 ]; then
    case "$1" in
        --op-id)
            op_id="${2:-}"
            if [ -z "${op_id}" ]; then
                echo "ERROR: --op-id requires a value" >&2
                exit 1
            fi
            kvm_ssh "'${KVM_DEPLOY_DIR}/restore.sh' --op-id '${op_id}'"
            ;;
        *)
            echo "ERROR: Unknown argument: $1" >&2
            exit 1
            ;;
    esac
else
    kvm_ssh "'${KVM_DEPLOY_DIR}/restore.sh'"
fi
