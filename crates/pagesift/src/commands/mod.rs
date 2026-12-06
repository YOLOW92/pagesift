//! 子命令的实现，按用途分组；`main.rs` 的 `run()` 只负责分派。

pub(crate) mod agent;
pub(crate) mod assets;
pub(crate) mod compute;
pub(crate) mod context;
pub(crate) mod extract;
pub(crate) mod graph;
pub(crate) mod mesh;
pub(crate) mod models;
pub(crate) mod pages;
pub(crate) mod resolve;
pub(crate) mod runtime;
pub(crate) mod service;
pub(crate) mod sync;
pub(crate) mod warc_in;
