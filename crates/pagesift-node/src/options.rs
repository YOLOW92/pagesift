//! JS 选项，转换成 pagesift 的 [`api::types::ScrapeOptions`] 和 [`pagesift_content::Options`]。

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use napi_derive::napi;
use pagesift::api::types::{self as api, Format, PdfParser};
use pagesift::api::{ApiError, ErrorCode};
use pagesift_cdp::{BrowserSource, Cidr, EngineKind};

use crate::error::Fallible;

/// `Scraper` 的构造参数。
#[napi(object, object_from_js = false)]
#[derive(Default, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ScraperConfig {
    /// 请求头里的 User-Agent。
    pub user_agent: Option<String>,
    /// 允许抓取内网、回环地址（默认拒绝，防 SSRF；只作用于 HTTP 抓取）。
    pub allow_private_network: Option<bool>,
    /// 单独放行的 CIDR 网段（如 10.0.0.0/8, 198.18.0.0/15）。
    pub allow_cidrs: Option<Vec<String>>,
    /// 出口代理（http://, https://, socks5://）。
    pub proxy: Option<String>,
    /// 同一主机两次请求之间的最小间隔，毫秒，默认 1000；robots.txt 的 Crawl-delay 优先。
    pub request_interval_ms: Option<u32>,
    /// 同一主机同时进行的请求数，默认 2。
    pub per_host_concurrency: Option<u32>,
    /// 浏览器渲染时最多启动的浏览器进程数。
    pub max_browsers: Option<u32>,
    /// 浏览器可执行文件路径（Chrome、Chromium、Edge、Lightpanda 或 moli）；与 `browserRemote` 互斥。
    pub browser_executable: Option<String>,
    /// 连接已经在运行的远程浏览器 CDP 端点（`ws://…` 或 `http://host:port`）；与 `browserExecutable` 互斥。
    pub browser_remote: Option<String>,
    /// 浏览器内核种类：`chrome`、`chromium`、`edge`、`lightpanda` 或 `moli`（不区分大小写；不写时按可执行文件名推断）。
    #[napi(ts_type = "'chrome' | 'chromium' | 'edge' | 'lightpanda' | 'moli'")]
    pub browser_engine: Option<String>,
    /// 存储目录。给了才有页面缓存和选择器记忆（`extractSchema` 的自动重定位要它）；
    /// 一个目录同时只能被一个进程打开。
    pub store_path: Option<String>,
    /// 扫描页走 OCR（默认关）。第一张扫描图来时才下载模型。
    pub ocr: Option<bool>,
    /// OCR 质量：`auto`（默认）、`fast` 或 `accurate`。
    #[napi(ts_type = "'auto' | 'fast' | 'accurate'")]
    pub ocr_quality: Option<String>,
    /// 也识别行间公式，输出 `$$…$$`；要多下载 860 MB 模型。
    pub ocr_formulas: Option<bool>,
    /// 模型目录，默认在缓存目录下。
    pub models_dir: Option<String>,
    /// `auto`（默认）、`off`、`cuda` 或 `cuda:N`。文字模型用 GPU，版面和公式模型留在 CPU。
    pub gpu: Option<String>,
}

impl ScraperConfig {
    pub fn into_core(self) -> Fallible<pagesift::ScraperConfig> {
        let (core, _) = self.into_core_with_preflight()?;
        Ok(core)
    }

    pub fn into_core_with_preflight(self) -> Fallible<(pagesift::ScraperConfig, Option<ApiError>)> {
        let mut c = pagesift::ScraperConfig::default();
        let mut cdp_cidrs = Vec::new();
        if let Some(dir) = &self.store_path {
            let store = pagesift::store::Store::open_dir(std::path::Path::new(dir))
                .map_err(|e| ApiError::invalid(format!("opening the store in {dir}: {e}")))?;
            c.store = Some(store);
        }
        if let Some(ua) = self.user_agent {
            c.fetcher.user_agent = ua;
        }
        if let Some(allow) = self.allow_private_network {
            c.fetcher.ssrf.allow_private_network = allow;
        }
        if let Some(p) = self.proxy {
            c.fetcher.proxy = Some(p);
        }
        if let Some(cidrs) = self.allow_cidrs {
            for cidr in cidrs {
                if let Some(parsed) = parse_cdp_cidr(&cidr) {
                    cdp_cidrs.push(parsed);
                }
                if let Ok(parsed) = cidr.parse() {
                    c.fetcher.ssrf.allow_cidrs.push(parsed);
                }
            }
        }
        if let Some(ms) = self.request_interval_ms {
            c.policy.rate.default_interval = Duration::from_millis(ms.into());
        }
        if let Some(n) = self.per_host_concurrency {
            c.policy.rate.per_host_concurrency = n.max(1) as usize;
        }
        if let Some(n) = self.max_browsers {
            c.browser.max_browsers = n.max(1) as usize;
        }
        let mut browser_preflight_err = None;
        c.browser.source = match (self.browser_executable, self.browser_remote) {
            (Some(_), Some(_)) => {
                return Err(ApiError::invalid(
                    "pass either browserExecutable or browserRemote, not both",
                ));
            }
            (Some(path), None) => {
                if path.trim().is_empty() {
                    return Err(ApiError::invalid("browserExecutable must not be empty"));
                }
                if pagesift_cdp::check_executable(std::path::Path::new(&path)).is_err() {
                    browser_preflight_err = Some(ApiError::invalid(format!(
                        "invalid browserExecutable {path:?}: executable does not exist or is not executable"
                    )));
                }
                BrowserSource::Executable(PathBuf::from(path))
            }
            (None, Some(remote)) => {
                let trimmed = remote.trim();
                if trimmed.is_empty() {
                    return Err(ApiError::invalid("browserRemote must not be empty"));
                }
                let parsed = url::Url::parse(trimmed).map_err(|e| {
                    ApiError::invalid(format!("invalid browserRemote URL {trimmed:?}: {e}"))
                })?;
                if !matches!(parsed.scheme(), "ws" | "http") || parsed.host_str().is_none() {
                    return Err(ApiError::invalid(format!(
                        "browserRemote must be a ws:// or http:// URL with host, got {trimmed:?}"
                    )));
                }
                if let Err(err) = pagesift_cdp::check_remote_url_static(
                    trimmed,
                    c.fetcher.ssrf.allow_private_network,
                    &cdp_cidrs,
                ) {
                    browser_preflight_err = Some(match err {
                        pagesift_cdp::Error::Blocked { reason, .. } => ApiError::new(
                            ErrorCode::SsrfBlocked,
                            format!("browserRemote blocked by SSRF policy: {reason}"),
                        ),
                        other => ApiError::invalid(other.to_string()),
                    });
                }
                BrowserSource::Remote(parsed.into())
            }
            (None, None) => BrowserSource::Auto,
        };
        if let Some(engine) = self.browser_engine {
            let kind = EngineKind::parse(&engine).ok_or_else(|| {
                ApiError::invalid(format!(
                    "browserEngine must be chrome, chromium, edge, lightpanda or moli, got {engine:?}"
                ))
            })?;
            c.browser.engine = Some(kind);
        }
        c.ocr = pagesift::config::OcrOptions {
            enabled: self.ocr.unwrap_or(false),
            quality: self.ocr_quality,
            formulas: self.ocr_formulas.unwrap_or(false),
            models_dir: self.models_dir.map(Into::into),
            gpu: self.gpu,
        }
        .engine(&c.fetcher)
        .map_err(|e| ApiError::invalid(format!("{e:#}")))?;
        // 用库的人就是管理员（和命令行一样）：crawl、map 的 ignoreRobotsTxt 由调用方自己决定
        c.policy.allow_crawl_ignore_robots = true;
        Ok((c, browser_preflight_err))
    }
}

fn parse_cdp_cidr(raw: &str) -> Option<Cidr> {
    if let Some(c) = Cidr::parse(raw) {
        return Some(c);
    }
    let ip: std::net::IpAddr = raw.trim().parse().ok()?;
    let normalized = match ip {
        std::net::IpAddr::V4(v4) => format!("{v4}/32"),
        std::net::IpAddr::V6(v6) => format!("{v6}/128"),
    };
    Cidr::parse(&normalized)
}

const FORMATS: &[&str] = &["markdown", "html", "rawHtml", "links", "images", "graph"];

fn parse_formats(formats: &Option<Vec<String>>) -> Fallible<Vec<Format>> {
    let Some(list) = formats else {
        return Ok(vec![Format::new("markdown")]);
    };
    if let Some(bad) = list.iter().find(|f| !FORMATS.contains(&f.as_str())) {
        return Err(ApiError::unsupported(format!(
            "format {bad:?} is not supported (supported: {})",
            FORMATS.join(", ")
        )));
    }
    Ok(list.iter().map(|f| Format::new(f)).collect())
}

/// `convert`、`convertAsync`、`convertMany` 的选项。
#[napi(object, object_from_js = false)]
#[derive(Default, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ConvertOptions {
    /// 页面地址：把相对链接转成绝对地址，也写进 `metadata.url`。
    pub url: Option<String>,
    /// 只保留正文（去掉导航、页眉页脚、侧边栏等），默认 true。
    pub only_main_content: Option<bool>,
    /// 计算哪些输出，默认 `['markdown']`；只算需要的，越少越快。
    #[napi(ts_type = "Format[]")]
    pub formats: Option<Vec<String>>,
}

pub struct ConvertPlan {
    pub url: Option<String>,
    pub opts: pagesift_content::Options,
    pub markdown: bool,
    pub raw_html: bool,
}

impl ConvertOptions {
    pub fn plan(&self) -> Fallible<ConvertPlan> {
        let formats = parse_formats(&self.formats)?;
        let wants = |k: &str| formats.iter().any(|f| f.kind == k);
        if wants("graph") {
            return Err(ApiError::unsupported(
                "format \"graph\" is only supported by Scraper, not convert",
            ));
        }
        let base_url = match &self.url {
            Some(u) => Some(
                url::Url::parse(u)
                    .map_err(|e| ApiError::invalid(format!("invalid url {u:?}: {e}")))?,
            ),
            None => None,
        };
        Ok(ConvertPlan {
            url: self.url.clone(),
            opts: pagesift_content::Options {
                base_url,
                only_main_content: self.only_main_content.unwrap_or(true),
                detect_barrier: false,
                clean_html: wants("html"),
                links: wants("links"),
                images: wants("images"),
                ..Default::default()
            },
            markdown: wants("markdown"),
            raw_html: wants("rawHtml"),
        })
    }
}

/// 单页和批量抓取共用同一组字段（napi 的对象类型不支持继承）。
macro_rules! scrape_options {
    ($(#[$meta:meta])* $name:ident { $($extra:tt)* }) => {
        $(#[$meta])*
        #[napi(object, object_from_js = false)]
        #[derive(Default, serde::Deserialize)]
        #[serde(rename_all = "camelCase", deny_unknown_fields)]
        pub struct $name {
            $($extra)*
            /// 计算哪些输出，默认 `['markdown']`；只算需要的，越少越快。
            #[napi(ts_type = "Format[]")]
            pub formats: Option<Vec<String>>,
            /// 只保留正文，去掉导航、页眉页脚、侧边栏，默认 true。
            pub only_main_content: Option<bool>,
            /// `auto`（默认，正文太少时改用浏览器渲染）、`http` 或 `browser`。
            #[napi(ts_type = "'auto' | 'http' | 'browser'")]
            pub engine: Option<String>,
            /// 总超时，毫秒，至少 1000。
            pub timeout: Option<u32>,
            /// 浏览器渲染时页面加载后再等待多久，毫秒。
            pub wait_for: Option<u32>,
            /// 额外的请求头。
            pub headers: Option<HashMap<String, String>>,
            /// 这一页不检查 robots.txt（只对单页抓取有效）。
            pub ignore_robots_txt: Option<bool>,
            /// 浏览器渲染时模拟手机。
            pub mobile: Option<bool>,
            /// 浏览器渲染时屏蔽广告，默认 true。
            pub block_ads: Option<bool>,
            /// 条件请求：`If-None-Match`。
            pub if_none_match: Option<String>,
            /// 条件请求：`If-Modified-Since`（HTTP 日期）。
            pub if_modified_since: Option<String>,
            /// 出口代理（http://, https://, socks5://）。
            pub proxy: Option<String>,
            /// 导出图片（PDF 内嵌图片、Office 媒体、网页图片），在 `page.attachments` 里返回字节。
            pub export_images: Option<bool>,
            /// 按 CSS schema 抽取结构化数据（`baseSelector`、`fields`），结果在 `page.extract`；
            /// 选择器失效时自动重定位并在 `warnings` 里报 `relocated`。
            #[napi(ts_type = "Record<string, unknown>")]
            pub extract_schema: Option<serde_json::Value>,
            /// `storePath` 的页面缓存最多接受多旧的结果，毫秒；0 表示不读缓存、重新抓取。
            pub max_age: Option<f64>,
            /// 和 HTTP 接口相同，例如 `[{ type: 'pdf', mode: 'ocr' }]`；`ocr` 模式要 `Scraper` 配了 `ocr`。
            #[napi(ts_type = "Array<string | { type: string; mode?: 'fast' | 'auto' | 'ocr' }>")]
            pub parsers: Option<serde_json::Value>,
            /// 开启 DataGraph 跨来源关系与证据抽取：`true` 或配置对象（含 `subjectKeys` 等）。
            #[napi(ts_type = "boolean | Record<string, unknown>")]
            pub graph: Option<serde_json::Value>,
        }

        impl $name {
            pub fn to_api(&self) -> Fallible<api::ScrapeOptions> {
                let mut o = api::ScrapeOptions {
                    formats: parse_formats(&self.formats)?,
                    engine: self.engine.clone(),
                    timeout: self.timeout.map(u64::from),
                    wait_for: self.wait_for.map(u64::from).unwrap_or(0),
                    ignore_robots_txt: self.ignore_robots_txt.unwrap_or(false),
                    mobile: self.mobile.unwrap_or(false),
                    if_none_match: self.if_none_match.clone(),
                    if_modified_since: self.if_modified_since.clone(),
                    proxy: self.proxy.clone(),
                    export_images: self.export_images.unwrap_or(false),
                    max_age: match self.max_age {
                        Some(v) if !(v >= 0.0 && v.is_finite()) => {
                            return Err(ApiError::invalid("maxAge must not be negative").into());
                        }
                        v => v.map(|v| v as u64),
                    },
                    parsers: self.parsers.clone(),
                    graph: api::parse_graph_value(self.graph.clone())?,
                    ..Default::default()
                };
                PdfParser::from_parsers(o.parsers.as_ref())?;
                if let Some(v) = self.only_main_content {
                    o.only_main_content = v;
                }
                if let Some(h) = &self.headers {
                    o.headers = h.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                }
                if let Some(v) = self.block_ads {
                    o.block_ads = v;
                }
                if let Some(schema) = &self.extract_schema {
                    let mut f = Format::new("extract");
                    f.options.insert("schema".into(), schema.clone());
                    o.formats.retain(|f| f.kind != "extract");
                    o.formats.push(f);
                }
                validate(&o)?;
                Ok(o)
            }
        }
    };
}

// 宏参数里的文档用 `#[doc = "..."]`：写成 `///` 会以原始字符串传进来，生成的 d.ts 里多出 `r"`。
scrape_options!(
    #[doc = "单页抓取选项。"]
    ScrapeOptions {}
);

scrape_options!(
    #[doc = "`parse` 的选项：`ScrapeOptions` 的字段（浏览器渲染、条件请求等只对网址有意义的选项会被拒绝），加上文件的 Content-Type 和原地址。"]
    ParseOptions {
        #[doc = "文件的 Content-Type，按内容和扩展名都认不出类型时再看它。"]
        pub content_type: Option<String>,
        #[doc = "页面原地址：HTML 的相对链接按它解析，也作为 `metadata.sourceURL`；不会去抓。"]
        pub url: Option<String>,
    }
);

scrape_options!(
    #[doc = "批量抓取选项：`ScrapeOptions` 的全部字段，加上并发数。"]
    BatchOptions {
        #[doc = "同时进行的抓取数，默认 16；同一主机仍受限速约束。"]
        pub concurrency: Option<u32>,
    }
);

/// 和 HTTP 接口的校验一致：做不到的事明确报错，不悄悄降级。
fn validate(o: &api::ScrapeOptions) -> Fallible<()> {
    if let Some(e) = o.engine.as_deref()
        && !matches!(e, "http" | "browser" | "auto")
    {
        return Err(ApiError::invalid(format!(
            "engine must be http, browser or auto, got {e:?}"
        )));
    }
    if let Some(t) = o.timeout {
        if t < 1000 {
            return Err(ApiError::invalid("timeout must be at least 1000 ms"));
        }
        if o.wait_for > t / 2 {
            return Err(ApiError::invalid("waitFor must not exceed half of timeout"));
        }
    }
    // [策略] waitFor 上限 60 秒
    if o.wait_for > 60_000 {
        return Err(ApiError::invalid("waitFor must not exceed 60000 ms"));
    }
    Ok(())
}

pub fn check_url(raw: &str) -> Fallible<()> {
    match url::Url::parse(raw) {
        Ok(u) if matches!(u.scheme(), "http" | "https") && u.host().is_some() => Ok(()),
        Ok(_) => Err(ApiError::invalid(format!(
            "only http(s) URLs are supported: {raw}"
        ))),
        Err(e) => Err(ApiError::invalid(format!("invalid URL {raw:?}: {e}"))),
    }
}
