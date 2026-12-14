#!/usr/bin/env bash
set -e

# ==============================================================================
# SynDirStat - SPK Assembler for Synology DSM 7
# Generates native Synology SPK packages for Package Center
# Compatible with DSM 7 package parser (GNU POSIX tar, valid checksums, noarch)
# ==============================================================================

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
REPO_ROOT="$(cd "${ROOT_DIR}/.." && pwd)"
BUILD_DIR="${ROOT_DIR}/build"
BUILD_BIN_DIR="${BUILD_DIR}/bin"
PACKAGING_DIR="${ROOT_DIR}/packaging"
VERSION="3.1.0"

if [ -d "${ROOT_DIR}/packages" ]; then
    PACKAGES_OUTPUT="${ROOT_DIR}/packages/syndirstat"
elif [ -d "${REPO_ROOT}/packages" ]; then
    PACKAGES_OUTPUT="${REPO_ROOT}/packages/syndirstat"
else
    PACKAGES_OUTPUT="${ROOT_DIR}/packages/syndirstat"
fi

mkdir -p "${PACKAGES_OUTPUT}"
rm -f "${PACKAGES_OUTPUT}"/syn-dirstat-*.spk

get_md5() {
    if command -v md5sum >/dev/null 2>&1; then
        md5sum "$1" | awk '{print $1}'
    else
        md5 -q "$1"
    fi
}

write_arch_wrapper() {
    local WRAPPER_PATH="$1"
    local BASE_NAME="$2"
    sed "s|__BASE__|${BASE_NAME}|g" << 'EOF' > "${WRAPPER_PATH}"
#!/bin/sh
ARCH="$(uname -m)"
DIR="$(cd "$(dirname "$0")" && pwd)"
case "$ARCH" in
    x86_64|amd64)
        exec "$DIR/__BASE__-amd64" "$@"
        ;;
    aarch64|arm64)
        exec "$DIR/__BASE__-arm64" "$@"
        ;;
    armv7*|armv8*)
        if [ -x "$DIR/__BASE__-arm64" ]; then
            exec "$DIR/__BASE__-arm64" "$@"
        fi
        ;;
    *)
        if [ -x "$DIR/__BASE__-amd64" ]; then
            exec "$DIR/__BASE__-amd64" "$@"
        else
            exec "$DIR/__BASE__-arm64" "$@"
        fi
        ;;
esac
EOF
    chmod 755 "${WRAPPER_PATH}"
}

build_spk() {
    local ARCH_NAME="$1"       # e.g., x86_64, arm64, all
    local ARCH_SUFFIX="$2"     # amd64 or arm64 (unused for all)
    local SPK_ARCH_STRING="$3" # full architecture list for INFO
    local OUTPUT_SPK="${PACKAGES_OUTPUT}/syn-dirstat-${ARCH_NAME}-${VERSION}.spk"
    local WORK_DIR="${BUILD_DIR}/work_${ARCH_NAME}"

    echo ">>> Assembling SPK: ${OUTPUT_SPK} (Target: ${ARCH_NAME})..."
    rm -rf "${WORK_DIR}"
    mkdir -p "${WORK_DIR}/package/bin"
    mkdir -p "${WORK_DIR}/package/models"
    mkdir -p "${WORK_DIR}/package/ui/images"
    mkdir -p "${WORK_DIR}/scripts"
    mkdir -p "${WORK_DIR}/conf"

    # 1. Copy binaries (syndirstatd as syndirstat, syndirstat-tui, and static LGPLv2.1 ffmpeg)
    if [ "${ARCH_NAME}" = "all" ]; then
        for BIN_BASE in syndirstat syndirstat-tui ffmpeg; do
            cp "${BUILD_BIN_DIR}/${BIN_BASE}-amd64" "${WORK_DIR}/package/bin/${BIN_BASE}-amd64"
            cp "${BUILD_BIN_DIR}/${BIN_BASE}-arm64" "${WORK_DIR}/package/bin/${BIN_BASE}-arm64"
            chmod 755 "${WORK_DIR}/package/bin/${BIN_BASE}-amd64" "${WORK_DIR}/package/bin/${BIN_BASE}-arm64"
            write_arch_wrapper "${WORK_DIR}/package/bin/${BIN_BASE}" "${BIN_BASE}"
        done
    else
        for BIN_BASE in syndirstat syndirstat-tui ffmpeg; do
            cp "${BUILD_BIN_DIR}/${BIN_BASE}-${ARCH_SUFFIX}" "${WORK_DIR}/package/bin/${BIN_BASE}"
            chmod 755 "${WORK_DIR}/package/bin/${BIN_BASE}"
        done
    fi

    # 1b. Copy bundled MobileNetV3-Small ONNX model
    if [ ! -f "${BUILD_DIR}/models/mobilenetv3.onnx" ]; then
        "${SCRIPT_DIR}/fetch-onnx-model.sh"
    fi
    cp "${BUILD_DIR}/models/mobilenetv3.onnx" "${WORK_DIR}/package/models/mobilenetv3.onnx"
    chmod 644 "${WORK_DIR}/package/models/mobilenetv3.onnx"

    # 1c. Include third-party license notices
    cat << 'EOF' > "${WORK_DIR}/package/THIRD_PARTY_LICENSES.txt"
SynDirStat Third-Party Software Notices
=======================================

1. FFmpeg 7.1.1 (LGPL v2.1)
   Bundled binary: bin/ffmpeg (decoder-only static build, --disable-gpl --disable-nonfree --disable-version3)
   License: GNU Lesser General Public License v2.1 (LGPLv2.1)
   License text: https://www.gnu.org/licenses/old-licenses/lgpl-2.1.html
   Corresponding source: https://ffmpeg.org/releases/ffmpeg-7.1.1.tar.xz

2. MobileNetV3-Small ONNX Feature Extractor (Apache-2.0)
   Bundled model: models/mobilenetv3.onnx (mnv3s_feat_fp16.onnx, 1024-D penultimate features)
   Upstream weights: timm/mobilenetv3_small_100.lamb_in1k (Apache License 2.0)
   ONNX export: https://huggingface.co/t9749/mobilenetv3-small-features-onnx (Apache License 2.0)
   License text: https://www.apache.org/licenses/LICENSE-2.0
EOF

    # 2. Copy UI config and multi-resolution icons
    cp "${PACKAGING_DIR}/ui/config" "${WORK_DIR}/package/ui/config"
    cp -r "${PACKAGING_DIR}/ui/images/"* "${WORK_DIR}/package/ui/images/"

    # 3. Create package.tgz
    export COPYFILE_DISABLE=1
    python3 -c "
import sys
sys.path.insert(0, '${SCRIPT_DIR}')
from build_spk import make_package_tgz
make_package_tgz('${WORK_DIR}/package', '${WORK_DIR}/package.tgz')
"

    # 4. Compute package.tgz MD5 checksum
    local PKG_CHECKSUM
    PKG_CHECKSUM=$(get_md5 "${WORK_DIR}/package.tgz")
    echo "    package.tgz checksum: ${PKG_CHECKSUM}"

    # 5. Generate INFO with dynamic checksum and architectures
    sed \
        -e "s/{{ARCH}}/${SPK_ARCH_STRING}/g" \
        -e "s/{{CHECKSUM}}/${PKG_CHECKSUM}/g" \
        "${PACKAGING_DIR}/INFO.template" > "${WORK_DIR}/INFO"

    # 6. Copy icons, scripts, conf
    cp "${PACKAGING_DIR}/PACKAGE_ICON.PNG" "${WORK_DIR}/"
    cp "${PACKAGING_DIR}/PACKAGE_ICON_256.PNG" "${WORK_DIR}/"
    cp -r "${PACKAGING_DIR}/scripts/"* "${WORK_DIR}/scripts/"
    cp -r "${PACKAGING_DIR}/conf/"* "${WORK_DIR}/conf/"
    chmod 755 "${WORK_DIR}/scripts/"*

    # 7. Assemble SPK archive as POSIX GNU tar
    python3 "${SCRIPT_DIR}/build_spk.py" "${WORK_DIR}" "${OUTPUT_SPK}"

    echo "    Created: ${OUTPUT_SPK} ($(du -h "${OUTPUT_SPK}" | cut -f1))"
    file "${OUTPUT_SPK}"
}

# 1. Build x86_64 SPK with comprehensive DSM 7 x86 platform identifiers
X86_ARCHS="x86_64 apollolake avoton braswell broadwell broadwellnk bromolow cedarview denverton dockerx64 geminilake grantley purley kvmx64 v1000 r1000 epydc epydc_7002 x86"
build_spk "x86_64" "amd64" "${X86_ARCHS}"

# 2. Build ARM64 SPK with comprehensive DSM 7 ARM platform identifiers
ARM64_ARCHS="arm64 aarch64 rtd1296 rtd1619 rtd1619b armada37xx alpine alpine4k"
build_spk "arm64" "arm64" "${ARM64_ARCHS}"

# 3. Build Universal / All models SPK (noarch)
build_spk "all" "amd64" "noarch"

echo "======================================================"
echo " All Synology SPK packages generated:"
ls -lh "${PACKAGES_OUTPUT}"/*.spk
echo "======================================================"
