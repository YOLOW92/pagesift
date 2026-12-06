//! 抓取引擎：把网络层、礼貌策略、正文提取、PDF 和浏览器渲染串成一次完整的抓取。
//!
//! 流程：robots 模式 → HTTP 抓取（策略层负责冷却、robots、限速）→ 按内容类型分流（PDF / HTML）
//! → `engine: auto` 时正文太少就升级到浏览器渲染 → 组装成 Firecrawl 格式的文档。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use pagesift_api::types::{Document, Metadata, PagesiftMeta, ScrapeOptions};
use pagesift_api::{ApiError, BoxFuture, Engine, ErrorCode};
use pagesift_cdp::{
    AllowListGuard, BlockResources, BrowserPool, NetworkAllowList, PoolConfig, PrivateNetworkGuard,
    RenderOptions, RenderedPage, RequestGuard, SubRequest, Verdict,
};
use pagesift_net::{FetchRequest, Fetcher, FetcherConfig, Url};
use pagesift_policy::{Policy, PolicyConfig, RequestKind, RobotsMode};
use tokio::sync::OnceCell;

tokio::task_local! {
    static ITNA_NETWORK_BUDGET: Arc<pagesift_itna::NetworkBudget>;
    static ITNA_COOKIE_SESSION: Option<Arc<pagesift_net::CookieSession>>;
    static ITNA_EXPECTED_DIRECT: Option<bool>;
    static ITNA_DEFAULT_PROXY: Option<String>;
    /// True only during the ITNA browser fallback attempt triggered after an HTTP barrier.
    static ITNA_RECOVERY: bool;
    /// Optional Action-level host allowlist propagated into HTTP fetches, redirects, and browser requests.
    pub(crate) static ACTION_ALLOWED_HOSTS: Arc<Vec<String>>;
}

pub mod agent;
mod asset_modes;
mod autoschema;
mod cache;
mod cpu;
#[cfg(test)]
pub(crate) use cpu::GLOBAL_BUDGET_TEST_LOCK;
pub(crate) use cpu::cpu_task_keyed;
mod csv_text;
mod egress_route;
mod extract;
mod fast_text;
mod feed;
mod fetch;
mod fetch_non_html;
mod fetch_upgrade;
mod frames;
mod hooked;
mod http_extract;
mod image_file;
mod images;
mod interact;
mod office;
mod output;
mod parse;
mod pdf;
pub mod planner;
mod render;
mod render_stats;
mod scraper;
mod scraper_content;
mod speculate;
pub use autoschema::ActionSecret;
pub use hooked::ScraperBuilder;
pub use interact::InteractLimits;
mod similar;
mod structured;
use cpu::{CONTENT_WORKSPACE, cpu_task};
pub use cpu::{set_cpu_capacity, set_cpu_groups};
use extract::*;
use frames::*;
use http_extract::*;
use office::*;
pub use office::{office_markdown, office_markdown_from};
pub use output::*;
use render::*;

/// F-1.9：HTTP 抓到的正文少于这么多（加权）字符时，`engine: auto` 升级到浏览器渲染。
/// 中日韩文字一个字按 [`CJK_WEIGHT`] 个字符算（信息量和几个拉丁字母相当），见 [`text_weight`]。
pub const AUTO_RENDER_MIN_CHARS: usize = 1200;
/// 已经认出是一篇文章（有发布时间或 `og:type=article`）时，正文到这么多加权字符就不再渲染：
/// 短新闻 HTTP 已经拿全了。AiSeek 的生产数据里，63% 的渲染拿到的文字和 HTTP 一样多，
/// 多半就是这类短文章。
pub const AUTO_RENDER_ARTICLE_MIN_CHARS: usize = 300;
pub const CJK_WEIGHT: usize = 3;

/// 正文的加权长度：空白不算，中日韩文字按 [`CJK_WEIGHT`] 算。
pub fn text_weight(s: &str) -> usize {
    fast_text::text_weight(s)
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32,
        0x3040..=0x30FF   // 平假名、片假名
        | 0x3400..=0x4DBF // CJK 扩展 A
        | 0x4E00..=0x9FFF // CJK 统一汉字
        | 0xAC00..=0xD7AF // 谚文音节
        | 0xF900..=0xFAFF // CJK 兼容汉字
        | 0x20000..=0x2FA1F)
}

/// `engine: auto` 时 HTTP 的结果是否还要用浏览器渲染。
pub fn needs_render(doc: &pagesift_content::Document) -> bool {
    let w = text_weight(&doc.markdown);
    if w >= AUTO_RENDER_MIN_CHARS {
        return false;
    }
    let m = &doc.metadata;
    let article = m.published_time.is_some()
        || m.extra
            .iter()
            .any(|(k, v)| k == "og:type" && v.eq_ignore_ascii_case("article"));
    !(article && w >= AUTO_RENDER_ARTICLE_MIN_CHARS)
}
/// 浏览器渲染出的正文少于这么多字符时，换下一个内核再试（Lightpanda 的脚本支持不全，
/// 单页应用可能渲染不出内容）。最后一个内核的结果照常返回。
pub const RENDER_FALLBACK_MIN_CHARS: usize = 200;

/// 内核链里一个内核的启动检查结果（[`Scraper::probe_engines`]）。
#[derive(Debug, Clone)]
pub struct EngineProbe {
    pub engine: &'static str,
    /// 可执行文件路径或远程地址。
    pub location: String,
    pub result: Result<(), String>,
}

#[derive(Clone, Default)]
pub struct ScraperConfig {
    pub fetcher: FetcherConfig,
    pub policy: PolicyConfig,
    /// Explicitly enable bounded access-barrier recovery.
    pub itna: bool,
    pub browser: PoolConfig,
    /// 抓取结果缓存（`maxAge`、`minAge`、`storeInCache`）；不设时不缓存。
    pub store: Option<pagesift_store::Store>,
    /// `summary`、`json` 格式和 `/v2/extract` 用的 OpenAI 兼容服务。
    pub llm: Option<pagesift_llm::LlmConfig>,
    /// `/v2/search` 用的搜索后端。
    pub search: Option<Arc<dyn pagesift_search::SearchBackend>>,
    /// 命名出口（名字，代理地址）：请求的 `egress` 选其中一个，其余抓取设置和默认出口相同；
    /// 两个及以上时，不指定 `egress` 的请求由出口池选。
    pub egress: Vec<(String, String)>,
    /// 命名出口的类别（没列出的是 `direct`）。代理地址为空的 `direct` 出口与默认出口相同。
    pub egress_classes: std::collections::HashMap<String, pagesift_policy::EgressClass>,
    /// 审计日志：每次抓取一行元数据，可疑结果留 HTML 快照（见 [`crate::audit`]）。
    pub audit: Option<Arc<crate::audit::Audit>>,
    /// 扩展点（`pagesift_hooks`）：代码注册的钩子和 `[[rules]]` 编译出的规则。空时不经过任何钩子。
    pub hooks: pagesift_hooks::Hooks,
    /// `[secrets]`：act 动作里 `{{secret:NAME}}` 在本地替换成的值（不经过模型）。
    pub secrets: std::collections::BTreeMap<String, ActionSecret>,
    /// 扫描页 OCR（`[ocr] enabled`）；不设时扫描页只有说明，并报 `scanned_pages_without_ocr`。
    pub ocr: Option<Arc<dyn pagesift_pdf::PageOcr>>,
    /// `/interact` 保留会话的时长上限（默认 Firecrawl 文档的值）。
    pub interact: InteractLimits,
}

/// 创建 [`Scraper`] 失败：网络层或 LLM 客户端的配置不对。
#[derive(Debug)]
pub enum ScraperError {
    Fetcher(pagesift_net::Error),
    Llm(pagesift_llm::LlmError),
}

impl std::fmt::Display for ScraperError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Fetcher(e) => write!(f, "fetcher configuration: {e}"),
            Self::Llm(e) => write!(f, "LLM configuration: {e}"),
        }
    }
}

impl std::error::Error for ScraperError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Fetcher(e) => Some(e),
            Self::Llm(e) => Some(e),
        }
    }
}

pub struct Scraper {
    policy: Arc<Policy>,
    itna: bool,
    /// Reusable identities, scoped by owner, origin, egress and fingerprint.
    /// A session is never shared between different owners.
    identities: pagesift_policy::identity_pool::IdentityPool,
    store: Option<pagesift_store::Store>,
    llm: Option<pagesift_llm::ChatClient>,
    search: Option<Arc<dyn pagesift_search::SearchBackend>>,
    ocr: Option<Arc<dyn pagesift_pdf::PageOcr>>,
    /// 网络层放开了内网（`allowPrivateNetwork`）时，浏览器的子请求也一样放开。
    browser_private_network: bool,
    /// 浏览器子请求的细粒度内网放行名单（allow_hosts / allow_ips / allow_cidrs）。
    browser_allow: NetworkAllowList,
    /// 按优先级排列的内核（见 [`pagesift_cdp::engine_chain`]）。每个池第一次需要时才创建；
    /// 创建失败时记住结果，不反复尝试。
    browsers: Vec<(PoolConfig, OnceCell<Option<Arc<BrowserPool>>>)>,
    /// 每个内核最近一次启动失败的时间：之后 [`LAUNCH_RETRY`] 内跳过它，不让每个请求都去试一次。
    launch_failed: Vec<std::sync::Mutex<Option<Instant>>>,
    /// 每个内核最近一次启动失败的原因，用来在“浏览器不可用”时告诉调用方真因（root、沙箱等）。
    launch_notes: Vec<std::sync::Mutex<Option<String>>>,
    /// 有内核找到了浏览器、但创建或启动失败（不是"没找到浏览器"）。
    launch_broken: std::sync::atomic::AtomicBool,
    /// 爬取里同时进行的抓取数，等于全局并发。排队的页面只占一个很小的等待 future，
    /// 拿到名额才创建完整的抓取状态机（十几 KB）：同时爬上千个站时，排队的页面不再各占一份。
    /// 上限跟着限速器的全局在途数目标走（USL 控制器，见 `pagesift_policy::RateLimiter`）。
    crawl_slots: pagesift_policy::AdaptiveConcurrencyGate,
    learner: crate::learn::HostLearner,
    /// 要不要开浏览器、渲染结果怎么和 HTTP 结果合并。
    planner: planner::RenderPlanner,
    /// 自动升级的在线耗时分布：预算、导航耐心、早停时机都从这里来。
    render_stats: render_stats::RenderStats,
    audit: Option<Arc<crate::audit::Audit>>,
    hooks: pagesift_hooks::Hooks,
    secrets: std::collections::BTreeMap<String, ActionSecret>,
    /// 多服务器网关：爬取里的页面交给它（工人执行，见 `pagesift` 的 `cluster` 模块）。单主机不设，路径不变。
    pages: std::sync::OnceLock<Arc<dyn crate::PageRunner>>,
    /// `/interact` 的会话表。
    sessions: Arc<interact::Sessions>,
    /// Sync 数据源级单飞执行锁（按 tenant × source_id 隔离，C05）。
    sync_locks: SyncLockMap,
    /// Context 数据源级单飞写入锁与已提交索引内存缓存（1.6 Context）。
    context_locks: SyncLockMap,
    context_cache: crate::context::cache::ContextIndexCache,
    /// Resolve 租户级单飞写入/对账锁（1.7 Resolve）。
    resolve_locks: SyncLockMap,
}

type SyncLockMap = std::sync::Mutex<
    std::collections::HashMap<(Option<String>, String), Arc<tokio::sync::Mutex<()>>>,
>;

/// 文档从哪来：抓一个网址，或解析调用方上传的文件（`/v2/parse`）。
pub(super) enum Source<'a> {
    Url(&'a str, RobotsMode),
    Upload(pagesift_api::types::Upload),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EngineChoice {
    Http,
    Browser,
    Auto,
}

impl Engine for Scraper {
    fn scrape<'a>(
        &'a self,
        url: &'a str,
        opts: &'a ScrapeOptions,
    ) -> BoxFuture<'a, Result<Document, ApiError>> {
        Box::pin(Scraper::scrape(self, url, opts))
    }

    fn parse<'a>(
        &'a self,
        file: pagesift_api::types::Upload,
        opts: &'a ScrapeOptions,
    ) -> BoxFuture<'a, Result<Document, ApiError>> {
        Box::pin(Scraper::parse(self, file, opts))
    }

    fn map<'a>(
        &'a self,
        req: &'a pagesift_api::types::MapRequest,
    ) -> BoxFuture<'a, Result<Vec<pagesift_api::types::MapLink>, ApiError>> {
        Box::pin(Scraper::map(self, req))
    }

    fn crawl<'a>(
        &'a self,
        req: &'a pagesift_api::types::CrawlRequest,
        sink: Arc<dyn pagesift_api::CrawlSink>,
    ) -> BoxFuture<'a, Result<(), ApiError>> {
        Box::pin(Scraper::crawl(self, req, sink))
    }

    fn search<'a>(
        &'a self,
        req: &'a pagesift_api::types::SearchRequest,
    ) -> BoxFuture<'a, Result<serde_json::Value, ApiError>> {
        Box::pin(Scraper::search(self, req))
    }

    fn extract<'a>(
        &'a self,
        req: &'a pagesift_api::types::ExtractRequest,
    ) -> BoxFuture<'a, Result<serde_json::Value, ApiError>> {
        Box::pin(Scraper::extract(self, req))
    }

    fn search_budgeted<'a>(
        &'a self,
        req: &'a pagesift_api::types::SearchRequest,
        budget: Arc<dyn pagesift_api::PageBudget>,
    ) -> BoxFuture<'a, Result<serde_json::Value, ApiError>> {
        Box::pin(async move { self.search_with_budget(req, Some(budget.as_ref())).await })
    }

    fn extract_budgeted<'a>(
        &'a self,
        req: &'a pagesift_api::types::ExtractRequest,
        budget: Arc<dyn pagesift_api::PageBudget>,
    ) -> BoxFuture<'a, Result<serde_json::Value, ApiError>> {
        Box::pin(async move { self.extract_with_budget(req, Some(budget.as_ref())).await })
    }

    fn supports_interact(&self) -> bool {
        self.interact_available()
    }

    /// 动作只在 Chrome 上验证过，和 interact 同一个条件。
    fn supports_actions(&self) -> bool {
        self.interact_available()
    }

    fn actions_unavailable(&self) -> &'static str {
        "actions need Chrome: no Chrome or Chromium was found on this machine (run `pagesift doctor`)"
    }

    fn scrape_session<'a>(
        &'a self,
        url: &'a str,
        opts: &'a ScrapeOptions,
        keep: bool,
        owner: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Document, ApiError>> {
        Box::pin(Scraper::scrape_session(self, url, opts, keep, owner))
    }

    fn observe<'a>(
        &'a self,
        url: &'a str,
        instruction: &'a str,
    ) -> BoxFuture<'a, Result<pagesift_api::types::Observed, ApiError>> {
        Box::pin(async move {
            let (found, used) = Scraper::observe(self, url, instruction).await?;
            let usage = format!("llm_usage: {} calls, {} tokens", used.calls, used.tokens);
            Ok((found, vec![usage]))
        })
    }

    fn find_similar<'a>(
        &'a self,
        url: &'a str,
        selector: &'a str,
        opts: &'a ScrapeOptions,
    ) -> BoxFuture<'a, Result<pagesift_api::types::SimilarData, ApiError>> {
        Box::pin(Scraper::find_similar(self, url, selector, opts))
    }

    fn interact<'a>(
        &'a self,
        id: &'a str,
        req: &'a pagesift_api::types::InteractRequest,
        owner: Option<&'a str>,
    ) -> BoxFuture<'a, Result<pagesift_api::types::InteractResponse, ApiError>> {
        Box::pin(Scraper::interact(self, id, req, owner))
    }

    fn stop_interact<'a>(
        &'a self,
        id: &'a str,
        owner: Option<&'a str>,
    ) -> BoxFuture<'a, Result<pagesift_api::types::InteractStopped, ApiError>> {
        Box::pin(Scraper::stop_interact(self, id, owner))
    }

    fn agent_check(&self, req: &pagesift_api::types::AgentRequest) -> Result<(), ApiError> {
        agent::check(self.llm.is_some(), self.search.is_some(), req)
    }

    fn agent<'a>(
        &'a self,
        req: &'a pagesift_api::types::AgentRequest,
        sink: Arc<dyn pagesift_api::AgentSink>,
    ) -> BoxFuture<'a, pagesift_api::types::AgentOutcome> {
        Box::pin(async move {
            match &self.llm {
                Some(llm) => agent::run(self, llm, self.search.is_some(), req, sink.as_ref()).await,
                None => pagesift_api::types::AgentOutcome {
                    finish_reason: "error".into(),
                    error: Some(pagesift_api::types::AgentFailure::from(
                        &ApiError::unsupported("agent needs an LLM: set [llm] in pagesift.toml"),
                    )),
                    ..Default::default()
                },
            }
        })
    }

    /// 统一准入：批量任务的并发取当前全局在途数目标（限速器的 USL 控制器）。
    fn admitted_concurrency(&self) -> Option<usize> {
        Some(self.concurrency())
    }

    fn sync_source<'a>(
        &'a self,
        source_id: &'a str,
        tenant: Option<&'a str>,
        force_all: bool,
        max_requests: Option<usize>,
    ) -> BoxFuture<'a, Result<pagesift_store::SyncDelta, ApiError>> {
        Box::pin(Scraper::run_sync_tick(
            self,
            source_id,
            crate::sync::SyncRunOptions {
                tenant: tenant.map(str::to_string),
                force_all,
                max_requests_override: max_requests,
                ..Default::default()
            },
        ))
    }

    fn sync_source_budgeted<'a>(
        &'a self,
        source_id: &'a str,
        tenant: Option<&'a str>,
        force_all: bool,
        max_requests: Option<usize>,
        budget: Arc<dyn pagesift_api::PageBudget>,
    ) -> BoxFuture<'a, Result<pagesift_store::SyncDelta, ApiError>> {
        Box::pin(Scraper::run_sync_tick(
            self,
            source_id,
            crate::sync::SyncRunOptions {
                tenant: tenant.map(str::to_string),
                force_all,
                max_requests_override: max_requests,
                page_budget: Some(budget),
                ..Default::default()
            },
        ))
    }

    fn context<'a>(
        &'a self,
        tenant: Option<&'a str>,
        request: serde_json::Value,
    ) -> BoxFuture<'a, Result<serde_json::Value, ApiError>> {
        Box::pin(crate::context::dispatch(self, tenant, request))
    }

    fn context_budgeted<'a>(
        &'a self,
        tenant: Option<&'a str>,
        request: serde_json::Value,
        budget: Arc<dyn pagesift_api::PageBudget>,
    ) -> BoxFuture<'a, Result<serde_json::Value, ApiError>> {
        Box::pin(crate::context::dispatch_with_budget(
            self,
            tenant,
            request,
            Some(budget),
        ))
    }

    fn resolve<'a>(
        &'a self,
        tenant: Option<&'a str>,
        request: serde_json::Value,
    ) -> BoxFuture<'a, Result<serde_json::Value, ApiError>> {
        Box::pin(crate::resolve::dispatch(self, tenant, request))
    }

    fn resolve_budgeted<'a>(
        &'a self,
        tenant: Option<&'a str>,
        request: serde_json::Value,
        budget: Arc<dyn pagesift_api::PageBudget>,
    ) -> BoxFuture<'a, Result<serde_json::Value, ApiError>> {
        Box::pin(crate::resolve::dispatch_with_budget(
            self,
            tenant,
            request,
            Some(budget),
        ))
    }

    fn mesh<'a>(
        &'a self,
        tenant: Option<&'a str>,
        request: serde_json::Value,
    ) -> BoxFuture<'a, Result<serde_json::Value, ApiError>> {
        Box::pin(crate::mesh::dispatch(self, tenant, request))
    }

    fn mesh_budgeted<'a>(
        &'a self,
        tenant: Option<&'a str>,
        request: serde_json::Value,
        budget: Arc<dyn pagesift_api::PageBudget>,
    ) -> BoxFuture<'a, Result<serde_json::Value, ApiError>> {
        Box::pin(crate::mesh::dispatch_with_budget(
            self,
            tenant,
            request,
            Some(budget),
        ))
    }

    fn compute<'a>(
        &'a self,
        tenant: Option<&'a str>,
        request: serde_json::Value,
    ) -> BoxFuture<'a, Result<serde_json::Value, ApiError>> {
        Box::pin(crate::compute::dispatch(self, tenant, request))
    }

    fn runtime<'a>(
        &'a self,
        tenant: Option<&'a str>,
        request: serde_json::Value,
    ) -> BoxFuture<'a, Result<serde_json::Value, ApiError>> {
        Box::pin(crate::runtime::dispatch(self, tenant, request))
    }

    fn runtime_budgeted<'a>(
        &'a self,
        tenant: Option<&'a str>,
        request: serde_json::Value,
        budget: Arc<dyn pagesift_api::PageBudget>,
    ) -> BoxFuture<'a, Result<serde_json::Value, ApiError>> {
        Box::pin(crate::runtime::dispatch_with_budget(
            self,
            tenant,
            request,
            Some(budget),
        ))
    }

    fn store(&self) -> Option<&pagesift_store::Store> {
        self.store_ref()
    }

    fn supported_formats(&self) -> &'static [&'static str] {
        match (self.llm.is_some(), self.store.is_some()) {
            (true, true) => &[
                "markdown",
                "html",
                "rawHtml",
                "links",
                "images",
                "extract",
                "graph",
                "summary",
                "json",
                "changeTracking",
            ],
            (true, false) => &[
                "markdown", "html", "rawHtml", "links", "images", "extract", "graph", "summary",
                "json",
            ],
            (false, true) => &[
                "markdown",
                "html",
                "rawHtml",
                "links",
                "images",
                "extract",
                "graph",
                "changeTracking",
            ],
            (false, false) => &[
                "markdown", "html", "rawHtml", "links", "images", "extract", "graph",
            ],
        }
    }
}

impl Scraper {
    /// Construct an ephemeral lightweight handle sharing the underlying `Arc` subsystems
    /// (`Policy`, `Store`, `ChatClient`, `SearchBackend`, `PageOcr`, `Audit`, `Hooks`, `Sessions`)
    /// for a single `Engine::runtime` dispatch call without creating any `Arc<Scraper>` cycle.
    pub(crate) fn shallow_clone_for_runtime(&self) -> Self {
        let browsers: Vec<(PoolConfig, OnceCell<Option<Arc<BrowserPool>>>)> = self
            .browsers
            .iter()
            .map(|(cfg, cell)| {
                let cloned_cell = match cell.get() {
                    Some(existing) => OnceCell::new_with(Some(existing.clone())),
                    None => OnceCell::new(),
                };
                (cfg.clone(), cloned_cell)
            })
            .collect();
        let launch_failed = (0..browsers.len()).map(|_| Default::default()).collect();
        let launch_notes = (0..browsers.len()).map(|_| Default::default()).collect();
        let pages = std::sync::OnceLock::new();
        if let Some(runner) = self.pages.get() {
            let _ = pages.set(Arc::clone(runner));
        }
        Self {
            policy: Arc::clone(&self.policy),
            itna: self.itna,
            identities: pagesift_policy::identity_pool::IdentityPool::new(
                pagesift_net::SessionConfig::default(),
                64,
                4,
            ),
            store: self.store.clone(),
            llm: self.llm.clone(),
            search: self.search.clone(),
            ocr: self.ocr.clone(),
            browser_private_network: self.browser_private_network,
            browser_allow: self.browser_allow.clone(),
            browsers,
            launch_failed,
            launch_notes,
            launch_broken: std::sync::atomic::AtomicBool::new(
                self.launch_broken
                    .load(std::sync::atomic::Ordering::Relaxed),
            ),
            crawl_slots: pagesift_policy::AdaptiveConcurrencyGate::new(self.concurrency().max(1)),
            learner: crate::learn::HostLearner::default(),
            planner: planner::RenderPlanner::default(),
            render_stats: render_stats::RenderStats::with_cpu_capacity(
                pagesift_net::resources::default_cpu_threads(),
            ),
            audit: self.audit.clone(),
            hooks: self.hooks.clone(),
            secrets: self.secrets.clone(),
            pages,
            sessions: Arc::clone(&self.sessions),
            sync_locks: std::sync::Mutex::new(std::collections::HashMap::new()),
            context_locks: std::sync::Mutex::new(std::collections::HashMap::new()),
            context_cache: crate::context::cache::ContextIndexCache::new(),
            resolve_locks: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }
}

/// 放开内网时浏览器子请求的检查：只限制协议，不查地址。
struct SchemeGuard;

impl RequestGuard for SchemeGuard {
    fn check<'a>(&'a self, req: &'a SubRequest) -> pagesift_cdp::BoxFuture<'a, Verdict> {
        let ok = Url::parse(&req.url)
            .is_ok_and(|u| matches!(u.scheme(), "http" | "https" | "data" | "blob" | "about"));
        Box::pin(async move {
            if ok {
                Verdict::Allow
            } else {
                Verdict::Block("scheme not allowed".into())
            }
        })
    }
}

#[cfg(test)]
mod tests;
