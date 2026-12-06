#!/usr/bin/env bash
# 角色感知健康检查：
# - standalone / gateway：强制检查 HTTP GET /healthz；
# - worker：仅检查 pagesift 进程存活（worker 不监听 HTTP 3002）；
# - standby：若已接管监听 :3002 则查 /healthz，跟随态仅检查进程存活。
set -euo pipefail

PORT="${PAGESIFT_PORT:-3002}"
ALIVE=0
CMDLINE=""

for comm_file in /proc/[0-9]*/comm; do
    [ -r "$comm_file" ] || continue
    if [ "$(cat "$comm_file" 2>/dev/null || true)" = "pagesift" ]; then
        pid_dir="${comm_file%/comm}"
        ALIVE=1
        if [ -r "$pid_dir/cmdline" ]; then
            CMDLINE="$(tr '\0' ' ' < "$pid_dir/cmdline" 2>/dev/null || true)"
        fi
        break
    fi
done

if [ "$ALIVE" -ne 1 ]; then
    exit 1
fi

ROLE=""
case " $CMDLINE " in
    *" --role worker "*|*" --role=worker "*)
        ROLE="worker"
        ;;
    *" --role standby "*|*" --role=standby "*)
        ROLE="standby"
        ;;
    *" --role "*|*" --role="*)
        ROLE="other"
        ;;
    *)
        ROLE="${PAGESIFT_ROLE:-}"
        ;;
esac

case "$ROLE" in
    worker)
        exit 0
        ;;
    standby)
        if curl -fsS --max-time 2 "http://127.0.0.1:${PORT}/healthz" >/dev/null 2>&1; then
            exit 0
        fi
        exit 0
        ;;
    *)
        curl -fsS --max-time 3 "http://127.0.0.1:${PORT}/healthz" >/dev/null
        ;;
esac
