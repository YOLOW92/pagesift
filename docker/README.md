# PageSift 容器化与多服务器部署指南（1.8）

PageSift `1.8` 显式区分**单机模式（`--mode standalone`）**与**自适应集群模式（`--mode server`）**，支持三种部署拓扑，并内置异构硬件感知调度（保护 `< 1 GiB` 边缘节点免受重型任务 OOM 冲击，并将 GPU OCR / 浏览器渲染精准路由至具备相应能力的节点）。

---

## 镜像构建

> **关于 `yolowdoc 0.2.1` 补丁的构建说明**：当仓库根 [Cargo.toml](../Cargo.toml) 尚带有本地 `[patch.crates-io] yolowdoc = { path = "../yolow/yolowdoc" }` 时，请务必使用包装脚本 [build.sh](build.sh) 构建镜像（脚本会瞬态拷贝 `../yolow/yolowdoc` 并在退出时自动清理 `docker/.vendor`，不会污染工作区）。当 `yolowdoc 0.2.1` 发布至 crates.io 并移除 patch 后，可直接使用标准 `docker build -f docker/Dockerfile .`。

```bash
CUDA_VISIBLE_DEVICES="" bash docker/build.sh -t pagesift:latest
```

单机镜像冒烟校验（与 [docker-smoke.sh](../scripts/docker-smoke.sh) 完全兼容，默认入口为 `--mode standalone`）：

```bash
CUDA_VISIBLE_DEVICES="" bash scripts/docker-smoke.sh pagesift:latest
```

---

## 三种部署拓扑对比

| 拓扑 | 启动命令 / 编排文件 | 适用场景 | 集群协调开销 |
|---|---|---|---|
| **拓扑 1：多服务器单一自适应集群** | `--mode server --role gateway\|worker\|standby` + [deploy-adaptive.sh](scripts/deploy-adaptive.sh) | Docker + 无 Docker VPS + NAT 后 GPU 实例统一混部，单一 HTTP API 入口 | 有（Worker/Standby 单向出站连 Gateway `:7700`） |
| **拓扑 2：多服务器各自独立单实例** | `--mode standalone` + [docker-compose.standalone.yml](docker-compose.standalone.yml) + [deploy-standalone.sh](scripts/deploy-standalone.sh) | 每台服务器独立对外提供服务，支持 `/interact` 与 `keepSession` | **零**（无集群监听/日志/心跳） |
| **拓扑 3：多服务器 Docker Swarm** | [docker-stack.yml](docker-stack.yml) + [deploy-swarm.sh](scripts/deploy-swarm.sh) | 拥有 Docker 引擎的多节点声明式编排、加密 Overlay 网络与自动健康检查 | 有（加密 `pagesift-mesh` Overlay + Secrets/Configs） |

---

## 异构节点自适应调度规则

1. **硬件能力画像（`PSNC\x01`）**：每个 `--mode server --role worker` 启动时自动采集有效 vCPU、CPU 指令集（`AVX2` / `AVX-512` / `SHA-NI`）、cgroup/宿主机总内存与可用内存、Swap、可用磁盘、`detect_engines()` 浏览器状态、Docker 环境标记、`PAGESIFT_REGION`，以及受 `CUDA_VISIBLE_DEVICES` 与 `PAGESIFT_GPU` 严格门控的 GPU/VRAM 信息。
2. **`< 1 GiB` 边缘节点保护**：总内存 `< 1024 MiB` 的边缘节点（如 `edge-node`、`edge-ipv4-node`）自动拒收 `HeavyCompute`、`GpuOcr` 与 `BrowserRender` 任务，且单任务 `min_ram_mb` 不得超过节点 `avail_ram_mb` 的 `70%`；同时推荐在 [worker-edge.toml](configs/worker-edge.toml) 中设置 `max_browsers = 0`。
3. **非 Docker / NAT / IPv4-only 节点混部接入**：
   - **无 Docker 主机（如 `compute-node`）**：直接运行原生 `pagesift serve --mode server --role worker --config ...`。
   - **IPv4-only 主机（如 `edge-ipv4-node`）**：使用 `ssh -4` 部署，并在 `[cluster] gateways` 中填写网关的显式 IPv4 地址（配合 [gen-cluster-certs.sh](scripts/gen-cluster-certs.sh) 生成带 IP SAN 的证书）。
   - **NAT 后节点（如 remote GPU node、NAT-behind worker）**：Worker 采用纯出站 TCP 连接网关 `:7700`，无需公网入站端口；设置 `PAGESIFT_LOG=info` 启动后即可从日志获取 `token_hash` 登记到 [gateway.toml](configs/gateway.toml)。

---

## 健康检查与 Secrets

- 容器入口 [docker-entrypoint.sh](docker-entrypoint.sh) 支持将 Docker Swarm `*_FILE`（`PAGESIFT_API_KEYS_FILE`、`PAGESIFT_CLUSTER_TOKEN_FILE`、`PAGESIFT_LLM_API_KEY_FILE`、`PAGESIFT_SEARCH_API_KEY_FILE`）注入环境变量并 `exec pagesift "$@"`，保持 `tini`（PID 1）与非 root `uid 10001` 行为不变。
- 健康检查脚本 [healthcheck.sh](healthcheck.sh) 按角色区分探活：`standalone` 与 `gateway` 校验 `GET /healthz`，`worker` 与跟随态 `standby` 检查进程存活（避免未监听 `:3002` 被误判重启）。
- 完整配置项参见 [pagesift.example.toml](../docs/pagesift.example.toml)。
