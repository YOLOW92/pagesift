#!/usr/bin/env bash
# 拓扑 2：多服务器各自独立单实例部署（--mode standalone，零集群通信与协调开销）
#
# 用法：
#   HOSTS="gateway-node compute-node" bash docker/scripts/deploy-standalone.sh [--dry-run]
set -euo pipefail

DRY_RUN=0
if [ "${1:-}" = "--dry-run" ]; then
    DRY_RUN=1
fi

HOSTS="${HOSTS:-localhost}"
PORT="${PAGESIFT_PORT:-3002}"
COMPOSE_FILE="docker/docker-compose.standalone.yml"

run_cmd() {
    if [ "$DRY_RUN" -eq 1 ]; then
        echo "[dry-run] $*"
    else
        "$@"
    fi
}

echo "==> 拓扑 2（多服务器各自独立单实例）"
for host in $HOSTS; do
    if [ "$host" = "localhost" ] || [ "$host" = "127.0.0.1" ]; then
        echo "==> 本地启动 standalone Docker Compose"
        run_cmd docker compose -f "$COMPOSE_FILE" up -d
    else
        echo "==> 远端主机 $host 启动 --mode standalone"
        ssh_flags=(-o BatchMode=yes -o ConnectTimeout=10)
        if [[ "${FORCE_IPV4:-0}" = "1" || "$host" == *ipv4* ]]; then
            ssh_flags+=(-4)
        fi
        run_cmd ssh "${ssh_flags[@]}" "$host" \
            "mkdir -p /etc/pagesift /var/lib/pagesift-standalone"
        run_cmd scp "${ssh_flags[@]}" docker/configs/standalone.toml "${host}:/etc/pagesift/standalone.toml"
        echo "    启动命令参考: ssh ${ssh_flags[*]} $host 'PAGESIFT_DATA_DIR=/var/lib/pagesift-standalone PAGESIFT_GPU=off CUDA_VISIBLE_DEVICES=\"\" pagesift serve --mode standalone --host 0.0.0.0 --port ${PORT} --config /etc/pagesift/standalone.toml'"
    fi
done
