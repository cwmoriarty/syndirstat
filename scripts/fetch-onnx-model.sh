#!/usr/bin/env bash
set -euo pipefail

# ==============================================================================
# SynDirStat - Fetch Pinned MobileNetV3-Small Feature-Extractor ONNX Model
# Source: timm/mobilenetv3_small_100.lamb_in1k (Apache-2.0) exported as
#         t9749/mobilenetv3-small-features-onnx (mnv3s_feat_fp16.onnx, Apache-2.0)
# Input:  [1, 3, 224, 224] float32 (ImageNet mean/std normalized RGB)
# Output: [1, 1024] float32 penultimate feature embedding (classifier removed)
# ==============================================================================

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
OUT_DIR="${ROOT_DIR}/build/models"
OUT_FILE="${OUT_DIR}/mobilenetv3.onnx"

MODEL_URL="https://huggingface.co/t9749/mobilenetv3-small-features-onnx/resolve/main/mnv3s_feat_fp16.onnx"
EXPECTED_SHA256="6808afe3c911792569f84cd40e958ab2d2e4f2c87cbd0bbefd0315a410c2ea8e"

compute_sha256() {
    local file="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$file" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$file" | awk '{print $1}'
    else
        echo "Error: neither sha256sum nor shasum found" >&2
        return 1
    fi
}

mkdir -p "${OUT_DIR}"

if [ -f "${OUT_FILE}" ]; then
    ACTUAL_SHA="$(compute_sha256 "${OUT_FILE}")"
    if [ "${ACTUAL_SHA}" = "${EXPECTED_SHA256}" ]; then
        echo ">>> Reusing verified cached ${OUT_FILE} (${EXPECTED_SHA256})"
        exit 0
    fi
    echo ">>> Cached ${OUT_FILE} failed SHA-256 (${ACTUAL_SHA}); re-downloading..."
    rm -f "${OUT_FILE}"
fi

TMP_FILE="${OUT_FILE}.tmp.$$"
trap 'rm -f "${TMP_FILE}"' EXIT

echo ">>> Downloading MobileNetV3-Small feature ONNX model..."
curl -fsSL --retry 3 --retry-delay 2 -o "${TMP_FILE}" "${MODEL_URL}"

ACTUAL_SHA="$(compute_sha256 "${TMP_FILE}")"
if [ "${ACTUAL_SHA}" != "${EXPECTED_SHA256}" ]; then
    echo "Error: SHA-256 mismatch for ${MODEL_URL}" >&2
    echo "  expected: ${EXPECTED_SHA256}" >&2
    echo "  actual:   ${ACTUAL_SHA}" >&2
    rm -f "${TMP_FILE}"
    exit 1
fi

mv "${TMP_FILE}" "${OUT_FILE}"
chmod 644 "${OUT_FILE}"
echo ">>> Verified ${OUT_FILE} ($(wc -c < "${OUT_FILE}" | tr -d ' ') bytes, sha256=${EXPECTED_SHA256})"
