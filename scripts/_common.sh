#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Shared SSH / SCP helpers for Luckfox PicoKVM host-side automation scripts.
# Never hardcodes passwords; configured exclusively via environment variables.

set -euo pipefail

KVM_HOST="${KVM_HOST:-}"
KVM_USER="${KVM_USER:-root}"
KVM_PORT="${KVM_PORT:-22}"
KVM_DEPLOY_DIR="${KVM_DEPLOY_DIR:-/userdata/gamestream}"
KVM_SSH_KEY="${KVM_SSH_KEY:-}"
KVM_SSH_EXTRA_OPT="${KVM_SSH_EXTRA_OPT:-}"

require_kvm_host() {
    if [ -z "$KVM_HOST" ]; then
        echo "ERROR: KVM_HOST is not set. Example: KVM_HOST=192.168.1.50 $0" >&2
        exit 1
    fi
}

build_ssh_args() {
    SSH_ARGS=(-p "$KVM_PORT" -o StrictHostKeyChecking=accept-new -o ConnectTimeout=10 -o ServerAliveInterval=5 -o ServerAliveCountMax=3)
    SCP_ARGS=(-O -P "$KVM_PORT" -o StrictHostKeyChecking=accept-new -o ConnectTimeout=10 -o ServerAliveInterval=5 -o ServerAliveCountMax=3)
    if [ -n "$KVM_SSH_KEY" ]; then
        SSH_ARGS+=(-i "$KVM_SSH_KEY")
        SCP_ARGS+=(-i "$KVM_SSH_KEY")
    fi
    if [ -n "$KVM_SSH_EXTRA_OPT" ]; then
        SSH_ARGS+=(-o "$KVM_SSH_EXTRA_OPT")
        SCP_ARGS+=(-o "$KVM_SSH_EXTRA_OPT")
    fi
}

kvm_ssh() {
    require_kvm_host
    build_ssh_args
    ssh "${SSH_ARGS[@]}" "${KVM_USER}@${KVM_HOST}" "$@"
}

kvm_scp_put() {
    require_kvm_host
    build_ssh_args
    local src="$1"
    local dst="$2"
    scp "${SCP_ARGS[@]}" "$src" "${KVM_USER}@${KVM_HOST}:${dst}"
}

kvm_scp_get() {
    require_kvm_host
    build_ssh_args
    local src="$1"
    local dst="$2"
    scp "${SCP_ARGS[@]}" "${KVM_USER}@${KVM_HOST}:${src}" "$dst"
}
