//! 模型清单与本地缓存目录（重导出 [`yolowpdf_ocr::models`] 并保留 PageSift 缓存路径）。

use std::ffi::OsStr;
use std::path::PathBuf;

pub use yolowpdf_ocr::models::*;

fn cache_root_from(xdg: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    let base = xdg
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            home.filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".cache"))
        })?;
    Some(base.join("pagesift").join("models"))
}

/// 缓存根目录：`$XDG_CACHE_HOME/pagesift/models`，没设时 `~/.cache/pagesift/models`
/// （XDG Base Directory 规范）。
pub fn cache_root() -> Option<PathBuf> {
    cache_root_from(
        std::env::var_os("XDG_CACHE_HOME").as_deref(),
        std::env::var_os("HOME").as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_root_prefers_xdg_and_uses_pagesift_namespace() {
        let p = cache_root_from(Some(OsStr::new("/tmp/xdg")), Some(OsStr::new("/home/u"))).unwrap();
        assert_eq!(p, PathBuf::from("/tmp/xdg/pagesift/models"));

        let fallback = cache_root_from(Some(OsStr::new("")), Some(OsStr::new("/home/u"))).unwrap();
        assert_eq!(fallback, PathBuf::from("/home/u/.cache/pagesift/models"));

        assert_eq!(cache_root_from(None, None), None);
    }
}
