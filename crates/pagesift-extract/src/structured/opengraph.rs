//! OpenGraph、Twitter Cards 与 DublinCore 元标签提取器。

use pagesift_html::{Html, NodeRef, Tag};
use serde_json::{Map, Value};

// [策略] DOM 显式遍历栈初始容量
const STACK_INIT_CAP: usize = 64;

/// 提取 HTML 中所有 OpenGraph 与 Twitter 元标签
pub fn extract_opengraph(html: &Html<'_>) -> Map<String, Value> {
    let mut map = Map::new();
    let skip_body = !html.has_body_meta();
    let mut stack: Vec<NodeRef<'_>> = Vec::with_capacity(STACK_INIT_CAP);
    stack.push(html.root());

    while let Some(parent) = stack.pop() {
        let base = stack.len();
        for node in parent.children() {
            let Some(el) = node.as_element() else {
                continue;
            };
            let tag = el.tag();
            match tag {
                Tag::Body if skip_body => continue,
                Tag::Script | Tag::Style | Tag::Svg => continue,
                Tag::Meta => {
                    let key = el
                        .attr("property")
                        .or_else(|| el.attr("name"))
                        .map(|k| k.trim());
                    let content = el.attr("content").map(|c| c.trim());
                    if let (Some(k), Some(v)) = (key, content)
                        && (k.starts_with("og:")
                            || k.starts_with("product:")
                            || k.starts_with("twitter:")
                            || k.starts_with("dc."))
                    {
                        map.insert(k.to_string(), Value::String(v.to_string()));
                    }
                }
                _ => stack.push(node),
            }
        }
        stack[base..].reverse();
    }

    map
}
