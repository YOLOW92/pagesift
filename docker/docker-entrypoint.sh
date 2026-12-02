#!/usr/bin/env bash
# 容器入口：将 Docker Swarm *_FILE 机密注入环境变量后 exec pagesift（保持 tini PID 1 信号转发）。
set -euo pipefail

export_secret_file() {
    local var_name="$1"
    local file_var="${var_name}_FILE"
    local file_path="${!file_var:-}"
    if [ -n "$file_path" ] && [ -r "$file_path" ]; then
        local val
        val="$(tr -d '\r\n' < "$file_path")"
        export "$var_name=$val"
    fi
}

export_secret_file PAGESIFT_API_KEYS
export_secret_file PAGESIFT_CLUSTER_TOKEN
export_secret_file PAGESIFT_LLM_API_KEY
export_secret_file PAGESIFT_SEARCH_API_KEY

exec pagesift "$@"
