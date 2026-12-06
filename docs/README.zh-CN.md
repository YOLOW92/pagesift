<div align="center">

<img src="https://raw.githubusercontent.com/YOLOW92/pagesift/main/docs/assets/logo.png" alt="PageSift Logo" width="180" />

# pagesift 1.8.1

**本地优先的 Rust 网页与文档采集解析引擎——原生 YOLOW 解析器、cgroup 感知统一自适应资源治理、持续 Loop 同步、可验证 DataGraph、预算受控 ContextPack 与实时 Resolve 结论核验。**  
单个自托管 Rust 二进制，内置 CLI、Firecrawl v1/v2 与 Jina Reader HTTP API、MCP 服务、C ABI，以及 Python / Node.js 原生包（支持 Linux、macOS 与 Windows 本地及远程 CDP）。

[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](../LICENSE)
[![Commercial license](https://img.shields.io/badge/commercial-license%20available-green.svg)](COMMERCIAL.md)
[![Release](https://img.shields.io/github/v/release/YOLOW92/pagesift?include_prereleases)](https://github.com/YOLOW92/pagesift/releases)
[![crates.io](https://img.shields.io/crates/v/pagesift.svg)](https://crates.io/crates/pagesift)
[![PyPI](https://img.shields.io/pypi/v/pagesift.svg)](https://pypi.org/project/pagesift/)
[![npm](https://img.shields.io/npm/v/@pagesift/node.svg)](https://www.npmjs.com/package/@pagesift/node)
[![PageSift MCP server – quality and maintenance score on Glama](https://glama.ai/mcp/servers/YOLOW92/pagesift/badges/score.svg)](https://glama.ai/mcp/servers/YOLOW92/pagesift)
[![Discord](https://img.shields.io/badge/Discord-join-5865F2?logo=discord&logoColor=white)](https://discord.gg/esA3wMZVvA)

[English](../README.md) · **简体中文** · [日本語](README.ja.md) · [Español](README.es.md)

</div>

<!-- readme-template: v2 -->
<!-- section: overview -->
## 它是什么

`pagesift` 在单个受内存上限约束的 Rust 进程中，将实时网页、本地二进制文档、归档与长周期监控信源转换为确定性 Markdown、Schema 校验 JSON、带来源谱系的 `DataGraph` 关系图谱、受 Token 与证据约束编译的 `ContextPack` 上下文、可持续增量复核的 `Resolve` 结论图谱，以及全接口接入的 `Mesh` / `Compute` / `Runtime` 持久化工作流。跨 **42 个 crate** 工作区全面对齐 6 个原生 `yolow*` 组件（`yolow64`、`yolowzstd`、`yolowdoc`、`yolowhtml`、`yolowsyntax`、`yolowpdf`），共用单一 `SmallCache` 全局分配器、统一 `ExecutionBudget` / `MemoryPressure` / `Admission` 资源治理（含 cgroup `CPUQuota` 线程上限控制）、`--mode standalone|server` 异构节点调度（`NodeCapabilities` + Docker Swarm）、`#![forbid(unsafe_code)]` 与 `#![deny(unsafe_op_in_unsafe_fn)]` 分层内存安全边界，以及全接口落地的 `pagesift-mesh`（含远程 HTTP `MeshTransport`）、`pagesift-compute` 与 `pagesift-runtime`（含 `ScraperStepExecutor`），无需外挂 Python、JVM 或 Node worker；本地或远程 CDP 浏览器（含 Windows Win32 Job Object 托管）、NVIDIA GPU OCR 与用户自带大模型端点仅在需要时按需接入。

可替代或协同使用：**Firecrawl**（自托管 v1/v2 API）、**Jina Reader**（`/r/` 与 `/s/`）、**Crawl4AI**、**trafilatura**、**Readability**、**pymupdf4llm**、**Docling**、**Kreuzberg** 与 **xberg**。

<!-- section: sponsors -->
## 赞助商

<a href="https://proxy-seller.com/?partner=9CCCBD6151334AC0"><img src="https://raw.githubusercontent.com/YOLOW92/pagesift/main/docs/assets/sponsor-proxyseller.jpg" alt="Proxy-Seller: residential and ISP proxies, promo code PAGESIFT" width="720" /></a>

> 推广链接：通过此链接购买，项目可能获得佣金。

[**Proxy-Seller**](https://proxy-seller.com/?partner=9CCCBD6151334AC0) 赞助了 pagesift：住宅、ISP 与数据中心代理 IP（IPv4/IPv6），220+ 地区，7×24 支持。使用优惠码 `PAGESIFT`，ISP / IPv4 / 住宅代理可享 85 折。*推广链接：通过此链接购买，项目可能获得佣金。*

<a href="https://byteful.com/?utm_source=github&amp;utm_medium=github-sponsor&amp;utm_campaign=pagesift_github_sponsorship"><img src="https://raw.githubusercontent.com/YOLOW92/pagesift/main/docs/assets/sponsor-byteful.png" alt="Byteful: ethical residential, mobile, ISP and datacenter proxies, promo code PAGESIFT10" width="720" /></a>

[**Byteful**](https://byteful.com/?utm_source=github&utm_medium=github-sponsor&utm_campaign=pagesift_github_sponsorship) 提供来源合规的住宅、移动、ISP 与数据中心代理，以及数据抓取和 AI 自动化工具。使用优惠码 `PAGESIFT10`，住宅代理可享 9 折。

<!-- section: facts -->
## 速览

- **分层运行时：** 入口层（`CLI`/`HTTP`/`MCP`/FFI/Python/Node.js）→ SSRF 防护网络与自适应采集（`HTTP`/内嵌 JSON/本地或远程 CDP）→ 原生 `yolow*` 解析器 → 深化 `Loop`、`DataGraph`、`Context` Track 2、`Resolve` 及全接口 `Mesh` / `Compute` / `Runtime`（`ns=15` `m`/`k`/`w`、HTTP `MeshTransport`、`ScraperStepExecutor`）→ 统一 `ExecutionBudget` / `MemoryPressure` / `Admission` 与 cgroup 线程治理（`pagesift-flow`）
- **支持输入：** URL、HTML、PDF（文本层 + 可选 PP-OCRv6 / 公式识别）、上传图片文件（开启 OCR 时）、Office 与 OpenDocument、RTF/WordPerfect/HWP、电子书、邮件、嵌套压缩包（`zip`、`tar`、`7z`）、SQLite/CSV、373 种代码语言与 WARC 归档（[格式矩阵](parse-api.md)）
- **输出产物：** Markdown、HTML、原始 HTML、链接、导出图片/附件、RAG 分块、Schema JSON、`DataGraph`（`graph.jsonl`、引用链、声明生命周期、冲突、`fact_clusters`、`?asOf=`）、`ContextPack`（`KnowledgeUnit`、`ContextDelta`、`provenanceManifest`）、`Resolve`（`ConclusionRecord`、`CounterSearchAudit`、`ResolveEvent`）、`Mesh`/`Compute`/`Runtime` 持久化记录，并在不完整抓捕时返回结构化告警
- **调用接口：** CLI · Firecrawl v1/v2 HTTP API（`/v2/mesh`、`/v2/compute`、`/v2/runtime`）· Jina Reader（`/r/`、`/s/`）· MCP（stdio / HTTP）· Python · Node.js / TypeScript（`browserRemote` / `browserExecutable` / `browserEngine`）· Rust crate（`pagesift` 及 `pagesift-mesh` / `pagesift-compute` / `pagesift-runtime`）· C ABI（Go、Java、Kotlin、C#、Ruby、PHP、Lua、Perl、Dart、Swift、Zig）· LangChain / LlamaIndex
- **平台与部署：** 单二进制（`serve --mode standalone|server --role standalone|all|gateway|worker|standby`）、Linux/macOS 内存遥测与异构 `NodeCapabilities` 调度（`<1 GiB` 边缘防护、70% 内存门控）及 [Docker Swarm 编排](../docker/docker-stack.yml)；预编译 CLI 与 C ABI 覆盖 Linux `x86_64`/`aarch64`（glibc ≥ 2.28）与 macOS `arm64`；预编译 `@pagesift/node` 覆盖 Linux `x86_64`/`aarch64`（glibc）、Linux `x86_64` musl、macOS `arm64` 与 Windows `x86_64` MSVC；Windows `x86_64` 与 Linux `musl` CLI 支持源码编译（`cargo install pagesift --locked`，`pagesift-cdp` 内置 Win32 Job Object 本地浏览器与远程 `ws://` CDP）；Docker `ghcr.io/yolow92/pagesift:1.8.1`（压缩 `88.66 MiB` / 解压 `341 MB`，[部署指南](../docker/README.md)）
- **索引与版本：** 机器可读文档索引 [llms.txt](../llms.txt) · Apache-2.0 或[商业支持](COMMERCIAL.md) · **1.8.1**（[发行说明](releases/1.8.1.md)）

<!-- section: install -->
## 安装与快速开始

| 入口 | 安装命令 | 最小调用 |
|---|---|---|
| CLI | `cargo install pagesift --locked` | `pagesift scrape https://example.com` |
| Python | `pip install pagesift` | `pagesift.scrape("https://example.com").markdown` |
| Node.js | `npm install @pagesift/node` | `(await new Scraper().scrape("https://example.com")).markdown` |
| 服务端 | `docker run -p 3002:3002 ghcr.io/yolow92/pagesift:1.8.1` | `curl localhost:3002/r/https://example.com` |
| MCP | — | `claude mcp add pagesift -- pagesift mcp` |

<details>
<summary>快速上手示例：CLI、Python、Node.js、HTTP API 与 MCP</summary>

**CLI**

```bash
pagesift scrape https://example.com                          # 干净 Markdown 输出到 stdout
pagesift scrape --graph https://example.com                  # Markdown + DataGraph 来源谱系与声明
pagesift scrape report.pdf                                   # 本地 PDF、Office、电子书、邮件、压缩包、代码或 WARC
pagesift --ocr scrape scan.pdf                               # 对扫描 PDF 页或上传图片做 OCR
pagesift crawl https://docs.rs --limit 500 --out ./data/     # 整站爬取落盘（加 --graph 生成 graph.jsonl）
pagesift graph inspect ./data/graph.jsonl                    # 查看引用、来源谱系、声明与冲突
pagesift sync init --id docs --seed https://example.com      # 注册并运行持久化 Loop 数据源
pagesift context pack --file report.pdf "rate limits"        # 编译带引用溯源清单的预算受限 ContextPack
pagesift resolve check --store ./data/store --source-id docs --answer "Plan Pro costs $99/yr." # 核验并持久化结论
pagesift extract --schema schema.json https://example.com    # 带选择器漂移自修复的 Schema JSON 抽取
pagesift doctor                                              # 检查本机浏览器、GPU 与模型环境
```

**Python 与 Node.js**

```python
import pagesift

page = pagesift.scrape("https://example.com", formats=["markdown", "links"])
print(page.markdown, page.metadata["title"], page.links)

with pagesift.Scraper(store_path="./data/store") as s:
    pack = s.context(action="pack", source_ids=["docs"], query="rate limits", budget_tokens=1024)
    verdict = s.resolve(action="check", source_ids=["docs"], answer="Plan Pro costs $99/yr.")
    print(pack["pack"]["compiledContext"], verdict["conclusion"]["state"])
```

```typescript
import { Scraper } from '@pagesift/node'

const scraper = new Scraper({
  storePath: './data/store',
  // 连接远程 CDP 端点（或改传 browserExecutable + browserEngine）
  browserRemote: 'ws://127.0.0.1:9222',
  browserEngine: 'chrome',
})
const page = await scraper.scrape('https://example.com', { formats: ['markdown', 'links'] })
const pack = await scraper.context({ action: 'pack', sourceIds: ['docs'], query: 'rate limits', budgetTokens: 1024 })
const verdict = await scraper.resolve({ action: 'check', sourceIds: ['docs'], answer: 'Plan Pro costs $99/yr.' })
console.log(page.markdown, pack.pack, verdict.conclusion?.state)
```

**HTTP 服务（`Firecrawl v1/v2`、`Jina Reader`、`/v2/sources`、`/v2/graph`、`/v2/context`、`/v2/resolve`、`/v2/mesh`、`/v2/compute`、`/v2/runtime`）与 MCP**

```bash
docker run -d -p 3002:3002 -v pagesift-data:/data -e PAGESIFT_API_KEYS=sk-test ghcr.io/yolow92/pagesift:1.8.1

curl -s localhost:3002/v2/scrape -H 'Authorization: Bearer sk-test' -H 'Content-Type: application/json' \
  -d '{"url":"https://example.com","formats":["markdown"]}'
curl -s localhost:3002/r/https://example.com -H 'Authorization: Bearer sk-test'
curl -s localhost:3002/v2/parse -H 'Authorization: Bearer sk-test' -F file=@report.pdf -F 'options={"formats":["markdown"]}'
curl -s localhost:3002/v2/context/pack -H 'Authorization: Bearer sk-test' -H 'Content-Type: application/json' \
  -d '{"sourceIds":["docs"],"query":"rate limits","budgetTokens":1024}'
curl -s localhost:3002/v2/resolve/check -H 'Authorization: Bearer sk-test' -H 'Content-Type: application/json' \
  -d '{"sourceIds":["docs"],"answer":"Plan Pro costs $99/yr."}'

pagesift mcp                                                 # stdio 模式，供单个智能体使用
pagesift mcp http --port 3003                                # 本机共享 HTTP MCP 守护服务
```

</details>

MCP 提供 `pagesift_scrape`、`pagesift_batch_scrape`、`pagesift_crawl`、`pagesift_poll_job`、`pagesift_cancel_job`、`pagesift_map`、`pagesift_interact`、`pagesift_interact_stop`、`pagesift_sync`、`pagesift_graph_query`、`pagesift_context`、`pagesift_resolve`、`pagesift_mesh`、`pagesift_compute`、`pagesift_runtime`，以及配置模型后启用的 `pagesift_agent` 和 `pagesift_agent_status`。详见[共享 MCP 服务](mcp-service.md)、[Context 文档](context.md)与 [Resolve 文档](resolve.md)。

<!-- section: capabilities -->
## 能力面板

按系统架构分层列出当前已落地的能力与对应文档：

| 架构平面 | 已实现能力 | 参考文档 |
|---|---|---|
| **接口与协议兼容** | 自托管 CLI（含 `mesh`/`compute`/`runtime`）、Firecrawl v1/v2 HTTP API（`/v2/scrape`、`/v2/crawl`、`/v2/parse`、`/v2/monitor`、`/v2/sources`、`/v2/graph`、`/v2/context`、`/v2/resolve`、`/v2/mesh`、`/v2/compute`、`/v2/runtime`、`/v2/agent`、`/interact`）、Jina Reader（`/r/`、`/s/`）、MCP（stdio/HTTP）、Python、Node.js/TS（`browserRemote`、`browserExecutable`、`browserEngine`）、Rust 库、C ABI 绑定 | [parse-api.md](parse-api.md) · [context.md](context.md) · [resolve.md](resolve.md) · [mcp-service.md](mcp-service.md) |
| **网络抓捕与安全策略** | HTTP 条件请求（`ETag`/`Last-Modified`）、SSRF 与 DNS 重绑定防护、`robots.txt` 与单站点限速、身份租约、内嵌 JSON 直出合成、本地或远程 CDP 浏览器（`Lightpanda`/`moli`/Chrome/Chromium/Edge，Windows 原生 Win32 Job Object 整树回收）与 `/interact` 会话、按需启用的 `[itna]` 阻断恢复 | [interact.md](interact.md) · [http-sessions.md](http-sessions.md) · [bot.md](bot.md) |
| **原生容器解析与 OCR** | 与 6 个 YOLOW 原生组件全面对齐（`yolowhtml` + `yolowhtml-dom 0.2.0`、`yolowpdf` + `yolowpdf-ocr/gpu/infer 0.3.0`、`yolowdoc 0.2.1`、`yolowsyntax 0.2.1`、`yolowzstd 0.3.1`、`yolow64 0.5.2`），涵盖网页、Office/ODF、电子书、邮件、嵌套压缩包、SQLite/CSV、373 种代码语言（含 32+ 语言 AST 切分）、WARC 与 PP-OCRv6 / PP-FormulaNet（CPU/GPU） | [parse-api.md](parse-api.md) |
| **资源治理与内存安全** | `pagesift-sys` 单一 `SmallCache` 全局分配器（`alloc.rs` `65/65` 条 `// SAFETY:` 不变式）；统一 `ExecutionBudget`、cgroup v1/v2 `CPUQuota` 线程上限（`CPUQuota=200%` 下 `NLWP <= 9`）、4 级滞回 `MemoryPressure`（PSI + BOCPD/Welford `RestTracker`）与 `Admission` `ComputePermit` / `GpuPermit` / `gpu_shadow_price`；在 42 个工作区 crate 中，17 个上层/核心库 crate（含 `pagesift-rustls` 及 `pagesift-mesh`/`pagesift-compute`/`pagesift-runtime`）维持 `#![forbid(unsafe_code)]`，16 个底层/热点 crate 采用 `#![deny(unsafe_code)]` + `#![deny(unsafe_op_in_unsafe_fn)]`，连同 `pagesift-cdp` 共 17 个 crate 启用 `#![deny(unsafe_op_in_unsafe_fn)]` | [architecture.md](architecture.md) |
| **结构抽取与调研代理** | 保结构正文 Markdown（公式/代码/表格 `<caption>` 与 `hidden="until-found"`）、RAG `queryFilter` 与分块、带选择器记忆及 DOM 自修复的 Schema 抽取，以及基于归档证据交叉核验字段的 `/v2/agent` | [structured-extract.md](structured-extract.md) · [agent-api.md](agent-api.md) |
| **持续 Loop 同步与监控** | 持久化 `pagesift sync` / `/v2/sources` 数据源（抗混叠周期检测、BOCPD + Shiryaev-Roberts 变点与突发体制切换及 `SyncAuxState` 水合、分层 Gamma-Poisson 收缩与 Lagrange 注水、Hub 协同前移、模态耗时与标签影子价格、`DirectBrowser` 探针、贝叶斯惊异遗忘、租户隔离迁移、可靠性删失），以及 `/v2/monitor` 块级 diff 与 Webhook | [monitor.md](monitor.md) · [incremental-collection.md](incremental-collection.md) |
| **DataGraph 谱系与证据** | 跨页面、跨信源证据图谱（`graph.jsonl`、`graph_summary.json`、`/v2/graph/claims`、`/history`、`/conflicts`、`?asOf=`）：持久化文档引用、跳转/规范链/附件溯源、上下文单位与货币消歧、独立信源根 `OriginRelation` 与 `fact_clusters`、声明生命周期（`Active`、`Superseded`、`Withdrawn`、`Unverified`、`EvidenceDegraded`） | [architecture.md](architecture.md) |
| **Context 知识与上下文编译** | 跨版本 `KnowledgeUnit` 逻辑身份与歧义追踪（`boundedUot`/`greedyDice`/`exactAnchorOnly`、`unit_cross_doc` 跨文档聚类、SIMD MinHash 速写）、按依赖失效的原子 `ContextDelta` 与幂等位点、两跳 `hybrid_retrieval` + 词法/符号/双时间（`asOf` + `effectiveAt`）/谱系 `Search`、受预算与 `MustKeep` 约束的 `ContextPack`（`pack_adapt`/`submodularClosure`/`boundedDpp`/`edgeSalience`）及 `field_verify`/`provenanceManifest`、VOI `Action`（`action_eval`、消费者 `feedback`）与漂移防护 `Learn` | [context.md](context.md) |
| **Resolve 证据核验与活态维护** | GC 免疫 `ns::RESOLVE` 持久化 `ConclusionRecord` 结论图谱、保上下文声明拆分与确定性七层 `Check`（`scope_rules`、多跳 `numeric_chain`、实体隔离、双时间轴、币种/周期/单位归约、极性与限定词、因果保守、`originRoot` 镜像折叠与 `origin_export`、比较反例与勘误证伪）、带 `absence_is_not_proof` 审计的 `Counter` 反证、VOI 门控 `Gap` 补采与 `BudgetedOcr` `ocr_verify`、可选 `HybridAssisted` 裁决、VOI 调度的 Salsa 式 `Live` 增量调和，以及 `HardEvidence` PAV/CUSUM `Learn` | [resolve.md](resolve.md) |
| **自适应集群与 Docker 蜂群** | 显式 `--mode standalone\|server`（`PAGESIFT_MODE`）拆分开销为零的单机模式与基于 Linux/macOS 内存遥测、`NodeCapabilities`（`PSNC\x01`）+ `TaskResourceNeed` 的异构 `pagesift-cluster` 调度（`<1 GiB` 边缘节点保护、70% 可用内存门控、能力感知分片交接），配合加密 `docker/docker-stack.yml` Docker Swarm 蜂群与独立 Compose 编排 | [docker/README.md](../docker/README.md) · [architecture.md](architecture.md) |
| **Mesh / Compute / Runtime** | 基于 `pagesift-store` `ns=15`（`m`/`k`/`w` 前缀）且全接口打通（HTTP `/v2/mesh`、`/v2/compute`、`/v2/runtime`、CLI、MCP、C ABI、Python、Node.js）的 `#![forbid(unsafe_code)]` 引擎：`pagesift-mesh`（`Link` + SSRF 防护远程 HTTP `MeshTransport`/`Match`/`Bundle`/`Memory`/`Events`/`Team`/`Trust`/`Learn`）、`pagesift-compute`（`Calc`/8 项 `Align`/`Update` DAG/隔离 `Scenario`/`Recipe`/`Run`）与 `pagesift-runtime`（`Task`/`Compile`/`ControlPlaneFence` `Route`/CAS `Live` + `SIGKILL` 恢复/`Compose` 及 `ScraperStepExecutor`） | [architecture.md](architecture.md) · [1.8.1 发行说明](releases/1.8.1.md) |

<!-- section: performance -->
## 性能摘要

为让首页聚焦系统设计与主流程，完整对比表、测试机环境、竞品口径和局限说明均收在 [benchmarks.md](benchmarks.md)：

- **时延表现（1.4 / 1.6.0 / 1.8.1 已记录基准，单 worker，纯 CPU，越低越好）：** PDF → Markdown `2.5–2.58 ms/页`（1,269 页）；HTML → Markdown `0.23–0.24 ms/页`（600 文档）；Content `perf_gate` 中位数 `1.90 ms`（`blog 100KB`）/ `7.50 ms`（`wiki 250KB`）；Resolve 确定性 `Check` `p50 129 µs` / `p99 211 µs`（`400` 次核验），`Live` 增量调和 `6,312 µs` 对比全量重验 `35,285 µs`（`60` 条持久化结论加速 `5.59x`）；`--release` Docker MCR HTTP `p50`：`/healthz` `0.39 ms`、`/v2/compute` `1.18 ms`、`/v2/mesh` `5.76 ms`、`/v2/runtime` `6.42 ms`（冷启 `19 ms`）。
- **吞吐、质量与体积（1.4 / 1.6.0 / 1.8.1 已记录基准）：** Office 进程内 `81.9–210.0 文件/s`（越高越好）；HTML → Markdown 平均 F1 `1.000`；WCXB F1 `0.866`；RAG 查询召回 `0.929`（越高越好）；Context `Search + Pack` 在 `1–16` 线程下达 `2,557.2–23,255.9 QPS`（增量加速 `3.48x`，RSS `33.0–47.72 MiB`）；Resolve `Check` 达 `7,506.9 QPS`（RSS `33.85 MiB`，`64` 例对抗样本误支持率 `0.0`、精确率/召回率 `1.0`，QPS/精确率/召回率越高、误支持率/RSS 越低越好）；Docker 镜像压缩 `88.66 MiB` / 解压 `341 MB`（空载 RSS `26.06 MiB`，越低越好）。
- **完整评分卡与发布评测：** [benchmarks.md](benchmarks.md) · [完整基准报告](../benchmarks/history/1.4/results/final/new/report.md) · [1.8.1 发行说明](releases/1.8.1.md) · [1.8.0](releases/1.8.0.md) · [1.7.0 Resolve 评测记录](releases/1.7.0.md) · [1.6.0 Context 与 Loop 评测记录](releases/1.6.0.md)

<!-- section: architecture -->
## 系统架构与核心流程

内核以单一编译型 Rust 二进制运行，解析、状态存储与调度后面不依赖任何托管解释器运行时。CPU 工作线、外部 YOLOW 并行任务、GPU OCR 与浏览器标签共用一套 cgroup 感知准入控制（`ExecutionBudget` 与 `MemoryPressure`）；内部运行阈值只在在线统计检验达到显著水平（`δ = 0.05`）后才自适应调整。

### 分层架构与 YOLOW 六组件管道

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/arch-pipeline-dark.svg" />
  <img src="assets/arch-pipeline-light.svg" alt="PageSift 分层架构与 YOLOW 六组件管道" width="860" />
</picture>

*架构图：[浅色 SVG](assets/arch-pipeline-light.svg) · [深色 SVG](assets/arch-pipeline-dark.svg)*

### 统一自适应资源治理与内存安全

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/runtime-governance-dark.svg" />
  <img src="assets/runtime-governance-light.svg" alt="统一 ExecutionBudget、MemoryPressure、Admission 与分层 unsafe 安全边界" width="860" />
</picture>

*治理图：[浅色 SVG](assets/runtime-governance-light.svg) · [深色 SVG](assets/runtime-governance-dark.svg)*

### 集群角色与平台 CDP 拓扑矩阵

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/deploy-topology-dark.svg" />
  <img src="assets/deploy-topology-light.svg" alt="PageSift 集群角色、本地/远程 CDP 与平台分发矩阵" width="860" />
</picture>

*拓扑图：[浅色 SVG](assets/deploy-topology-light.svg) · [深色 SVG](assets/deploy-topology-dark.svg)*

### 持续 Loop 闭环调度（`Observe → Learn → Decide → Execute → Verify`）

通过 `pagesift sync` 或 `/v2/sources` 注册的持久化信源，会在每个调度周期内运行完整自适应闭环，并在瞬时观测不可靠时保护既有高可信声明不被误撤回，同时按需增量调和到 `ContextStore` 与 `ResolveStore`：

```mermaid
flowchart LR
    Obs["观测调度<br/>周期与突发 · 预算分配"]
    Dec["模态决策<br/>304 · HTTP · CDP"]
    Exe["执行筛查<br/>抓取 · 异常删失"]
    Ver["核验提交<br/>声明 · Context · Resolve"]

    Obs --> Dec --> Exe --> Ver --> Obs
```

### 证据核验 `/v2/agent` 闭环

```mermaid
flowchart LR
    subgraph Agent["/v2/agent 闭环"]
        Q["问题 + Schema"] --> M["用户模型"]
        M --> T["抓取 / 搜索<br/>策略防护"]
        T --> Ev["归档证据"]
        Ev --> Check{"充分?"}
        Check -->|继续| M
        Check -->|完成| Verify["证据核验输出"]
    end
```

### 工作区 Crate 分层图

| 架构层 | 包含 Crate |
|---|---|
| **接口入口与多语言绑定** | `pagesift`（CLI 与 Rust 库）、`pagesift-api`（HTTP 服务与契约类型）、`pagesift-mcp`（MCP stdio/HTTP）、`pagesift-py`、`pagesift-node`、`pagesift-ffi`（C ABI） |
| **编排调度、决策与图谱** | `pagesift-engine`、`pagesift-plan`、`pagesift-hooks`、`pagesift-llm`、`pagesift-search`、`pagesift-graph` |
| **网络传输、策略与浏览器** | `pagesift-net`、`pagesift-policy`、`pagesift-rustls`、`pagesift-cdp`（Unix + Win32 Job Object + 远程 CDP）、`pagesift-media`、`pagesift-itna` |
| **网页结构解析与前沿调度** | `pagesift-html`（`yolowhtml-dom`）、`pagesift-content`（`yolowhtml`）、`pagesift-extract`、`pagesift-diff`、`pagesift-frontier` |
| **原生文档与 OCR 引擎** | `pagesift-pdf`（`yolowpdf`）、`pagesift-office`（`yolowdoc`）、`pagesift-syntax`（`yolowsyntax`）、`pagesift-ocr`（`yolowpdf-ocr`）、`pagesift-infer`（`yolowpdf-infer`）、`pagesift-gpu`（`yolowpdf-gpu`） |
| **运行时、统计数学与持久化** | `pagesift-flow`（NUMA 工作池、`Admission` 许可与 cgroup 准入）、`pagesift-stat`、`pagesift-base64`（`yolow64`）、`pagesift-compress`（`yolowzstd`）、`pagesift-sys`（`SmallCache`）、`pagesift-store`（`ns=14` 与 `ns=15` `r`/`m`/`k`/`w`）、`pagesift-sink`、`pagesift-cluster`（`--mode standalone\|server`、`NodeCapabilities` HRW） |
| **Mesh/Compute/Runtime 与测试** | `pagesift-mesh`、`pagesift-compute`、`pagesift-runtime`（`#![forbid(unsafe_code)]`，经 `pagesift-engine` 全量接入 HTTP/CLI/MCP/FFI/Python/Node.js）、`pagesift-testkit`、`pagesift-fuzz` |

关于 cgroup 定容、统计检验基线（`δ = 0.05` 的 USL 并发拟合、生存分析超时、Thompson 采样）、增量交付检查点与字节范围媒体归档验证，请见 [完整架构文档](architecture.md)。

<!-- section: choose -->
## 什么时候用，什么时候不用

**适合**

- 把网页、PDF、Office 套件、归档或代码库干净地送入智能体、RAG 管道或下游数据流程，且不愿外挂多套重型解释器运行时，同时需要统一的 cgroup 资源预算防护
- 在固定 Token 预算下编译保表头、保否定/限定词、保单位、带有效时间与冲突对偶展示及机器可核验引用清单的 `ContextPack`
- 将大模型回答与事实声明沉淀为持久化 `ConclusionRecord` 结论图谱，执行确定性七层证据核验、主动反证探针，并在信源变动时做增量 `Live` 复核
- 自托管兼容 Firecrawl 与 Jina Reader 协议及共享 MCP 工具链的服务，或在 Linux、macOS 与 Windows 上通过本地或远程 `ws://` CDP 驱动 Node.js / CLI 管线
- 长期跟踪变化信源：需要突发体制检测、按成本代价触发浏览器、追踪引用谱系与发现跨源事实冲突

**这些情况选别的**

- **你需要免部署的托管云服务。** `pagesift` 面向自托管与私有环境。
- **你需要全自动破解交互式验证码。** 系统只对访问阻断分类，交互式 CAPTCHA 会保留并交由人类处理（`[itna]` 默认关闭且不绕过验证码）。
- **你只抓图片 URL 且不开 OCR。** 上传/本地图片文件需开启 `--ocr`（`[ocr] enabled = true`）；纯图片 URL 或未开 OCR 的图片上传返回 `UNSUPPORTED_OPTION`。

<!-- section: license -->
## 许可证

[Apache-2.0](../LICENSE)。如需专属技术支持、SLA 保障或企业级合作协议，请查阅[商业许可与支持](COMMERCIAL.md)或写信至 `licensing@pagesift.dev`。

<!-- section: changelog -->
## 1.8.1 新增

PageSift 1.8.1 完成了 **1.8 Mesh**、**1.9 Compute** 与 **2.0 Runtime** 的全接口接入，覆盖 HTTP（`/v2/mesh`、`/v2/compute`、`/v2/runtime` 及其子路由与集群网关转发）、CLI（`pagesift mesh`/`compute`/`runtime`）、MCP（`pagesift_mesh`/`pagesift_compute`/`pagesift_runtime`）、C ABI、Python 与 Node.js；落地 SSRF 防护的远程 HTTP `MeshTransport` 与 `ScraperStepExecutor` 步进执行器（含 `SIGKILL` 崩溃恢复与并发竞态测试）；深化 **1.6 Context** Track 2（`unit_cross_doc`、`hybrid_retrieval`、`pack_adapt`、`field_verify`、`action_eval`、`feedback`）与 **1.7 Resolve**（`scope_rules`、`numeric_chain`、`origin_export`、`voi_schedule`、`BudgetedOcr` `ocr_verify` 及货币/单位标点分词修复）；修复 macOS 内存遥测（`sysctl` + Mach `host_statistics64`）、集群未知内存准入与能力感知分片交接暂停、显式与环境变量 GPU 预算分离、`64 KiB` `BODY_CAP` 最小下限及嵌套 cgroup `CPUQuota` 委托；并记录 `1.8.1` Docker 镜像体积（压缩 `88.66 MiB` / 解压 `341 MB`）与 `Context`/`Resolve`/`MCR` 实测基准。

[发布说明](releases/1.8.1.md) · [1.8.0](releases/1.8.0.md) · [1.7.0](releases/1.7.0.md) · [1.6.3](releases/1.6.3.md) · [1.6.2](releases/1.6.2.md) · [1.6.1](releases/1.6.1.md) · [1.6.0](releases/1.6.0.md) · [1.5.6](releases/1.5.6.md) · [全部版本](releases/) · [CHANGELOG](CHANGELOG.md)

---

## 社区

问题或反馈：[Discord](https://discord.gg/esA3wMZVvA) · [Issues](https://github.com/YOLOW92/pagesift/issues) · [Discussions](https://github.com/YOLOW92/pagesift/discussions)

## 引用

```bibtex
@software{pagesift2026,
  title  = {PageSift: Rust Web and Document Extraction Engine for AI Pipelines},
  author = {YOLOW92},
  year   = {2026},
  url    = {https://github.com/YOLOW92/pagesift},
  note   = {Version 1.8.1}
}
```

## Star History

[![Star History Chart](https://api.star-history.com/svg?repos=YOLOW92/pagesift&type=Date)](https://star-history.com/#YOLOW92/pagesift&Date)
