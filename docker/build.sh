#!/usr/bin/env bash
# 构建 PageSift Docker 镜像（自动处理 ../yolow/yolowdoc 瞬态上下文 vendoring，退出即清理）。
# 用法：bash docker/build.sh [-t pagesift:latest] [--build-arg ...]
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

VENDOR_DIR="docker/.vendor"
cleanup() {
    rm -rf "$VENDOR_DIR"
}
trap cleanup EXIT

if grep -q '\.\./yolow/yolowdoc' Cargo.toml; then
    if [ ! -d "../yolow/yolowdoc" ]; then
        echo "ERROR: Cargo.toml patches yolowdoc from ../yolow/yolowdoc, which was not found." >&2
        exit 1
    fi
    rm -rf "$VENDOR_DIR"
    mkdir -p "$VENDOR_DIR/yolowdoc"
    tar -C ../yolow/yolowdoc --exclude=target --exclude=.git -cf - . | tar -C "$VENDOR_DIR/yolowdoc" -xf -
fi

JOBS="${JOBS:-$(bash scripts/jobs.sh 2>/dev/null || echo 4)}"
TAG_ARGS=()
has_tag=0
for arg in "$@"; do
    case "$arg" in
        -t|--tag|--tag=*) has_tag=1 ;;
    esac
done
if [ "$has_tag" -eq 0 ]; then
    TAG_ARGS=(-t pagesift:latest)
fi

CUDA_VISIBLE_DEVICES="" exec docker build \
    -f docker/Dockerfile \
    --build-arg "JOBS=${JOBS}" \
    "${TAG_ARGS[@]}" \
    "$@" \
    .
