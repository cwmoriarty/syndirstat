#!/usr/bin/env bash
set -euo pipefail

# ==============================================================================
# SynDirStat - Build Script (v2.0.0 Rust Workspace + Web UI)
# Compiles React/Vite Web UI and builds static musl Linux + host binaries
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
WEB_DIR="${ROOT_DIR}/web"
BUILD_BIN_DIR="${ROOT_DIR}/build/bin"
VERSION="2.0.0"

echo "======================================================"
echo " [1/3] Building Web UI (${WEB_DIR})..."
echo "======================================================"
cd "${WEB_DIR}"
npm run build

echo "======================================================"
echo " [2/3] Cross-Compiling Static musl Binaries v${VERSION}..."
echo "======================================================"
cd "${ROOT_DIR}"
mkdir -p "${BUILD_BIN_DIR}"

echo "  -> Building x86_64-unknown-linux-musl..."
cargo zigbuild --release -p syndirstatd --target x86_64-unknown-linux-musl
cp "${ROOT_DIR}/target/x86_64-unknown-linux-musl/release/syndirstatd" "${BUILD_BIN_DIR}/syndirstat-amd64"

echo "  -> Building aarch64-unknown-linux-musl..."
cargo zigbuild --release -p syndirstatd --target aarch64-unknown-linux-musl
cp "${ROOT_DIR}/target/aarch64-unknown-linux-musl/release/syndirstatd" "${BUILD_BIN_DIR}/syndirstat-arm64"

echo "======================================================"
echo " [3/3] Building Native Host Binaries..."
echo "======================================================"
cargo build --release -p syndirstatd -p syndirstat-tui
cp "${ROOT_DIR}/target/release/syndirstatd" "${BUILD_BIN_DIR}/syndirstat-local"
cp "${ROOT_DIR}/target/release/syndirstat-tui" "${BUILD_BIN_DIR}/syndirstat-tui-local"

chmod 755 "${BUILD_BIN_DIR}/syndirstat-amd64" \
          "${BUILD_BIN_DIR}/syndirstat-arm64" \
          "${BUILD_BIN_DIR}/syndirstat-local" \
          "${BUILD_BIN_DIR}/syndirstat-tui-local"

echo "======================================================"
echo " Compiled binaries:"
ls -lh "${BUILD_BIN_DIR}"
echo "======================================================"
