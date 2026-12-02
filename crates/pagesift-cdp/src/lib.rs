//! pagesift 的浏览器渲染：自研的 CDP 客户端、有上限的浏览器池和子请求拦截。
//!
//! ```no_run
//! # async fn demo() -> pagesift_cdp::Result<()> {
//! use std::sync::Arc;
//! use pagesift_cdp::{BrowserPool, PoolConfig, PrivateNetworkGuard, RenderOptions};
//!
//! let pool = BrowserPool::new(PoolConfig::default(), Arc::new(PrivateNetworkGuard)).await?;
//! let page = pool.render("https://example.com/", &RenderOptions::default()).await?;
//! println!("{} {:?} {} bytes", page.final_url, page.status, page.html.len());
//! pool.shutdown().await;
//! # Ok(()) }
//! ```

#![deny(unsafe_op_in_unsafe_fn)]

mod capture;
mod conn;
mod endpoint;
mod engine;
mod error;
mod guard;
#[cfg(unix)]
mod launch;
#[cfg(windows)]
#[path = "launch_windows.rs"]
mod launch;
#[cfg(not(any(unix, windows)))]
#[path = "launch_unavailable.rs"]
mod launch;
mod launch_common;
pub mod learn;
mod options;
mod page;
mod pool;
mod proxy;
#[cfg(unix)]
mod sweep;

pub use conn::{Connection, Event, EventStream, Session};
pub use endpoint::check_remote_url_static;
pub use engine::{
    EngineKind, Footprint, detect_engines, engine_chain, engine_chain_with_allow,
    engine_chain_with_allow_list,
};
pub use error::{Error, Result};
pub use guard::{
    AllowListGuard, BlockResources, BoxFuture, Cidr, NetworkAllowList, PrivateNetworkGuard,
    RequestGuard, SubRequest, Verdict, check_public_url, is_public_ip,
};
pub use launch::{detect_browser, running_as_root};
pub use options::*;
pub use page::AxNode;
pub use pool::{
    BrowserPool, BrowserSource, BrowserStats, KeptPage, PoolConfig, SessionRoom, auto_browsers,
    auto_browsers_for,
};
pub use proxy::BrowserProxy;

/// 检查浏览器可执行文件路径是否存在且可执行（含裸命令名在 `PATH` 中的查找）。
pub fn check_executable(path: &std::path::Path) -> Result<()> {
    if launch::executable_exists(path) {
        Ok(())
    } else {
        Err(Error::Launch(format!(
            "browser executable does not exist or is not executable: {}",
            path.display()
        )))
    }
}
