//! pagesift 的抓取层：带 SSRF 防护的 HTTP 客户端。
//!
//! - DNS 解析结果逐个校验，只要有一个非公网地址就整体拒绝；
//! - 重定向手动处理，每一跳重新做 SSRF 校验，并回调 [`RedirectGuard`]；
//! - 响应大小上限、字符集识别、条件请求、按主机下发的授权凭证。
//!
//! 已知限制：走 HTTP 代理时目标域名由代理解析，只能校验 URL 本身（协议、IP 字面量、内部域名）。

#![deny(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]

mod charset;
mod client;
mod credentials;
mod dns;
mod fetch;
mod fingerprint;
mod host_connections;
pub mod http_message;
mod localhost;
pub mod media;
mod offload;
pub mod resources;
mod session;
mod simd;
mod ssrf;
mod stages;
mod tls;
mod ua;
mod wait;

pub use media::{
    DashAdaptationSet, DashError, DashManifest, DashRepresentation, DashSegment, HlsMasterPlaylist,
    HlsMediaPlaylist, HlsPlaylist, HlsSegment, HlsVariant, M3u8Error, StreamVerifier,
    VerificationReport, parse_m3u8, parse_mpd,
};

/// 只做"看字节猜编码"，不解码。基准测试与诊断工具用它。
pub use charset::detect as detect_charset;
pub use charset::{CharsetSource, Decoded, decode, decode_owned};
pub use credentials::{HostCredentials, Secret, redact_url};
pub use dns::{BoxFuture, DnsLookup, SystemLookup, negative_ttl};
pub use fetch::{
    BoxError, Error, FetchRequest, FetchResponse, FetchStream, Fetcher, FetcherConfig,
    RedirectGuard, RedirectHop, Result, SharedBodyBudget, TimeoutPhase, Timings, host_allowed,
};
pub use fingerprint::FingerprintProfile;
pub use host_connections::HostConnectionStats;
pub use offload::{CpuJob, set_cpu_executor, set_in_worker_probe};
pub use reqwest::header::HeaderMap;
pub use resources::{ExecutionBudget, MemoryPressure};
pub use session::{
    BrowserCookie, CookieSession, SessionConfig, SessionError, SessionSnapshot, SessionStats,
};
pub use ssrf::{Blocked, IpCidr, SsrfPolicy, check_url, is_public};
pub use stages::{
    NetworkStage, PhaseSnapshot, StageController, StageOutcome, StagePermit, StageSnapshot,
    TransportPhase,
};
pub use tls::TlsErrorKind;
pub use ua::{DEFAULT_USER_AGENT, UserAgentError, product_token, validate_user_agent};
pub use url::Url;
pub use wait::WaitPrice;

#[cfg(test)]
mod m1_2a_tests;
