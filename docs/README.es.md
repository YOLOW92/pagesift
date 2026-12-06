<div align="center">

<img src="https://raw.githubusercontent.com/YOLOW92/pagesift/main/docs/assets/logo.png" alt="PageSift Logo" width="180" />

# pagesift 1.8.1

**Motor local-first en Rust para ingesta de web y documentos — lectores nativos YOLOW, gobernanza adaptativa de recursos consciente de cgroup, sincronización Loop persistente, DataGraph verificable, ContextPack bajo presupuesto y resolución viva Resolve.**  
Un único binario autoalojado en Rust con CLI, APIs HTTP compatibles con Firecrawl v1/v2 y Jina Reader, servidor MCP, ABI de C y paquetes nativos para Python y Node.js (CDP local y remoto en Linux, macOS y Windows).

[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](../LICENSE)
[![Commercial license](https://img.shields.io/badge/commercial-license%20available-green.svg)](COMMERCIAL.md)
[![Release](https://img.shields.io/github/v/release/YOLOW92/pagesift?include_prereleases)](https://github.com/YOLOW92/pagesift/releases)
[![crates.io](https://img.shields.io/crates/v/pagesift.svg)](https://crates.io/crates/pagesift)
[![PyPI](https://img.shields.io/pypi/v/pagesift.svg)](https://pypi.org/project/pagesift/)
[![npm](https://img.shields.io/npm/v/@pagesift/node.svg)](https://www.npmjs.com/package/@pagesift/node)
[![PageSift MCP server – quality and maintenance score on Glama](https://glama.ai/mcp/servers/YOLOW92/pagesift/badges/score.svg)](https://glama.ai/mcp/servers/YOLOW92/pagesift)
[![Discord](https://img.shields.io/badge/Discord-join-5865F2?logo=discord&logoColor=white)](https://discord.gg/esA3wMZVvA)

[English](../README.md) · [简体中文](README.zh-CN.md) · [日本語](README.ja.md) · **Español**

</div>

<!-- readme-template: v2 -->
<!-- section: overview -->
## Qué es

`pagesift` transforma páginas web en vivo, archivos locales binarios, archivos comprimidos y fuentes monitorizadas de larga duración en Markdown determinista, JSON validado por esquema, relaciones `DataGraph` con trazabilidad de origen, paquetes `ContextPack` compilados bajo presupuesto de tokens, conclusiones `Resolve` persistentes verificadas incrementalmente y flujos duraderos `Mesh` / `Compute` / `Runtime` dentro de un único proceso Rust acotado en memoria. En un espacio de trabajo de **42 crates** alineado con los seis componentes nativos `yolow*` (`yolow64`, `yolowzstd`, `yolowdoc`, `yolowhtml`, `yolowsyntax`, `yolowpdf`) bajo un único asignador global `SmallCache`, gobernanza unificada `ExecutionBudget` / `MemoryPressure` / `Admission` (con límite de hilos por `CPUQuota` de cgroup), programación heterogénea `--mode standalone|server` (`NodeCapabilities` + Docker Swarm), límites de seguridad `#![forbid(unsafe_code)]` + `#![deny(unsafe_op_in_unsafe_fn)]` y los motores `pagesift-mesh` (con `MeshTransport` HTTP remoto), `pagesift-compute` y `pagesift-runtime` (con `ScraperStepExecutor`) integrados en todas las interfaces (`ns=15` `m`/`k`/`w`), opera en proceso sin trabajadores Python, JVM ni Node; navegadores CDP locales o remotos (incluida la gestión mediante Win32 Job Object en Windows), OCR en GPU NVIDIA y tu propio endpoint LLM se conectan solo bajo demanda.

Alternativa o complemento para: **Firecrawl** (API v1/v2 autoalojada), **Jina Reader** (`/r/` y `/s/`), **Crawl4AI**, **trafilatura**, **Readability**, **pymupdf4llm**, **Docling**, **Kreuzberg** y **xberg**.

<!-- section: sponsors -->
## Patrocinadores

<a href="https://proxy-seller.com/?partner=9CCCBD6151334AC0"><img src="https://raw.githubusercontent.com/YOLOW92/pagesift/main/docs/assets/sponsor-proxyseller.jpg" alt="Proxy-Seller: residential and ISP proxies, promo code PAGESIFT" width="720" /></a>

> Enlace de afiliado: el proyecto puede recibir una comisión por las compras.

[**Proxy-Seller**](https://proxy-seller.com/?partner=9CCCBD6151334AC0) patrocina pagesift: IP de proxy residenciales, ISP y de centro de datos (IPv4/IPv6), más de 220 ubicaciones, soporte 24/7. Use el código `PAGESIFT` para un 15 % de descuento en proxies ISP / IPv4 / residenciales.

<a href="https://byteful.com/?utm_source=github&amp;utm_medium=github-sponsor&amp;utm_campaign=pagesift_github_sponsorship"><img src="https://raw.githubusercontent.com/YOLOW92/pagesift/main/docs/assets/sponsor-byteful.png" alt="Byteful: ethical residential, mobile, ISP and datacenter proxies, promo code PAGESIFT10" width="720" /></a>

[**Byteful**](https://byteful.com/?utm_source=github&utm_medium=github-sponsor&utm_campaign=pagesift_github_sponsorship) ofrece proxies éticos residenciales, móviles, ISP y de centro de datos, además de herramientas de scraping y automatización con IA. Use el código `PAGESIFT10`: 10 % de descuento en proxies residenciales.

<!-- section: facts -->
## De un vistazo

- **Capas en ejecución:** Superficies de entrada (`CLI`/`HTTP`/`MCP`/FFI/Python/Node.js) → red protegida contra SSRF y captura adaptativa (`HTTP`/JSON incrustado/CDP local o remoto) → lectores nativos `yolow*` → `Loop`, `DataGraph`, `Context` Track 2, `Resolve` y `Mesh` / `Compute` / `Runtime` completos (`ns=15` `m`/`k`/`w`, `MeshTransport` HTTP, `ScraperStepExecutor`) → gobernanza unificada `ExecutionBudget` / `MemoryPressure` / `Admission` y cgroup (`pagesift-flow`)
- **Entradas:** URLs, HTML, PDF (capa de texto + PP-OCRv6 / fórmulas opcionales), imágenes subidas (OCR activo), Office y OpenDocument, RTF/WordPerfect/HWP, libros electrónicos, correo, archivos (`zip`, `tar`, `7z`), SQLite/CSV, 373 lenguajes de código y archivos WARC ([matriz de formatos](parse-api.md))
- **Salidas:** Markdown, HTML, HTML sin procesar, enlaces, imágenes/adjuntos, fragmentos RAG, JSON con esquema, `DataGraph` (`graph.jsonl`, citas, ciclos de vida de claims, conflictos, `fact_clusters`, `?asOf=`), `ContextPack` (`KnowledgeUnit`, `ContextDelta`, `provenanceManifest`), `Resolve` (`ConclusionRecord`, `CounterSearchAudit`, `ResolveEvent`), registros `Mesh`/`Compute`/`Runtime` y avisos estructurados en capturas parciales
- **Interfaces:** CLI · API HTTP Firecrawl v1/v2 (`/v2/mesh`, `/v2/compute`, `/v2/runtime`) · Jina Reader (`/r/`, `/s/`) · MCP (stdio / HTTP) · Python · Node.js / TypeScript (`browserRemote` / `browserExecutable` / `browserEngine`) · crate Rust (`pagesift` + `pagesift-mesh` / `pagesift-compute` / `pagesift-runtime`) · ABI de C (Go, Java, Kotlin, C#, Ruby, PHP, Lua, Perl, Dart, Swift, Zig) · LangChain y LlamaIndex
- **Plataformas y despliegue:** Binario único (`serve --mode standalone|server --role standalone|all|gateway|worker|standby`), telemetría de memoria Linux/macOS + planificación heterogénea `NodeCapabilities` (protección edge `<1 GiB`, margen RAM 70 %) y [pila Docker Swarm](../docker/docker-stack.yml); binarios precompilados CLI y ABI C para Linux `x86_64`/`aarch64` (glibc ≥ 2.28) y macOS `arm64`; `@pagesift/node` precompilado para Linux `x86_64`/`aarch64` (glibc), Linux `x86_64` musl, macOS `arm64` y Windows `x86_64` MSVC; CLI para Windows `x86_64` y Linux `musl` compilado desde fuente (`cargo install pagesift --locked`, con navegador local vía Win32 Job Object y CDP remoto `ws://` integrados en `pagesift-cdp`); Docker `ghcr.io/yolow92/pagesift:1.8.1` (`88,66 MiB` comprimido / `341 MB` descomprimido, [guía de despliegue](../docker/README.md))
- **Índice y versión:** Índice legible por máquina [llms.txt](../llms.txt) · Apache-2.0 o [soporte comercial](COMMERCIAL.md) · **1.8.1** ([notas de versión](releases/1.8.1.md))

<!-- section: install -->
## Instalación y comienzo rápido

| Interfaz | Instalación | Primera llamada |
|---|---|---|
| CLI | `cargo install pagesift --locked` | `pagesift scrape https://example.com` |
| Python | `pip install pagesift` | `pagesift.scrape("https://example.com").markdown` |
| Node.js | `npm install @pagesift/node` | `(await new Scraper().scrape("https://example.com")).markdown` |
| Servidor | `docker run -p 3002:3002 ghcr.io/yolow92/pagesift:1.8.1` | `curl localhost:3002/r/https://example.com` |
| MCP | — | `claude mcp add pagesift -- pagesift mcp` |

<details>
<summary>Ejemplos rápidos: CLI, Python, Node.js, HTTP API y MCP</summary>

**CLI**

```bash
pagesift scrape https://example.com                          # Markdown limpio a stdout
pagesift scrape --graph https://example.com                  # Markdown + procedencia y claims DataGraph
pagesift scrape report.pdf                                   # Archivo local PDF, Office, libro, correo, archivo, código o WARC
pagesift --ocr scrape scan.pdf                               # OCR sobre páginas escaneadas o imágenes subidas
pagesift crawl https://docs.rs --limit 500 --out ./data/     # Rastrear sitio a disco (--graph genera graph.jsonl)
pagesift graph inspect ./data/graph.jsonl                    # Inspeccionar citas, linaje, claims y conflictos
pagesift sync init --id docs --seed https://example.com      # Inicializar y sincronizar fuente persistente Loop
pagesift context pack --file report.pdf "rate limits"        # Compilar ContextPack acotado en tokens con citas
pagesift resolve check --store ./data/store --source-id docs --answer "Plan Pro costs $99/yr." # Verificar y persistir conclusión
pagesift extract --schema schema.json https://example.com    # JSON con esquema y reparación de selectores CSS
pagesift doctor                                              # Comprobar navegadores locales, GPU y modelos
```

**Python y Node.js**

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
  // Conectar a un endpoint CDP remoto (o usar browserExecutable + browserEngine)
  browserRemote: 'ws://127.0.0.1:9222',
  browserEngine: 'chrome',
})
const page = await scraper.scrape('https://example.com', { formats: ['markdown', 'links'] })
const pack = await scraper.context({ action: 'pack', sourceIds: ['docs'], query: 'rate limits', budgetTokens: 1024 })
const verdict = await scraper.resolve({ action: 'check', sourceIds: ['docs'], answer: 'Plan Pro costs $99/yr.' })
console.log(page.markdown, pack.pack, verdict.conclusion?.state)
```

**Servidor HTTP (`Firecrawl v1/v2`, `Jina Reader`, `/v2/sources`, `/v2/graph`, `/v2/context`, `/v2/resolve`, `/v2/mesh`, `/v2/compute`, `/v2/runtime`) y MCP**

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

pagesift mcp                                                 # stdio para un agente
pagesift mcp http --port 3003                                # servicio MCP HTTP local compartido
```

</details>

Herramientas MCP disponibles: `pagesift_scrape`, `pagesift_batch_scrape`, `pagesift_crawl`, `pagesift_poll_job`, `pagesift_cancel_job`, `pagesift_map`, `pagesift_interact`, `pagesift_interact_stop`, `pagesift_sync`, `pagesift_graph_query`, `pagesift_context`, `pagesift_resolve`, `pagesift_mesh`, `pagesift_compute`, `pagesift_runtime` y, con modelo configurado, `pagesift_agent` y `pagesift_agent_status`. Consulta [servicio MCP compartido](mcp-service.md), [referencia de Context](context.md) y [referencia de Resolve](resolve.md).

<!-- section: capabilities -->
## Capacidades

Organizadas por plano arquitectónico mostrando las capacidades implementadas y su documentación:

| Plano | Capacidades implementadas | Referencia |
|---|---|---|
| **Interfaces y compatibilidad** | CLI autoalojada (`mesh`/`compute`/`runtime` incluidos), API HTTP Firecrawl v1/v2 (`/v2/scrape`, `/v2/crawl`, `/v2/parse`, `/v2/monitor`, `/v2/sources`, `/v2/graph`, `/v2/context`, `/v2/resolve`, `/v2/mesh`, `/v2/compute`, `/v2/runtime`, `/v2/agent`, `/interact`), Jina Reader (`/r/`, `/s/`), MCP (stdio/HTTP), Python, Node.js/TS (`browserRemote`, `browserExecutable`, `browserEngine`), biblioteca Rust y ABI de C | [parse-api.md](parse-api.md) · [context.md](context.md) · [resolve.md](resolve.md) · [mcp-service.md](mcp-service.md) |
| **Captura y seguridad** | HTTP condicional (`ETag`/`Last-Modified`), protección SSRF y DNS rebinding, `robots.txt` y límites por host, concesiones de identidad, síntesis de JSON incrustado, CDP local o remoto (`Lightpanda`/`moli`/Chrome/Chromium/Edge, limpieza de árbol de procesos vía Win32 Job Object en Windows) + sesiones `/interact` y recuperación opcional `[itna]` ante barreras | [interact.md](interact.md) · [http-sessions.md](http-sessions.md) · [bot.md](bot.md) |
| **Lectores nativos y OCR** | Lectores en Rust puro alineados en los seis componentes YOLOW (`yolowhtml` + `yolowhtml-dom 0.2.0`, `yolowpdf` + `yolowpdf-ocr/gpu/infer 0.3.0`, `yolowdoc 0.2.1`, `yolowsyntax 0.2.1`, `yolowzstd 0.3.1`, `yolow64 0.5.2`) para web, Office/ODF, libros electrónicos, correo, archivos anidados, SQLite/CSV, 373 lenguajes de código (segmentación AST en 32+ lenguajes), WARC y PP-OCRv6 + PP-FormulaNet en CPU/GPU | [parse-api.md](parse-api.md) |
| **Gobernanza y seguridad de memoria** | Asignador global único `SmallCache` (`pagesift-sys`, `65/65` invariantes `// SAFETY:`); `ExecutionBudget` unificado, límite de hilos por `CPUQuota` cgroup v1/v2 (`NLWP <= 9` bajo `CPUQuota=200%`), `MemoryPressure` de 4 niveles (PSI + `RestTracker` BOCPD/Welford) y permisos `Admission`; en 42 crates: `17` crates `#![forbid(unsafe_code)]` (14 base incl. `pagesift-rustls` + `pagesift-mesh`, `pagesift-compute`, `pagesift-runtime`), `16` crates `#![deny(unsafe_code)]` + `#![deny(unsafe_op_in_unsafe_fn)]` con módulos SIMD/búfer auditados, más `pagesift-cdp` (`17` crates con `#![deny(unsafe_op_in_unsafe_fn)]`) | [architecture.md](architecture.md) |
| **Extracción y agentes** | Markdown de contenido principal con tablas (`<caption>` y `hidden="until-found"`)/código/fórmulas, filtro RAG `queryFilter` y segmentación, extracción por esquema con reparación automática de selectores CSS e investigación `/v2/agent` verificada contra la evidencia archivada | [structured-extract.md](structured-extract.md) · [agent-api.md](agent-api.md) |
| **Loop continuo y monitores** | Fuentes persistentes `pagesift sync` / `/v2/sources` con detección periódica sin aliasing, detección de puntos de cambio y ráfagas BOCPD + Shiryaev-Roberts con hidratación `SyncAuxState`, contracción jerárquica Gamma-Poisson y reparto de Lagrange, propagación en Hubs, costes por modalidad y precio sombra de pestañas, sondas `DirectBrowser`, olvido bayesiano, transferencia aislada por inquilino, censura de fiabilidad y webhooks `/v2/monitor` | [monitor.md](monitor.md) · [incremental-collection.md](incremental-collection.md) |
| **DataGraph y procedencia** | Grafo de evidencias entre páginas y fuentes (`graph.jsonl`, `graph_summary.json`, `/v2/graph/claims`, `/history`, `/conflicts`, `?asOf=`): citas persistidas, redirecciones/canónicas/adjuntos, desambiguación contextual de divisas y unidades, raíces independientes `OriginRelation` y `fact_clusters`, y estados de claims (`Active`, `Superseded`, `Withdrawn`, `Unverified`, `EvidenceDegraded`) | [architecture.md](architecture.md) |
| **Context y compilación** | Identidad estable `KnowledgeUnit` y linaje con ambigüedad explícita (`boundedUot`/`greedyDice`/`exactAnchorOnly`, `unit_cross_doc`, sketching MinHash SIMD), `ContextDelta` atómico y checkpoints idempotentes, `hybrid_retrieval` en dos saltos + `Search` léxico/simbólico/bitemporal (`asOf`+`effectiveAt`), `ContextPack` bajo presupuesto y `MustKeep` (`pack_adapt`/`submodularClosure`/`boundedDpp`/`edgeSalience`) con `field_verify` y `provenanceManifest`, y `Action` guiado por VOI (`action_eval`, `feedback`) con calibración `Learn` | [context.md](context.md) |
| **Resolve y verificación viva** | Grafo persistente `ConclusionRecord` en `ns::RESOLVE` inmune a GC, descomposición de claims preservando contexto, `Check` determinista en siete capas (`scope_rules`, `numeric_chain` multipaso, entidad, bitemporalidad, divisas/periodo/unidades, polaridad/calificadores, conservadurismo causal, colapso de espejos `originRoot` + `origin_export`, falsificación comparativa y fe de erratas), sondas `Counter` con `absence_is_not_proof`, adquisición acotada `Gap` + `BudgetedOcr` `ocr_verify`, juez opcional `HybridAssisted`, reconciliación `Live` guiada por VOI y calibración `Learn` solo con `HardEvidence` | [resolve.md](resolve.md) |
| **Clúster adaptativo y Swarm** | Modo explícito `--mode standalone\|server` (`PAGESIFT_MODE`) que separa el modo mononodo del planificador heterogéneo `pagesift-cluster` con telemetría Linux/macOS + `NodeCapabilities` (`PSNC\x01`) + `TaskResourceNeed` (protección edge `<1 GiB`, margen RAM 70 %, traspaso consciente de capacidades), junto con `docker/docker-stack.yml` Docker Swarm | [docker/README.md](../docker/README.md) · [architecture.md](architecture.md) |
| **Mesh / Compute / Runtime** | Motores `#![forbid(unsafe_code)]` persistidos en `pagesift-store` `ns=15` (`m`/`k`/`w`) conectados en HTTP (`/v2/mesh`, `/v2/compute`, `/v2/runtime`), CLI, MCP, ABI C, Python y Node.js: `pagesift-mesh` (`Link` + `MeshTransport` HTTP remoto protegido contra SSRF, `Match`, `Bundle`, `Memory`, `Events`, `Team`, `Trust`, `Learn`), `pagesift-compute` (`Calc`, `Align` de 8 puntos, `Update` DAG, `Scenario` aislado, `Recipe`, `Run`) y `pagesift-runtime` (`Task`, `Compile`, `ControlPlaneFence` `Route`, CAS `Live` + recuperación `SIGKILL`, `Compose` y `ScraperStepExecutor`) | [architecture.md](architecture.md) · [Notas 1.8.1](releases/1.8.1.md) |

<!-- section: performance -->
## Resumen de rendimiento

Las métricas detalladas, condiciones de hardware, advertencias de metodología y tablas frente a otras herramientas se mantienen aparte en [benchmarks.md](benchmarks.md):

- **Latencia (bases registradas 1.4 / 1.6.0 / 1.8.1, 1 trabajador, solo CPU, más bajo es mejor):** PDF → Markdown `2,5–2,58 ms/página` (1.269 páginas); HTML → Markdown `0,23–0,24 ms/página` (600 documentos); Content `perf_gate` mediana `1,90 ms` (`blog 100KB`) / `7,50 ms` (`wiki 250KB`); `Check` determinista de Resolve `p50 129 µs` / `p99 211 µs` (`400` comprobaciones) y reconciliación incremental `Live` `6.312 µs` frente a `35.285 µs` en recomprobación completa (`5,59x` de aceleración sobre `60` conclusiones persistidas); contenedor `--release` MCR HTTP `p50`: `/healthz` `0,39 ms`, `/v2/compute` `1,18 ms`, `/v2/mesh` `5,76 ms`, `/v2/runtime` `6,42 ms` (arranque en frío `19 ms`).
- **Rendimiento, fidelidad y huella (bases registradas 1.4 / 1.6.0 / 1.8.1):** Office en proceso `81,9–210,0 archivos/s` (más alto es mejor); HTML → Markdown F1 medio `1,000`; WCXB F1 `0,866`; recuperación RAG `0,929` (más alto es mejor); Context `Search + Pack` `2.557,2–23.255,9 QPS` en `1–16` hilos (`3,48x` de aceleración incremental, `33,0–47,72 MiB` RSS); Resolve `Check` `7.506,9 QPS` (`33,85 MiB` RSS, falso soporte `0,0` y precisión/exhaustividad `1,0` en `64` trampas adversariales; mayor QPS/precisión/exhaustividad y menor falso soporte/RSS es mejor); imagen Docker `88,66 MiB` comprimida / `341 MB` descomprimida (`26,06 MiB` RSS en reposo, más bajo es mejor).
- **Informes completos y evaluaciones:** [benchmarks.md](benchmarks.md) · [Informe completo de benchmarks](../benchmarks/history/1.4/results/final/new/report.md) · [Notas de la versión 1.8.1](releases/1.8.1.md) · [1.8.0](releases/1.8.0.md) · [Evaluación 1.7.0 Resolve](releases/1.7.0.md) · [Evaluación 1.6.0 Context y Loop](releases/1.6.0.md)

<!-- section: architecture -->
## Arquitectura y flujos principales

El núcleo se ejecuta como un binario Rust compilado sin intérpretes externos detrás del análisis, el almacenamiento ni la planificación. CPU, paralelismo externo YOLOW, OCR en GPU, memoria y pestañas comparten una ruta única de admisión ajustada al límite cgroup (`ExecutionBudget` y `MemoryPressure`), y los umbrales internos solo se adaptan tras superar significación estadística (`δ = 0,05`).

### Arquitectura por capas y pipeline YOLOW

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/arch-pipeline-dark.svg" />
  <img src="assets/arch-pipeline-light.svg" alt="Arquitectura por capas de PageSift y pipeline de seis componentes YOLOW" width="860" />
</picture>

*Diagrama de arquitectura: [SVG claro](assets/arch-pipeline-light.svg) · [SVG oscuro](assets/arch-pipeline-dark.svg)*

### Gobernanza adaptativa unificada y seguridad de memoria

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/runtime-governance-dark.svg" />
  <img src="assets/runtime-governance-light.svg" alt="ExecutionBudget, MemoryPressure, Admission y modelo de seguridad unsafe por capas" width="860" />
</picture>

*Diagrama de gobernanza: [SVG claro](assets/runtime-governance-light.svg) · [SVG oscuro](assets/runtime-governance-dark.svg)*

### Roles de clúster y topología CDP por plataforma

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/deploy-topology-dark.svg" />
  <img src="assets/deploy-topology-light.svg" alt="Roles de clúster, CDP local/remoto y matriz de plataformas de PageSift" width="860" />
</picture>

*Diagrama de topología: [SVG claro](assets/deploy-topology-light.svg) · [SVG oscuro](assets/deploy-topology-dark.svg)*

### Bucle cerrado de sincronización continua (`Observe → Learn → Decide → Execute → Verify`)

Las fuentes persistentes registradas mediante `pagesift sync` o `/v2/sources` ejecutan en cada tick un bucle cerrado que protege los claims verificados ante capturas inciertas y sincroniza incrementalmente `ContextStore` y `ResolveStore` cuando están activos:

```mermaid
flowchart LR
    Obs["Observar<br/>Periodicidad · Ráfagas · Presupuesto"]
    Dec["Decidir<br/>304 · HTTP · CDP"]
    Exe["Ejecutar<br/>Captura · Filtrado"]
    Ver["Verificar y guardar<br/>Claims · Context · Resolve"]

    Obs --> Dec --> Exe --> Ver --> Obs
```

### Bucle del agente verificado `/v2/agent`

```mermaid
flowchart LR
    subgraph Agent["Bucle /v2/agent"]
        Q["Consulta + Esquema"] --> M["Tu modelo"]
        M --> T["Scrape / Search<br/>Con políticas"]
        T --> Ev["Evidencia"]
        Ev --> Check{"Listo?"}
        Check -->|seguir| M
        Check -->|sí| Verify["Salida verificada"]
    end
```

### Mapa de crates del espacio de trabajo

| Capa | Crates |
|---|---|
| **Superficies de entrada y FFI** | `pagesift` (CLI y biblioteca), `pagesift-api` (servidor HTTP y esquemas), `pagesift-mcp` (MCP stdio/HTTP), `pagesift-py`, `pagesift-node`, `pagesift-ffi` (ABI C) |
| **Orquestación, estrategia y grafo** | `pagesift-engine`, `pagesift-plan`, `pagesift-hooks`, `pagesift-llm`, `pagesift-search`, `pagesift-graph` |
| **Red, políticas y navegador** | `pagesift-net`, `pagesift-policy`, `pagesift-rustls`, `pagesift-cdp` (Unix + Win32 Job Object + CDP remoto), `pagesift-media`, `pagesift-itna` |
| **Extracción web y frontera** | `pagesift-html` (`yolowhtml-dom`), `pagesift-content` (`yolowhtml`), `pagesift-extract`, `pagesift-diff`, `pagesift-frontier` |
| **Lectores nativos y OCR** | `pagesift-pdf` (`yolowpdf`), `pagesift-office` (`yolowdoc`), `pagesift-syntax` (`yolowsyntax`), `pagesift-ocr` (`yolowpdf-ocr`), `pagesift-infer` (`yolowpdf-infer`), `pagesift-gpu` (`yolowpdf-gpu`) |
| **Ejecución, estadística y persistencia** | `pagesift-flow` (trabajadores NUMA, permisos `Admission` y cgroup), `pagesift-stat`, `pagesift-base64` (`yolow64`), `pagesift-compress` (`yolowzstd`), `pagesift-sys` (`SmallCache`), `pagesift-store` (`ns=14` + `ns=15` `r`/`m`/`k`/`w`), `pagesift-sink`, `pagesift-cluster` (`--mode standalone\|server`, `NodeCapabilities` HRW) |
| **Mesh/Compute/Runtime y pruebas** | `pagesift-mesh`, `pagesift-compute`, `pagesift-runtime` (`#![forbid(unsafe_code)]`, integrados de extremo a extremo vía `pagesift-engine`, HTTP, CLI, MCP, ABI C, Python y Node.js), `pagesift-testkit`, `pagesift-fuzz` |

Consulta la [referencia completa de arquitectura](architecture.md) para dimensionamiento por cgroup, ajuste estadístico (`δ = 0,05` USL/supervivencia/Thompson), puntos de control incrementales y publicación verificada de archivos multimedia.

<!-- section: choose -->
## Cuándo usarlo y cuándo no

**Encaja bien**

- Alimentar agentes, índices RAG o flujos analíticos desde web, PDF, Office, archivos o código fuente sin procesos externos y con presupuestos de recursos acotados por cgroup
- Compilar paquetes `ContextPack` acotados en tokens con citas verificables que conserven cabeceras de tabla, condiciones negativas, unidades, validez temporal y conflictos entre fuentes
- Auditar respuestas de LLM y afirmaciones factuales en grafos persistentes `ConclusionRecord` con verificación determinista en siete capas, búsqueda activa de contraejemplos y revalidación incremental `Live` ante cambios en las fuentes
- Autoalojar servicios compatibles con Firecrawl o Jina Reader, MCP compartido y pipelines Node.js/CLI con navegador CDP local o remoto `ws://` en Linux, macOS y Windows
- Sincronización continua de fuentes cambiantes donde importan la detección de ráfagas, los costes de navegador, la procedencia y la detección de conflictos

**Elige otra cosa cuando**

- **Necesitas una nube gestionada.** `pagesift` es software autoalojado.
- **Necesitas resolución automática de CAPTCHA.** Los desafíos interactivos se clasifican y quedan pendientes de resolución humana (`[itna]` es opcional y no evita CAPTCHAs).
- **Trabajas con URLs de imágenes o sin OCR.** Las imágenes locales/subidas requieren `--ocr` (`[ocr] enabled = true`); las URLs de imagen o subidas sin OCR devuelven `UNSUPPORTED_OPTION`.

<!-- section: license -->
## Licencia

[Apache-2.0](../LICENSE). Para soporte empresarial, SLAs personalizados o asistencia dedicada de despliegue, consulta la [licencia y soporte comercial](COMMERCIAL.md) o escribe a `licensing@pagesift.dev`.

<!-- section: changelog -->
## Novedades de 1.8.1

PageSift 1.8.1 completa la integración en todas las interfaces de **1.8 Mesh**, **1.9 Compute** y **2.0 Runtime** en HTTP (`/v2/mesh`, `/v2/compute`, `/v2/runtime` y subrutas con pasarela de clúster), CLI (`pagesift mesh`/`compute`/`runtime`), MCP (`pagesift_mesh`/`pagesift_compute`/`pagesift_runtime`), ABI C, Python y Node.js; añade `MeshTransport` HTTP remoto protegido contra SSRF y el ejecutor `ScraperStepExecutor` con pruebas de recuperación ante `SIGKILL`; profundiza **1.6 Context** Track 2 (`unit_cross_doc`, `hybrid_retrieval`, `pack_adapt`, `field_verify`, `action_eval`, `feedback`) y **1.7 Resolve** (`scope_rules`, `numeric_chain`, `origin_export`, `voi_schedule`, `BudgetedOcr` `ocr_verify` y corrección de tokenización de divisas/unidades); corrige telemetría de memoria en macOS (`sysctl` + Mach `host_statistics64`), admisión con RAM desconocida y traspasos conscientes de capacidades en clúster, separación de presupuesto GPU explícito vs entorno, mínimo `BODY_CAP` de `64 KiB` y delegación `CPUQuota` en cgroups anidados; y registra la imagen Docker (`88,66 MiB` comprimida / `341 MB` descomprimida) y los benchmarks medidos de `1.8.1`.

[Notas de la versión](releases/1.8.1.md) · [1.8.0](releases/1.8.0.md) · [1.7.0](releases/1.7.0.md) · [1.6.3](releases/1.6.3.md) · [1.6.2](releases/1.6.2.md) · [1.6.1](releases/1.6.1.md) · [1.6.0](releases/1.6.0.md) · [1.5.6](releases/1.5.6.md) · [todas las versiones](releases/) · [CHANGELOG](CHANGELOG.md)

---

## Comunidad

Preguntas o comentarios: [Discord](https://discord.gg/esA3wMZVvA) · [Issues](https://github.com/YOLOW92/pagesift/issues) · [Discussions](https://github.com/YOLOW92/pagesift/discussions)

## Cita

```bibtex
@software{pagesift2026,
  title  = {PageSift: Rust Web and Document Extraction Engine for AI Pipelines},
  author = {YOLOW92},
  year   = {2026},
  url    = {https://github.com/YOLOW92/pagesift},
  note   = {Version 1.8.1}
}
```

## Historial de estrellas

[![Star History Chart](https://api.star-history.com/svg?repos=YOLOW92/pagesift&type=Date)](https://star-history.com/#YOLOW92/pagesift&Date)
