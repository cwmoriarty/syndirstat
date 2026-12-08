#!/usr/bin/env bash
set -euo pipefail

# ==============================================================================
# SynDirStat - Trimmed Decoder-Only Static LGPLv2.1 FFmpeg Cross-Builder
# Builds static musl Linux ffmpeg binaries for x86_64 and aarch64 via zig cc.
# ==============================================================================

if [ -d "/opt/homebrew/opt/rustup/bin" ]; then
    export PATH="/opt/homebrew/opt/rustup/bin:${PATH}"
fi
if [ -d "${HOME}/.cargo/bin" ]; then
    export PATH="${HOME}/.cargo/bin:${PATH}"
fi
if [ -d "/opt/homebrew/bin" ]; then
    export PATH="/opt/homebrew/bin:${PATH}"
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
BUILD_BIN_DIR="${ROOT_DIR}/build/bin"
CACHE_DIR="${ROOT_DIR}/build/ffmpeg-cache"
WRAPPER_DIR="${CACHE_DIR}/wrappers"

FFMPEG_VERSION="7.1.1"
FFMPEG_TARBALL="ffmpeg-${FFMPEG_VERSION}.tar.xz"
FFMPEG_URL="https://ffmpeg.org/releases/${FFMPEG_TARBALL}"
SRC_DIR="${CACHE_DIR}/ffmpeg-${FFMPEG_VERSION}"

if command -v nproc >/dev/null 2>&1; then
    JOBS="$(nproc)"
elif command -v sysctl >/dev/null 2>&1; then
    JOBS="$(sysctl -n hw.ncpu 2>/dev/null || echo 4)"
else
    JOBS=4
fi

mkdir -p "${BUILD_BIN_DIR}" "${CACHE_DIR}" "${WRAPPER_DIR}"

if [ ! -f "${CACHE_DIR}/${FFMPEG_TARBALL}" ]; then
    echo ">>> Downloading FFmpeg ${FFMPEG_VERSION}..."
    curl -fSL -o "${CACHE_DIR}/${FFMPEG_TARBALL}.tmp" "${FFMPEG_URL}"
    mv "${CACHE_DIR}/${FFMPEG_TARBALL}.tmp" "${CACHE_DIR}/${FFMPEG_TARBALL}"
else
    echo ">>> Reusing cached ${CACHE_DIR}/${FFMPEG_TARBALL}"
fi

if [ ! -f "${SRC_DIR}/configure" ]; then
    echo ">>> Extracting ${FFMPEG_TARBALL}..."
    rm -rf "${SRC_DIR}"
    tar -xJf "${CACHE_DIR}/${FFMPEG_TARBALL}" -C "${CACHE_DIR}"
fi

cat << 'EOF' > "${WRAPPER_DIR}/zig-ar"
#!/usr/bin/env bash
exec zig ar "$@"
EOF

cat << 'EOF' > "${WRAPPER_DIR}/zig-ranlib"
#!/usr/bin/env bash
exec zig ranlib "$@"
EOF

cat << 'EOF' > "${WRAPPER_DIR}/zig-cc-x86_64"
#!/usr/bin/env bash
exec zig cc -target x86_64-linux-musl "$@"
EOF

cat << 'EOF' > "${WRAPPER_DIR}/zig-cc-aarch64"
#!/usr/bin/env bash
exec zig cc -target aarch64-linux-musl "$@"
EOF

chmod 755 "${WRAPPER_DIR}/zig-ar" \
          "${WRAPPER_DIR}/zig-ranlib" \
          "${WRAPPER_DIR}/zig-cc-x86_64" \
          "${WRAPPER_DIR}/zig-cc-aarch64"

build_target() {
    local ARCH="$1"      # x86_64 or aarch64
    local OUT_NAME="$2"  # ffmpeg-amd64 or ffmpeg-arm64
    local CC_WRAPPER="${WRAPPER_DIR}/zig-cc-${ARCH}"
    local WORK_DIR="${CACHE_DIR}/build-${OUT_NAME}"
    local OUT_BIN="${BUILD_BIN_DIR}/${OUT_NAME}"

    if [ -x "${OUT_BIN}" ] && [ "${REBUILD_FFMPEG:-0}" != "1" ]; then
        echo ">>> Reusing existing ${OUT_BIN} (set REBUILD_FFMPEG=1 to force rebuild)"
        return 0
    fi

    echo "======================================================"
    echo " Building static LGPLv2.1 FFmpeg ${FFMPEG_VERSION} (${ARCH})..."
    echo "======================================================"

    rm -rf "${WORK_DIR}"
    mkdir -p "${WORK_DIR}"
    cd "${WORK_DIR}"

    "${SRC_DIR}/configure" \
        --enable-cross-compile \
        --target-os=linux \
        --arch="${ARCH}" \
        --cc="${CC_WRAPPER}" \
        --cxx="${CC_WRAPPER}" \
        --ar="${WRAPPER_DIR}/zig-ar" \
        --ranlib="${WRAPPER_DIR}/zig-ranlib" \
        --pkg-config=false \
        --disable-gpl \
        --disable-nonfree \
        --disable-version3 \
        --disable-shared \
        --enable-static \
        --disable-stripping \
        --extra-cflags="-Os -ffunction-sections -fdata-sections" \
        --extra-ldflags="-static -s -Wl,--gc-sections" \
        --enable-small \
        --disable-debug \
        --disable-doc \
        --disable-htmlpages \
        --disable-manpages \
        --disable-podpages \
        --disable-txtpages \
        --disable-ffplay \
        --disable-ffprobe \
        --disable-network \
        --disable-avdevice \
        --disable-postproc \
        --disable-autodetect \
        --disable-encoders \
        --disable-muxers \
        --disable-devices \
        --disable-outdevs \
        --disable-indevs \
        --disable-protocols \
        --enable-protocol=file \
        --enable-protocol=pipe \
        --enable-muxer=rawvideo \
        --enable-muxer=pcm_s16le \
        --enable-encoder=rawvideo \
        --enable-encoder=pcm_s16le \
        --enable-filter=scale \
        --enable-filter=aresample \
        --enable-filter=format \
        --enable-filter=aformat \
        --enable-filter=fps \
        --disable-asm

    make -j"${JOBS}" ffmpeg
    cp "${WORK_DIR}/ffmpeg" "${OUT_BIN}"
    chmod 755 "${OUT_BIN}"
    echo ">>> Built ${OUT_BIN}: $(ls -lh "${OUT_BIN}" | awk '{print $5}')"
}

build_target "x86_64" "ffmpeg-amd64"
build_target "aarch64" "ffmpeg-arm64"

echo "======================================================"
echo " Static FFmpeg binaries:"
ls -lh "${BUILD_BIN_DIR}"/ffmpeg-*
file "${BUILD_BIN_DIR}"/ffmpeg-*
echo "======================================================"
