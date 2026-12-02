#!/usr/bin/env bash
# 拓扑 3：多服务器 Docker Swarm 一键部署脚本
# 自动标记边缘/计算/GPU 节点标签、创建 Secrets（若不存在）并部署 docker/docker-stack.yml。
#
# 用法：
#   EDGE_NODES="oracle-tokyo" COMPUTE_NODES="aiseek-main" GPU_NODES="" \
#   STACK_NAME=pagesift bash docker/scripts/deploy-swarm.sh [--dry-run]
set -euo pipefail

DRY_RUN=0
if [ "${1:-}" = "--dry-run" ]; then
    DRY_RUN=1
fi

STACK_NAME="${STACK_NAME:-pagesift}"
STACK_FILE="docker/docker-stack.yml"
EDGE_NODES="${EDGE_NODES:-}"
COMPUTE_NODES="${COMPUTE_NODES:-}"
GPU_NODES="${GPU_NODES:-}"
STANDBY_NODES="${STANDBY_NODES:-}"

run_cmd() {
    if [ "$DRY_RUN" -eq 1 ]; then
        echo "[dry-run] $*"
    else
        "$@"
    fi
}

echo "==> 拓扑 3（Docker Swarm Stack: $STACK_NAME）"

for n in $EDGE_NODES; do
    run_cmd docker node update --label-add tier=edge "$n"
done
for n in $COMPUTE_NODES; do
    run_cmd docker node update --label-add tier=compute "$n"
done
for n in $GPU_NODES; do
    run_cmd docker node update --label-add gpu=true --label-add tier=compute "$n"
done
for n in $STANDBY_NODES; do
    run_cmd docker node update --label-add pagesift.standby=true --label-add tier=compute "$n"
done

if [ "$DRY_RUN" -eq 0 ]; then
    if ! docker secret inspect pagesift_api_keys >/dev/null 2>&1; then
        printf '%s' "${PAGESIFT_API_KEYS:-change-me}" | docker secret create pagesift_api_keys -
    fi
    if ! docker secret inspect pagesift_cluster_worker_token >/dev/null 2>&1; then
        token="${PAGESIFT_CLUSTER_TOKEN:-$(openssl rand -hex 32)}"
        printf '%s' "$token" | docker secret create pagesift_cluster_worker_token -
    fi
fi

run_cmd docker stack deploy -c "$STACK_FILE" "$STACK_NAME"
echo "==> 已提交 Swarm Stack '$STACK_NAME'；非 Docker 原生节点可通过暴露的 :7700 作为外部 Worker 接入。"
