#!/usr/bin/env bash
# SPDX-License-Identifier: MIT OR Apache-2.0
# Fetch and stage only the required RV1106 uClibc toolchain and prebuilt RKMPI/MPP/RGA/libdrm
# libraries from pinned LuckfoxTECH/luckfox-pico into an external cache directory.
#
# Safety guarantee:
#   - NEVER deletes an existing non-empty or unrecognized destination directory.
#   - Matches existing git remote origin strictly against LuckfoxTECH/luckfox-pico (or explicit
#     LUCKFOX_SDK_REPO) and refuses dirty/user-modified working trees.
#   - Fresh clones are completely staged and verified in a private sibling temp dir before
#     atomic rename into LUCKFOX_SDK_PATH.
#
# Usage:
#   LUCKFOX_SDK_PATH=~/cache/luckfox-pico bash scripts/prepare-luckfox-sdk.sh

set -euo pipefail

LUCKFOX_SDK_REPO="${LUCKFOX_SDK_REPO:-https://github.com/LuckfoxTECH/luckfox-pico.git}"
LUCKFOX_SDK_COMMIT="${LUCKFOX_SDK_COMMIT:-824b817f889c2cbff1d48fcdb18ab494a68f69d1}"
LUCKFOX_SDK_PATH="${LUCKFOX_SDK_PATH:-${HOME}/cache/luckfox-pico}"

echo "Preparing external Luckfox RV1106 SDK at: ${LUCKFOX_SDK_PATH}"
echo "Pinned commit: ${LUCKFOX_SDK_COMMIT}"

normalize_git_url() {
    local u="$1"
    u="${u%/}"
    u="${u%.git}"
    printf '%s\n' "$u"
}

is_approved_luckfox_origin() {
    local norm_origin norm_expected
    norm_origin="$(normalize_git_url "$1")"
    norm_expected="$(normalize_git_url "${LUCKFOX_SDK_REPO}")"
    if [ "${norm_origin}" = "${norm_expected}" ]; then
        return 0
    fi
    case "${norm_origin}" in
        https://github.com/LuckfoxTECH/luckfox-pico|http://github.com/LuckfoxTECH/luckfox-pico|git@github.com:LuckfoxTECH/luckfox-pico|ssh://git@github.com/LuckfoxTECH/luckfox-pico)
            return 0
            ;;
        *)
            return 1
            ;;
    esac
}

STAGING_DIR=""
TMP_DRM=""
cleanup() {
    if [ -n "${STAGING_DIR}" ] && [ -d "${STAGING_DIR}" ]; then
        rm -rf "${STAGING_DIR}"
    fi
    if [ -n "${TMP_DRM}" ] && [ -d "${TMP_DRM}" ]; then
        rm -rf "${TMP_DRM}"
    fi
}
trap cleanup EXIT

stage_sdk_in_dir() {
    local dir="$1"
    cd "${dir}"
    git sparse-checkout init --cone
    git sparse-checkout set \
        tools/linux/toolchain/arm-rockchip830-linux-uclibcgnueabihf \
        media/rockit \
        media/mpp/release_mpp_rv1106_arm-rockchip830-linux-uclibcgnueabihf \
        media/rga/release_rga_rv1106_arm-rockchip830-linux-uclibcgnueabihf \
        media/libdrm \
        media/cfg

    if ! git rev-parse --verify "${LUCKFOX_SDK_COMMIT}^{commit}" >/dev/null 2>&1; then
        git fetch --depth 1 origin "${LUCKFOX_SDK_COMMIT}"
    fi
    git checkout --detach "${LUCKFOX_SDK_COMMIT}"

    local out_inc="${dir}/media/out/include"
    local out_lib="${dir}/media/out/lib"
    mkdir -p "${out_inc}/libdrm" "${out_inc}/rga" "${out_inc}/rockchip" "${out_lib}"

    cp -a "${dir}/media/rockit/rockit/mpi/sdk/include/"* "${out_inc}/"
    cp -a "${dir}/media/mpp/release_mpp_rv1106_arm-rockchip830-linux-uclibcgnueabihf/include/rockchip/"* "${out_inc}/rockchip/"
    cp -a "${dir}/media/rga/release_rga_rv1106_arm-rockchip830-linux-uclibcgnueabihf/include/rga/"* "${out_inc}/rga/"

    cp -a "${dir}/media/rockit/rockit/lib/lib32/"librockit*.so "${out_lib}/"
    cp -a "${dir}/media/mpp/release_mpp_rv1106_arm-rockchip830-linux-uclibcgnueabihf/lib/"librockchip_mpp.so* "${out_lib}/"
    cp -a "${dir}/media/rga/release_rga_rv1106_arm-rockchip830-linux-uclibcgnueabihf/lib/"librga.so* "${out_lib}/"

    TMP_DRM="$(mktemp -d)"
    tar -xf "${dir}/media/libdrm/libdrm-2.4.89-arm-rockchip830-linux-uclibcgnueabihf.tar" -C "${TMP_DRM}"
    cp -a "${TMP_DRM}/include/"* "${out_inc}/"
    cp -a "${TMP_DRM}/lib/"libdrm*.so* "${out_lib}/"
    rm -rf "${TMP_DRM}"
    TMP_DRM=""

    local cc_bin="${dir}/tools/linux/toolchain/arm-rockchip830-linux-uclibcgnueabihf/bin/arm-rockchip830-linux-uclibcgnueabihf-gcc"
    if [ ! -x "${cc_bin}" ]; then
        echo "ERROR: Expected compiler missing at ${cc_bin}" >&2
        exit 1
    fi
    "${cc_bin}" --version | head -n 1
}

if [ -e "${LUCKFOX_SDK_PATH}" ]; then
    if [ ! -d "${LUCKFOX_SDK_PATH}" ]; then
        echo "ERROR: Destination exists and is not a directory: ${LUCKFOX_SDK_PATH}" >&2
        exit 1
    fi

    if [ -e "${LUCKFOX_SDK_PATH}/.git" ]; then
        origin_url="$(git -C "${LUCKFOX_SDK_PATH}" remote get-url origin 2>/dev/null || true)"
        if [ -z "${origin_url}" ] || ! is_approved_luckfox_origin "${origin_url}"; then
            echo "ERROR: Existing git repository at ${LUCKFOX_SDK_PATH} has unapproved origin '${origin_url:-none}'." >&2
            echo "Expected LuckfoxTECH/luckfox-pico or LUCKFOX_SDK_REPO='${LUCKFOX_SDK_REPO}'. Refusing to modify." >&2
            exit 1
        fi
        # Refuse dirty or user-modified working trees (ignore generated media/out)
        dirty="$(git -C "${LUCKFOX_SDK_PATH}" status --porcelain -- ':!media/out' 2>/dev/null || true)"
        if [ -n "${dirty}" ]; then
            echo "ERROR: Existing checkout at ${LUCKFOX_SDK_PATH} has local modifications; refusing to alter." >&2
            exit 1
        fi
        echo "Reusing verified clean luckfox-pico checkout at ${LUCKFOX_SDK_PATH}"
        stage_sdk_in_dir "${LUCKFOX_SDK_PATH}"
    elif [ -z "$(ls -A "${LUCKFOX_SDK_PATH}")" ]; then
        rmdir "${LUCKFOX_SDK_PATH}"
    else
        echo "ERROR: Destination ${LUCKFOX_SDK_PATH} already exists, is non-empty, and is not a luckfox-pico git checkout." >&2
        echo "Refusing to erase existing files. Choose an empty/new LUCKFOX_SDK_PATH." >&2
        exit 1
    fi
fi

if [ ! -e "${LUCKFOX_SDK_PATH}" ]; then
    parent_dir="$(dirname "${LUCKFOX_SDK_PATH}")"
    mkdir -p "${parent_dir}"
    STAGING_DIR="$(mktemp -d "${parent_dir}/.luckfox-sdk-stage.XXXXXX")"
    git clone --filter=blob:none --no-checkout --depth 1 "${LUCKFOX_SDK_REPO}" "${STAGING_DIR}"
    stage_sdk_in_dir "${STAGING_DIR}"
    mv "${STAGING_DIR}" "${LUCKFOX_SDK_PATH}"
    STAGING_DIR=""
fi

echo "Luckfox RV1106 SDK ready at ${LUCKFOX_SDK_PATH}"
