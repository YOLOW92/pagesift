//! Single-pass flat-indexed DOM tag filter and streaming HTML serializer.
//!
//! Replaces O(N * D * |S|) ancestor crawling and per-node `String` allocations in
//! `DomTagFilter::apply_dom` with a cached `NodeId::index()` state table and SWAR-accelerated
//! single-buffer HTML serialization matching `yolowhtml-dom`'s `html_without` semantics.

use crate::yolowhtml_dom::{Html, NodeRef, Selector, Tag};

/// [策略] 包装骨架 `<html><head>...</head><body>...</body></html>` 与常见元数据初始容量。
const FILTERED_HTML_INIT_CAP: usize = 256;

/// [策略] 单遍 state 表状态值：未求值 / 保留 / 排除。
const STATE_UNKNOWN: u8 = 0;
const STATE_KEEP: u8 = 1;
const STATE_EXCLUDED: u8 = 2;

/// [协议] SWAR 8 字节宽读步长及广播/高位掩码常数。
const SWAR_STRIDE: usize = 8;
const SWAR_ONES: u64 = 0x0101_0101_0101_0101; // [推导] Mycroft 字节广播常数
const SWAR_HIGHS: u64 = 0x8080_8080_8080_8080; // [推导] 每字节最高位掩码

/// [协议] UTF-8 编码的 U+00A0 (`&nbsp;`) 为 `[0xC2, 0xA0]`。
const UTF8_NBSP_LEAD: u8 = 0xC2;
const UTF8_NBSP_TRAIL: u8 = 0xA0; // [协议] U+00A0 次字节

struct NodeStates {
    states: Vec<u8>,
}

impl NodeStates {
    #[inline]
    fn new(dom: &Html<'_>) -> Self {
        Self {
            states: vec![STATE_UNKNOWN; dom.len()],
        }
    }

    #[inline]
    fn is_excluded(&mut self, n: NodeRef<'_>, exclude: &[Selector]) -> bool {
        if exclude.is_empty() || !n.is_element() {
            return false;
        }
        let idx = n.id().index();
        debug_assert!(idx < self.states.len());
        // SAFETY: `self.states` was allocated with length `dom.len()`, and `yolowhtml_dom::Html`
        // assigns every `NodeRef` in `dom` a `NodeId` in `0..dom.len()` (used by `NodeRef::node()`).
        let cached = unsafe { *self.states.get_unchecked(idx) };
        match cached {
            STATE_KEEP => false,
            STATE_EXCLUDED => true,
            _ => {
                let hit = exclude.iter().any(|s| s.matches(n));
                let val = if hit { STATE_EXCLUDED } else { STATE_KEEP };
                // SAFETY: same `idx < dom.len() == self.states.len()` invariant as above.
                unsafe { *self.states.get_unchecked_mut(idx) = val };
                hit
            }
        }
    }
}

/// Filters `dom` according to `include` and `exclude` selectors and serializes the result
/// directly into a single output buffer.
pub(crate) fn apply_dom(include: &[Selector], exclude: &[Selector], dom: &Html<'_>) -> String {
    let mut states = NodeStates::new(dom);
    if include.is_empty() {
        let mut out = String::with_capacity(FILTERED_HTML_INIT_CAP);
        write_tree(dom.root(), &mut out, true, &mut states, exclude);
        return out;
    }

    let head = dom
        .root()
        .descendants()
        .find(|n| n.tag() == Some(Tag::Head));
    let mut out = String::with_capacity(FILTERED_HTML_INIT_CAP);
    out.push_str("<html><head>");
    if let Some(head) = head {
        for c in head.children() {
            write_tree(c, &mut out, true, &mut states, exclude);
        }
    }
    out.push_str("</head><body>");

    let body = dom.body();
    let body_ancestors_blocked = body.ancestors().any(|a| {
        a.is_element() && (include.iter().any(|s| s.matches(a)) || states.is_excluded(a, exclude))
    });
    if !body_ancestors_blocked {
        let mut cur = body;
        loop {
            let mut descend = true;
            if cur.is_element() {
                if states.is_excluded(cur, exclude) {
                    descend = false;
                } else if include.iter().any(|s| s.matches(cur)) {
                    write_tree(cur, &mut out, true, &mut states, exclude);
                    descend = false;
                }
            }
            if descend && let Some(c) = cur.first_child() {
                cur = c;
                continue;
            }
            loop {
                if cur == body {
                    out.push_str("</body></html>");
                    return out;
                }
                match cur.next_sibling() {
                    Some(s) => {
                        cur = s;
                        break;
                    }
                    None => match cur.parent() {
                        Some(p) => cur = p,
                        None => {
                            out.push_str("</body></html>");
                            return out;
                        }
                    },
                }
            }
        }
    }

    out.push_str("</body></html>");
    out
}

/// HTML void elements (matching `yolowhtml_dom::serialize::is_void`).
#[inline]
fn is_void(tag: Option<Tag>) -> bool {
    use Tag::*;
    matches!(
        tag,
        Some(
            Area | Base
                | Basefont
                | Bgsound
                | Br
                | Col
                | Embed
                | Frame
                | Hr
                | Img
                | Input
                | Keygen
                | Link
                | Meta
                | Param
                | Source
                | Track
                | Wbr
        )
    )
}

/// Raw text parent tags (matching `yolowhtml_dom::serialize::is_raw_text`).
#[inline]
fn is_raw_text(tag: Option<Tag>) -> bool {
    use Tag::*;
    matches!(
        tag,
        Some(Style | Script | Xmp | Iframe | Noembed | Noframes | Plaintext)
    )
}

fn write_tree(
    root: NodeRef<'_>,
    out: &mut String,
    root_is_top: bool,
    states: &mut NodeStates,
    exclude: &[Selector],
) {
    let mut n = root;
    loop {
        if n == root || !states.is_excluded(n, exclude) {
            let raw = !(root_is_top && n == root) && is_raw_text(n.parent().and_then(|p| p.tag()));
            open(n, out, raw);
            if !is_void(n.tag())
                && let Some(c) = n.first_child()
            {
                n = c;
                continue;
            }
            close(n, out);
        }
        loop {
            if n == root {
                return;
            }
            match n.next_sibling() {
                Some(s) => {
                    n = s;
                    break;
                }
                None => match n.parent() {
                    Some(p) => {
                        n = p;
                        close(n, out);
                    }
                    None => return,
                },
            }
        }
    }
}

#[inline]
fn open(n: NodeRef<'_>, out: &mut String, raw: bool) {
    if let Some(e) = n.as_element() {
        out.push('<');
        out.push_str(e.name());
        for (k, v) in e.attrs() {
            out.push(' ');
            out.push_str(k);
            out.push_str("=\"");
            escape_into(v, true, out);
            out.push('"');
        }
        out.push('>');
    } else if let Some(t) = n.as_text() {
        if raw {
            out.push_str(t);
        } else {
            escape_into(t, false, out);
        }
    } else if let Some(c) = n.as_comment() {
        out.push_str("<!--");
        out.push_str(c);
        out.push_str("-->");
    } else if !n.is_document() {
        out.push_str("<!DOCTYPE html>");
    }
}

#[inline]
fn close(n: NodeRef<'_>, out: &mut String) {
    if let Some(e) = n.as_element()
        && !is_void(Some(e.tag()))
    {
        out.push_str("</");
        out.push_str(e.name());
        out.push('>');
    }
}

#[inline]
const fn has_byte(word: u64, needle: u8) -> u64 {
    let v = word ^ (needle as u64 * SWAR_ONES);
    v.wrapping_sub(SWAR_ONES) & !v & SWAR_HIGHS
}

fn escape_into(s: &str, attr: bool, out: &mut String) {
    let b = s.as_bytes();
    let mut last = 0usize;
    let mut i = 0usize;
    while i < b.len() {
        while i + SWAR_STRIDE <= b.len() {
            // SAFETY: `i + SWAR_STRIDE (8) <= b.len()`, so reading 8 bytes at `b.as_ptr().add(i)`
            // via `read_unaligned` is strictly within `b`.
            let w = unsafe { (b.as_ptr().add(i) as *const u64).read_unaligned() };
            let hit = has_byte(w, b'&')
                | has_byte(w, b'<')
                | has_byte(w, b'>')
                | has_byte(w, UTF8_NBSP_LEAD)
                | if attr { has_byte(w, b'"') } else { 0 };
            if hit == 0 {
                i += SWAR_STRIDE;
            } else {
                break;
            }
        }
        let chunk_end = (i + SWAR_STRIDE).min(b.len());
        while i < chunk_end {
            match b[i] {
                b'&' => {
                    out.push_str(&s[last..i]);
                    out.push_str("&amp;");
                    i += 1;
                    last = i;
                }
                b'<' => {
                    out.push_str(&s[last..i]);
                    out.push_str("&lt;");
                    i += 1;
                    last = i;
                }
                b'>' => {
                    out.push_str(&s[last..i]);
                    out.push_str("&gt;");
                    i += 1;
                    last = i;
                }
                b'"' if attr => {
                    out.push_str(&s[last..i]);
                    out.push_str("&quot;");
                    i += 1;
                    last = i;
                }
                UTF8_NBSP_LEAD if i + 1 < b.len() && b[i + 1] == UTF8_NBSP_TRAIL => {
                    out.push_str(&s[last..i]);
                    out.push_str("&nbsp;");
                    i += 2;
                    last = i;
                }
                _ => i += 1,
            }
        }
    }
    out.push_str(&s[last..]);
}
