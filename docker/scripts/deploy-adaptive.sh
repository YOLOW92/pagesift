#!/usr/bin/env bash
# 拓扑 1：多服务器单一自适应集群部署助手
# 支持 Docker 容器节点与非 Docker 原生二进制节点（如 compute-node、IPv4-only edge-ipv4-node、remote GPU node、NAT-behind worker）
# 混合接入同一个 Gateway，由 Gateway 依据节点硬件画像（RAM/CPU/ISA/GPU/Browser）自适应调度。
#
# 用法：
#   GATEWAY_HOST=gateway-node GATEWAY_ADDR=203.0.113.10:7700 \
#   WORKERS="compute-node:compute edge-ipv4-node:edge" \
#   bash docker/scripts/deploy-adaptive.sh [--dry-run]
set -euo pipefail

DRY_RUN=0
if [ "${1:-}" = "--dry-run" ]; then
    DRY_RUN=1
fi

GATEWAY_HOST="${GATEWAY_HOST:-127.0.0.1}"
GATEWAY_ADDR="${GATEWAY_ADDR:-${GATEWAY_HOST}:7700}"
GATEWAY_CONFIG="${GATEWAY_CONFIG:-docker/configs/gateway.toml}"
REMOTE_BIN="${REMOTE_BIN:-/usr/local/bin/pagesift}"
REMOTE_DIR="${REMOTE_DIR:-/etc/pagesift}"
WORKERS="${WORKERS:-}"

run_cmd() {
    if [ "$DRY_RUN" -eq 1 ]; then
        echo "[dry-run] $*"
    else
        "$@"
    fi
}

echo "==> 拓扑 1（多服务器单一自适应集群）"
echo "    Gateway: $GATEWAY_HOST ($GATEWAY_ADDR)"
echo "    Workers: ${WORKERS:-<local or manual>}"

if [ "$GATEWAY_HOST" = "127.0.0.1" ] || [ "$GATEWAY_HOST" = "localhost" ]; then
    echo "==> 本地启动 Gateway (--mode server --role gateway)"
    run_cmd pagesift serve --mode server --role gateway --host 0.0.0.0 --port 3002 --config "$GATEWAY_CONFIG"
    exit 0
fi

for entry in $WORKERS; do
    host="${entry%%:*}"
    tier="${entry#*:}"
    ssh_flags=(-o BatchMode=yes -o ConnectTimeout=10)
    cfg="docker/configs/worker-compute.toml"
    gpu_env='PAGESIFT_GPU=off CUDA_VISIBLE_DEVICES=""'
    if [ "$tier" = "edge" ]; then
        cfg="docker/configs/worker-edge.toml"
        # IPv4-only 节点（如 edge-ipv4-node）强制 -4
        ssh_flags+=(-4)
    elif [ "$tier" = "gpu" ]; then
        cfg="docker/configs/worker-gpu.toml"
        gpu_env='PAGESIFT_GPU=auto'
    fi
    echo "==> 配置原生自适应 Worker: host=$host tier=$tier config=$cfg"
    run_cmd ssh "${ssh_flags[@]}" "$host" "mkdir -p $REMOTE_DIR /var/lib/pagesift"
    run_cmd scp "${ssh_flags[@]}" "$cfg" "${host}:${REMOTE_DIR}/pagesift.toml"
    echo "    启动命令参考: ssh ${ssh_flags[*]} $host 'PAGESIFT_LOG=info PAGESIFT_REGION=$tier $gpu_env $REMOTE_BIN serve --mode server --role worker --config ${REMOTE_DIR}/pagesift.toml'"
done

echo "==> remote GPU node / NAT-behind worker 接入命令："
echo "    PAGESIFT_LOG=info PAGESIFT_CLUSTER_TOKEN=<token> PAGESIFT_REGION=remote-gpu \\"
echo "      pagesift serve --mode server --role worker --config /path/to/worker-gpu.toml"
