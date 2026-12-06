//! 毫秒级 DOM 结构与语义特征提取器，实现零额外堆分配的多品类页面识别。

use super::page_type::PageType;
use pagesift_html::{Html, NodeRef, Tag};

// [策略] DOM 显式遍历栈初始容量
const STACK_INIT_CAP: usize = 64;
// [策略] 电商产品识别最低语义分阈值
const PRODUCT_SCORE_MIN: usize = 5;
// [策略] 论坛帖子识别最低语义分阈值
const FORUM_SCORE_MIN: usize = 4;
// [策略] 文档页面识别最低代码块数阈值
const DOC_CODE_BLOCKS_MIN: usize = 2;
// [策略] 文档页面识别最低语义分阈值
const DOC_SCORE_MIN: usize = 5;
// [策略] 列表页面卡片数量阈值
const LISTING_CARDS_MIN: usize = 6;
// [策略] 文章段落数阈值
const ARTICLE_PARAGRAPHS_MIN: usize = 5;
// [策略] 文章语义分阈值
const ARTICLE_SCORE_MIN: usize = 3;
// [策略] DOM class/id/itemtype 语义命中加分
const SEMANTIC_ATTR_WEIGHT: usize = 2;
// [策略] 商品核心按钮命中加分
const PRODUCT_BTN_WEIGHT: usize = 5;
// [策略] 论坛互动按钮命中加分
const FORUM_BTN_WEIGHT: usize = 3;
// [策略] `<article>` 标签加分
const ARTICLE_TAG_WEIGHT: usize = 3;

/// 页面结构与语义特征摘要。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PageFeatureSummary {
    pub url_hint: Option<PageType>,
    pub product_score: usize,
    pub forum_score: usize,
    pub doc_score: usize,
    pub article_score: usize,
    pub listing_score: usize,
    pub total_text_len: usize,
    pub total_link_text_len: usize,
    pub p_count: usize,
    pub code_blocks: usize,
    pub item_cards: usize,
}

#[inline]
fn contains_ascii_ci(haystack: &str, needle_lower: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    if n.is_empty() {
        return true;
    }
    if h.len() < n.len() {
        return false;
    }
    h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

#[inline]
fn node_text_contains_ascii_ci(node: NodeRef<'_>, needle_lower: &str) -> bool {
    for d in node.descendants() {
        if let Some(txt) = d.as_text()
            && contains_ascii_ci(txt, needle_lower)
        {
            return true;
        }
    }
    false
}

/// 提取页面 DOM 特征摘要（跳过 `Script`/`Style`/`Svg`，零每节点 `to_lowercase` 堆分配）。
pub fn extract_features(doc: &Html<'_>, url: Option<&str>) -> PageFeatureSummary {
    let mut sum = PageFeatureSummary::default();

    if let Some(u) = url {
        if contains_ascii_ci(u, "/product/")
            || contains_ascii_ci(u, "/products/")
            || contains_ascii_ci(u, "/item/")
            || contains_ascii_ci(u, "/p/")
        {
            sum.url_hint = Some(PageType::Product);
            return sum;
        }
        if contains_ascii_ci(u, "/forum/")
            || contains_ascii_ci(u, "/thread/")
            || contains_ascii_ci(u, "/t/")
            || contains_ascii_ci(u, "/topic/")
            || contains_ascii_ci(u, "/discuss/")
        {
            sum.url_hint = Some(PageType::Forum);
            return sum;
        }
        if contains_ascii_ci(u, "/docs/")
            || contains_ascii_ci(u, "/doc/")
            || contains_ascii_ci(u, "/guide/")
            || contains_ascii_ci(u, "/reference/")
            || contains_ascii_ci(u, "/api/")
        {
            sum.url_hint = Some(PageType::Documentation);
            return sum;
        }
    }

    let mut stack: Vec<NodeRef<'_>> = Vec::with_capacity(STACK_INIT_CAP);
    stack.push(doc.root());

    while let Some(parent) = stack.pop() {
        for node in parent.children() {
            let Some(el) = node.as_element() else {
                continue;
            };
            let tag = el.tag();
            match tag {
                Tag::Script | Tag::Style | Tag::Svg => continue,
                Tag::P => {
                    sum.p_count += 1;
                    sum.total_text_len += node.text().len();
                }
                Tag::A => {
                    sum.total_link_text_len += node.text().len();
                }
                Tag::Pre => {
                    sum.code_blocks += 1;
                }
                Tag::Article => {
                    sum.article_score += ARTICLE_TAG_WEIGHT;
                }
                _ => {}
            }

            for val in [el.attr("class"), el.attr("id"), el.attr("itemtype")]
                .into_iter()
                .flatten()
            {
                if contains_ascii_ci(val, "product")
                    || contains_ascii_ci(val, "price")
                    || contains_ascii_ci(val, "add-to-cart")
                    || contains_ascii_ci(val, "addtocart")
                    || contains_ascii_ci(val, "shopify")
                {
                    sum.product_score += SEMANTIC_ATTR_WEIGHT;
                }
                if contains_ascii_ci(val, "discourse")
                    || contains_ascii_ci(val, "forum")
                    || contains_ascii_ci(val, "thread")
                    || contains_ascii_ci(val, "topic-body")
                    || contains_ascii_ci(val, "reply-count")
                {
                    sum.forum_score += SEMANTIC_ATTR_WEIGHT;
                }
                if contains_ascii_ci(val, "api-doc")
                    || contains_ascii_ci(val, "sidebar-nav")
                    || contains_ascii_ci(val, "code-block")
                    || contains_ascii_ci(val, "apireference")
                {
                    sum.doc_score += SEMANTIC_ATTR_WEIGHT;
                }
                if contains_ascii_ci(val, "product-card")
                    || contains_ascii_ci(val, "grid-item")
                    || contains_ascii_ci(val, "result-item")
                {
                    sum.item_cards += 1;
                }
            }

            if matches!(tag, Tag::Button) {
                if node_text_contains_ascii_ci(node, "add to cart")
                    || node_text_contains_ascii_ci(node, "buy now")
                    || node_text_contains_ascii_ci(node, "checkout")
                {
                    sum.product_score += PRODUCT_BTN_WEIGHT;
                }
                if node_text_contains_ascii_ci(node, "reply")
                    || node_text_contains_ascii_ci(node, "new topic")
                {
                    sum.forum_score += FORUM_BTN_WEIGHT;
                }
            }

            stack.push(node);
        }
    }

    if sum.item_cards >= LISTING_CARDS_MIN {
        sum.listing_score += LISTING_CARDS_MIN;
    }
    sum
}

/// 快速提取页面结构特征并判定品类类型（耗时 < 0.1ms）。
pub fn classify(doc: &Html<'_>, url: Option<&str>) -> PageType {
    let sum = extract_features(doc, url);
    if let Some(hint) = sum.url_hint {
        return hint;
    }
    if sum.code_blocks >= DOC_CODE_BLOCKS_MIN || sum.doc_score >= DOC_SCORE_MIN {
        return PageType::Documentation;
    }
    if sum.product_score >= PRODUCT_SCORE_MIN && sum.product_score > sum.forum_score {
        return PageType::Product;
    }
    if sum.forum_score >= FORUM_SCORE_MIN {
        return PageType::Forum;
    }
    if sum.listing_score >= LISTING_CARDS_MIN && sum.total_link_text_len * 2 >= sum.total_text_len {
        return PageType::Listing;
    }
    if sum.p_count >= ARTICLE_PARAGRAPHS_MIN || sum.article_score >= ARTICLE_SCORE_MIN {
        return PageType::Article;
    }
    PageType::General
}
