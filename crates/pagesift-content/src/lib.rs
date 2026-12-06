//! pagesift 的内容处理核心：把 HTML 变成干净的 Markdown 和元数据（由 [`yolowhtml`] 驱动）。
//!
//! ```
//! let html = "<html><body><nav>Home</nav><article><h1>Hi</h1><p>Hello, world.</p></article></body></html>";
//! let doc = pagesift_content::process(html, &pagesift_content::Options::default());
//! assert_eq!(doc.markdown, "# Hi\n\nHello, world.\n");
//! ```

#![deny(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]

#[allow(unsafe_code)]
mod fast_filter;

pub use yolowhtml::*;

/// Reusable single-DOM tag filter (`includeTags` / `excludeTags`) that operates directly on an
/// already-parsed [`yolowhtml_dom::Html`] tree instead of re-parsing raw HTML strings.
#[derive(Debug, Clone)]
pub struct DomTagFilter {
    include: Vec<yolowhtml_dom::Selector>,
    exclude: Vec<yolowhtml_dom::Selector>,
}

impl DomTagFilter {
    /// Parse `includeTags` and `excludeTags` selectors. Returns `Ok(None)` when both lists are
    /// empty (or whitespace-only), matching [`TagFilter::new`] error messages verbatim.
    pub fn new(include: &[String], exclude: &[String]) -> Result<Option<Self>, String> {
        let include = parse_selectors(include, "includeTags")?;
        let exclude = parse_selectors(exclude, "excludeTags")?;
        if include.is_empty() && exclude.is_empty() {
            return Ok(None);
        }
        Ok(Some(Self { include, exclude }))
    }

    /// Render the filtered HTML fragment from an already-parsed DOM tree without building a second
    /// DOM for `html`.
    pub fn apply_dom(&self, dom: &yolowhtml_dom::Html<'_>) -> String {
        fast_filter::apply_dom(&self.include, &self.exclude, dom)
    }

    /// Parse `html` with `scratch`, apply the filter on that DOM, and run `inspect` on the same
    /// original DOM before recycling its arena allocations.
    pub fn apply_with_scratch_then<R>(
        &self,
        html: &str,
        scratch: &mut yolowhtml_dom::ParseScratch,
        inspect: impl FnOnce(&yolowhtml_dom::Html<'_>) -> R,
    ) -> (String, R) {
        with_parsed_dom(html, scratch, |dom| (self.apply_dom(dom), inspect(dom)))
    }
}

/// Parse `html` using reusable worker `scratch` buffers, run `f` on the resulting DOM, and
/// recycle node/attribute/entity buffers back into `scratch`.
#[inline]
pub fn with_parsed_dom<R>(
    html: &str,
    scratch: &mut yolowhtml_dom::ParseScratch,
    f: impl FnOnce(&yolowhtml_dom::Html<'_>) -> R,
) -> R {
    let dom = yolowhtml_dom::Html::parse_with_scratch(html, scratch);
    let out = f(&dom);
    scratch.recycle(dom);
    out
}

fn parse_selectors(items: &[String], field: &str) -> Result<Vec<yolowhtml_dom::Selector>, String> {
    items
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| {
            yolowhtml_dom::Selector::parse(s)
                .map_err(|e| format!("{field}: invalid selector {s:?}: {e}"))
        })
        .collect()
}

#[cfg(test)]
mod m1_2b_tests;
