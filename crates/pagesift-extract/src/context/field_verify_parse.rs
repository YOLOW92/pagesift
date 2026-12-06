//! Deterministic format, date, quantity/currency/unit/period, boolean negation,
//! and span-grounding parsers supporting [`crate::context::field_verify`].

use pagesift_graph::context::KnowledgeUnit;
use pagesift_graph::{MoneyPeriod, canonical_currency_code, normalize_url, parse_timestamp_ms};
use serde_json::Value;
use url::Url;

use crate::context::field_verify::{FieldClaimInput, FieldFormatKind};

// [策略] 数值与邻近单位/货币线索扫描字节窗口半径 24 字节
const UNIT_CONTEXT_BYTES: usize = 24;
// [策略] 布尔字段局部否定词检查窗口（前缀 32 字节、后缀 16 字节）
const NEGATION_PREFIX_BYTES: usize = 32;
const NEGATION_SUFFIX_BYTES: usize = 16;

#[derive(Debug, Clone)]
pub(super) struct ParsedQuantity {
    pub value: f64,
    pub unit: Option<String>,
    pub period: Option<MoneyPeriod>,
    pub local_start: usize,
    pub local_end: usize,
}

pub(super) fn infer_format_kind(claim: &FieldClaimInput) -> FieldFormatKind {
    if let Some(unit) = claim.expected_unit.as_deref() {
        if unit.trim() == "%"
            || unit.eq_ignore_ascii_case("percent")
            || unit.eq_ignore_ascii_case("pct")
        {
            return FieldFormatKind::Percentage;
        }
        if canonical_currency_code(unit).is_some() {
            return FieldFormatKind::Money;
        }
    }
    match &claim.proposed_value {
        Value::Bool(_) => FieldFormatKind::Boolean,
        Value::Number(_) => FieldFormatKind::Number,
        Value::String(s) => {
            let t = s.trim();
            if t.starts_with("http://") || t.starts_with("https://") {
                FieldFormatKind::Url
            } else if t.ends_with('%') && parse_first_quantity(t).is_some() {
                FieldFormatKind::Percentage
            } else if has_currency_marker(t) && parse_first_quantity(t).is_some() {
                FieldFormatKind::Money
            } else if is_valid_date_str(t) {
                FieldFormatKind::Date
            } else {
                FieldFormatKind::Text
            }
        }
        _ => FieldFormatKind::Text,
    }
}

pub(super) fn validate_proposed_format(
    value: &Value,
    kind: FieldFormatKind,
    expected_unit: Option<&str>,
) -> bool {
    match kind {
        FieldFormatKind::Boolean => parse_bool_value(value).is_some(),
        FieldFormatKind::Number => match value {
            Value::Number(n) => n.as_f64().is_some_and(f64::is_finite),
            Value::String(s) => parse_first_quantity(s).is_some(),
            _ => false,
        },
        FieldFormatKind::Money => match value {
            Value::Number(n) => {
                n.as_f64().is_some_and(f64::is_finite)
                    && expected_unit.is_some_and(|u| canonical_currency_code(u).is_some())
            }
            Value::String(s) => parse_first_quantity(s).is_some_and(|q| {
                q.unit
                    .as_deref()
                    .is_some_and(|u| canonical_currency_code(u).is_some())
                    || expected_unit.is_some_and(|u| canonical_currency_code(u).is_some())
            }),
            _ => false,
        },
        FieldFormatKind::Percentage => match value {
            Value::Number(n) => n.as_f64().is_some_and(f64::is_finite),
            Value::String(s) => parse_first_quantity(s)
                .is_some_and(|q| q.unit.as_deref() == Some("%") || expected_unit == Some("%")),
            _ => false,
        },
        FieldFormatKind::Date => value.as_str().is_some_and(is_valid_date_str),
        FieldFormatKind::Url => value.as_str().is_some_and(|s| {
            Url::parse(s.trim())
                .ok()
                .is_some_and(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some())
        }),
        FieldFormatKind::Identifier => value.as_str().is_some_and(|s| {
            let t = s.trim();
            !t.is_empty() && !t.contains('\n') && t.chars().any(|c| c.is_ascii_alphanumeric())
        }),
        FieldFormatKind::Text => value.as_str().is_some_and(|s| !s.trim().is_empty()),
    }
}

fn is_valid_date_str(raw: &str) -> bool {
    let t = raw.trim();
    if parse_timestamp_ms(t).is_some() {
        return true;
    }
    let bytes = t.as_bytes();
    if bytes.len() == 10 && bytes[4] == b'-' && bytes[7] == b'-' {
        let Ok(y) = t[0..4].parse::<u32>() else {
            return false;
        };
        let Ok(m) = t[5..7].parse::<u32>() else {
            return false;
        };
        let Ok(d) = t[8..10].parse::<u32>() else {
            return false;
        };
        return (1900..=2100).contains(&y) && (1..=12).contains(&m) && (1..=31).contains(&d);
    }
    if bytes.len() == 7 && bytes[4] == b'-' {
        let Ok(y) = t[0..4].parse::<u32>() else {
            return false;
        };
        let Ok(m) = t[5..7].parse::<u32>() else {
            return false;
        };
        return (1900..=2100).contains(&y) && (1..=12).contains(&m);
    }
    if bytes.len() == 4
        && let Ok(y) = t.parse::<u32>()
    {
        return (1900..=2100).contains(&y);
    }
    false
}

pub(super) fn resolve_evidence_slice<'a>(
    u: &'a KnowledgeUnit,
    claim: &FieldClaimInput,
) -> Result<(&'a str, usize), String> {
    let (slice, base) = match (claim.cited_byte_start, claim.cited_byte_end) {
        (Some(s), Some(e)) => {
            if s >= e {
                return Err("span_empty_or_inverted".to_owned());
            }
            let (ls, le) = if s >= u.location.byte_start
                && e <= u.location.byte_end
                && (e - u.location.byte_start) <= u.text.len()
            {
                (s - u.location.byte_start, e - u.location.byte_start)
            } else if e <= u.text.len() {
                (s, e)
            } else {
                return Err("span_out_of_bounds".to_owned());
            };
            if !u.text.is_char_boundary(ls) || !u.text.is_char_boundary(le) {
                return Err("span_not_utf8_boundary".to_owned());
            }
            (&u.text[ls..le], ls)
        }
        (Some(_), None) | (None, Some(_)) => {
            return Err("span_incomplete_bounds".to_owned());
        }
        (None, None) => (u.text.as_str(), 0),
    };

    if let Some(excerpt) = claim
        .cited_excerpt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Some((es, ee)) = find_case_insensitive_span(slice, excerpt) {
            return Ok((&slice[es..ee], base + es));
        }
        let fold_slice = collapse_ws_lower(slice);
        let fold_ex = collapse_ws_lower(excerpt);
        if !fold_slice.contains(&fold_ex) {
            return Err("span_excerpt_mismatch".to_owned());
        }
    }

    Ok((slice, base))
}

pub(super) fn parse_proposed_quantity(
    value: &Value,
    kind: FieldFormatKind,
) -> Option<ParsedQuantity> {
    match value {
        Value::Number(n) => n
            .as_f64()
            .filter(|x| x.is_finite())
            .map(|v| ParsedQuantity {
                value: v,
                unit: (kind == FieldFormatKind::Percentage).then(|| "%".to_owned()),
                period: None,
                local_start: 0,
                local_end: 0,
            }),
        Value::String(s) => parse_first_quantity(s),
        _ => None,
    }
}

fn parse_first_quantity(text: &str) -> Option<ParsedQuantity> {
    extract_quantities(text).into_iter().next()
}

pub(super) fn extract_quantities(text: &str) -> Vec<ParsedQuantity> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        let mut neg_prefix_currency: Option<(usize, char, usize)> = None;
        if b == b'-' {
            // Reject hyphen embedded inside alphanumeric identifiers like `SKU-101`.
            if i > 0 && bytes[i - 1].is_ascii_alphanumeric() {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_alphanumeric() {
                    i += 1;
                }
                continue;
            }
            // Support negative prefixed currency expressions like `-$100`, `-€50`, `-¥299`, `-￥299`.
            if let Some(ch) = text[i + 1..].chars().next()
                && currency_from_glyph(ch).is_some()
            {
                let after_glyph = i + 1 + ch.len_utf8();
                let mut d_pos = after_glyph;
                if bytes.get(d_pos) == Some(&b' ') {
                    d_pos += 1;
                }
                if bytes.get(d_pos).is_some_and(u8::is_ascii_digit) {
                    neg_prefix_currency = Some((i, ch, d_pos));
                }
            }
        }

        let starts_num = neg_prefix_currency.is_some()
            || b.is_ascii_digit()
            || (b == b'-' && bytes.get(i + 1).is_some_and(u8::is_ascii_digit));
        if !starts_num {
            i += 1;
            continue;
        }
        if neg_prefix_currency.is_none()
            && i > 0
            && (bytes[i - 1].is_ascii_alphabetic() || bytes[i - 1] == b'_')
        {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_alphanumeric() {
                i += 1;
            }
            continue;
        }

        let token_start = i;
        let (is_neg_prefixed_cur, num_start) = match neg_prefix_currency {
            Some((_, _, d_pos)) => {
                i = d_pos;
                (true, d_pos)
            }
            None => {
                if bytes[i] == b'-' {
                    i += 1;
                }
                (false, token_start)
            }
        };
        let mut saw_dot = false;
        while i < bytes.len() {
            let c = bytes[i];
            if c.is_ascii_digit()
                || (c == b','
                    && i + 3 < bytes.len()
                    && bytes[i + 1].is_ascii_digit()
                    && bytes[i + 2].is_ascii_digit()
                    && bytes[i + 3].is_ascii_digit())
            {
                i += 1;
            } else if c == b'.' && !saw_dot && bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
                saw_dot = true;
                i += 1;
            } else {
                break;
            }
        }
        let num_end = i;
        let raw_num = &text[num_start..num_end];
        let cleaned = raw_num.replace(',', "");
        let Ok(mut val) = cleaned.parse::<f64>() else {
            continue;
        };
        if is_neg_prefixed_cur {
            val = -val;
        }
        if !val.is_finite() {
            continue;
        }

        let mut pre_start = token_start.saturating_sub(UNIT_CONTEXT_BYTES);
        while pre_start > 0 && !text.is_char_boundary(pre_start) {
            pre_start -= 1;
        }
        let mut post_end = (num_end + UNIT_CONTEXT_BYTES).min(text.len());
        while post_end < text.len() && !text.is_char_boundary(post_end) {
            post_end += 1;
        }
        let pre = clause_tail_before_number(&text[pre_start..token_start]);
        let post = clause_head_after_number(&text[num_end..post_end]);

        let unit = if let Some((_, ch, _)) = neg_prefix_currency {
            // Prefer explicit ISO code immediately after the number (e.g. `-¥299 JPY`) over ambiguous glyph.
            detect_explicit_iso_currency(post)
                .or_else(|| currency_from_glyph(ch).map(str::to_owned))
        } else {
            detect_unit_around(pre, post)
        };
        let period = extract_period_hint(post).or_else(|| extract_period_hint_pre(pre));

        let span_start = if neg_prefix_currency.is_some() {
            token_start
        } else if let Some(last_ch) = text[pre_start..token_start].chars().next_back()
            && currency_from_glyph(last_ch).is_some()
        {
            token_start - last_ch.len_utf8()
        } else {
            token_start
        };
        let span_end = if post.starts_with('%') {
            num_end + 1
        } else {
            num_end
        };

        out.push(ParsedQuantity {
            value: val,
            unit,
            period,
            local_start: span_start,
            local_end: span_end,
        });
    }
    out
}

/// Restrict backward context to the same clause after the last clause delimiter or prior digit,
/// preventing `"$20/mo; setup fee is $500"` from bleeding `Monthly` into `$500`.
fn clause_tail_before_number(raw_pre: &str) -> &str {
    let mut cut = 0usize;
    for (idx, ch) in raw_pre.char_indices() {
        if matches!(
            ch,
            ';' | ',' | '.' | '!' | '?' | '\n' | '|' | '；' | '，' | '。' | '！' | '？' | '｜'
        ) || ch.is_ascii_digit()
        {
            cut = idx + ch.len_utf8();
        }
    }
    &raw_pre[cut..]
}

/// Restrict forward context to the same clause before the next clause delimiter or next number.
fn clause_head_after_number(raw_post: &str) -> &str {
    for (idx, ch) in raw_post.char_indices() {
        if matches!(
            ch,
            ';' | ','
                | '.'
                | '!'
                | '?'
                | '\n'
                | '|'
                | '('
                | ')'
                | '；'
                | '，'
                | '。'
                | '！'
                | '？'
                | '｜'
        ) || ch.is_ascii_digit()
        {
            return &raw_post[..idx];
        }
    }
    raw_post
}

fn detect_explicit_iso_currency(post: &str) -> Option<String> {
    let first_tok = post
        .trim_start()
        .split(|c: char| c.is_whitespace() || matches!(c, '/' | ',' | ';' | ')' | ']' | '|'))
        .next()?;
    let clean = first_tok.trim_matches(|c: char| !c.is_ascii_alphabetic());
    if clean.len() == 3 {
        canonical_currency_code(clean)
    } else {
        None
    }
}

fn detect_unit_around(pre: &str, post: &str) -> Option<String> {
    // Prefer an explicit 3-letter ISO currency immediately after the number over an ambiguous glyph (e.g. `¥299 JPY`).
    if let Some(iso) = detect_explicit_iso_currency(post) {
        return Some(iso);
    }
    let pre_trim = pre.trim_end();
    if let Some(ch) = pre_trim.chars().next_back()
        && let Some(cur) = currency_from_glyph(ch)
    {
        return Some(cur.to_owned());
    }
    if let Some(last_tok) = pre_trim.split_whitespace().next_back() {
        let clean = last_tok.trim_matches(|c: char| !c.is_ascii_alphabetic());
        if let Some(cur) = canonical_currency_code(clean) {
            return Some(cur);
        }
    }
    let post_trim = post.trim_start();
    if post_trim.starts_with('%') {
        return Some("%".to_owned());
    }
    if let Some(first_tok) = post_trim
        .split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | ')' | ']' | '|'))
        .next()
    {
        let base_tok = first_tok.split('/').next().unwrap_or(first_tok);
        let clean = base_tok.trim_matches(|c: char| c == '.' || c == ':');
        if let Some(u) = canonicalize_unit_token(clean) {
            return Some(u);
        }
    }
    None
}

fn currency_from_glyph(ch: char) -> Option<&'static str> {
    match ch {
        '$' => Some("USD"),
        '€' => Some("EUR"),
        '£' => Some("GBP"),
        // Aligned with `pagesift-graph::canonical_currency_code` (`norm.rs:369`) and `resolve::quant`.
        '¥' | '￥' => Some("CNY"),
        '₹' => Some("INR"),
        _ => None,
    }
}

fn has_currency_marker(s: &str) -> bool {
    if s.chars().any(|c| currency_from_glyph(c).is_some()) {
        return true;
    }
    s.split(|c: char| !c.is_ascii_alphabetic())
        .any(|tok| canonical_currency_code(tok).is_some())
}

pub(super) fn canonicalize_unit_token(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().count() == 1
        && let Some(cur) = currency_from_glyph(trimmed.chars().next().unwrap())
    {
        return Some(cur.to_owned());
    }
    if let Some(cur) = canonical_currency_code(trimmed) {
        return Some(cur);
    }
    let lower = trimmed.to_ascii_lowercase();
    let base = lower.split('/').next().unwrap_or(&lower);
    if let Some(cur) = canonical_currency_code(base) {
        return Some(cur);
    }
    let mapped = match base {
        "%" | "pct" | "percent" | "percentage" => "%",
        "ms" | "msec" | "millisecond" | "milliseconds" => "ms",
        "s" | "sec" | "secs" | "second" | "seconds" => "s",
        "min" | "mins" | "minute" | "minutes" => "min",
        "hr" | "hrs" | "hour" | "hours" => "hr",
        "kb" => "kb",
        "mb" => "mb",
        "gb" => "gb",
        "tb" => "tb",
        "kib" => "kib",
        "mib" => "mib",
        "gib" => "gib",
        "rpm" => "rpm",
        "rps" | "req/s" => "rps",
        "qps" => "qps",
        "bps" => "bps",
        "mbps" => "mbps",
        "gbps" => "gbps",
        "hz" => "hz",
        "khz" => "khz",
        "mhz" => "mhz",
        "ghz" => "ghz",
        "kw" => "kw",
        "mw" => "mw",
        "kwh" => "kwh",
        "kg" => "kg",
        "mg" => "mg",
        "km" => "km",
        "cm" => "cm",
        "mm" => "mm",
        "seat" | "seats" => "seat",
        "token" | "tokens" => "token",
        _ => return None,
    };
    Some(mapped.to_owned())
}

pub(super) fn units_compatible(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

pub(super) fn extract_period_hint(s: &str) -> Option<MoneyPeriod> {
    let low = s.to_ascii_lowercase();
    if low.contains("/mo") || low.contains("per month") || contains_word(&low, "monthly") {
        return Some(MoneyPeriod::Monthly);
    }
    if low.contains("/yr")
        || low.contains("/year")
        || low.contains("per year")
        || contains_word(&low, "yearly")
        || contains_word(&low, "annual")
        || contains_word(&low, "annually")
    {
        return Some(MoneyPeriod::Yearly);
    }
    if low.contains("/wk") || low.contains("per week") || contains_word(&low, "weekly") {
        return Some(MoneyPeriod::Weekly);
    }
    if low.contains("/day") || low.contains("per day") || contains_word(&low, "daily") {
        return Some(MoneyPeriod::Daily);
    }
    if low.contains("/hr") || low.contains("per hour") || contains_word(&low, "hourly") {
        return Some(MoneyPeriod::Hourly);
    }
    None
}

/// Prefix-only period extractor: matches modifier adjectives before a number (e.g. `"monthly price $140"`),
/// intentionally ignoring suffix forms like `"/mo"` or `"per month"` that belong to an earlier number.
fn extract_period_hint_pre(pre: &str) -> Option<MoneyPeriod> {
    let low = pre.to_ascii_lowercase();
    if contains_word(&low, "monthly") {
        return Some(MoneyPeriod::Monthly);
    }
    if contains_word(&low, "yearly")
        || contains_word(&low, "annual")
        || contains_word(&low, "annually")
    {
        return Some(MoneyPeriod::Yearly);
    }
    if contains_word(&low, "weekly") {
        return Some(MoneyPeriod::Weekly);
    }
    if contains_word(&low, "daily") {
        return Some(MoneyPeriod::Daily);
    }
    if contains_word(&low, "hourly") {
        return Some(MoneyPeriod::Hourly);
    }
    None
}

fn contains_word(lower: &str, word: &str) -> bool {
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| tok == word)
}

pub(super) fn numbers_match(expected: f64, observed: f64, rel_tol: f64) -> bool {
    let diff = (expected - observed).abs();
    let scale = expected.abs().max(observed.abs()).max(1.0);
    diff <= rel_tol * scale + 1e-9
}

pub(super) fn parse_bool_value(v: &Value) -> Option<bool> {
    match v {
        Value::Bool(b) => Some(*b),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "yes" => Some(true),
            "false" | "no" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

pub(super) fn check_boolean_grounding(
    slice: &str,
    field_name: &str,
    norm_field: &str,
) -> Option<(usize, usize, bool)> {
    let needle = field_name.trim();
    let (m_start, m_end) = find_case_insensitive_span(slice, needle)
        .or_else(|| find_case_insensitive_span(slice, &norm_field.replace('_', " ")))?;
    let mut pre_s = m_start.saturating_sub(NEGATION_PREFIX_BYTES);
    while pre_s > 0 && !slice.is_char_boundary(pre_s) {
        pre_s -= 1;
    }
    let mut post_e = (m_end + NEGATION_SUFFIX_BYTES).min(slice.len());
    while post_e < slice.len() && !slice.is_char_boundary(post_e) {
        post_e += 1;
    }
    let window = slice[pre_s..post_e].to_ascii_lowercase();
    const NEG_WORDS: &[&str] = &[
        "not",
        "no",
        "never",
        "without",
        "excludes",
        "excluding",
        "unsupported",
        "disabled",
        "prohibited",
        "false",
    ];
    let negated = NEG_WORDS.iter().any(|w| contains_word(&window, w))
        || slice[pre_s..post_e].contains("不支持")
        || slice[pre_s..post_e].contains("不含")
        || slice[pre_s..post_e].contains("禁止");
    Some((m_start, m_end, negated))
}

pub(super) fn find_text_value_in_slice(
    slice: &str,
    proposed: &str,
    kind: FieldFormatKind,
) -> Option<(usize, usize)> {
    let trimmed = proposed.trim();
    if trimmed.is_empty() {
        return None;
    }
    match kind {
        FieldFormatKind::Url => {
            let norm_prop = normalize_url(trimmed);
            find_bounded_span(slice, trimmed, BoundaryMode::Url)
                .or_else(|| find_bounded_span(slice, &norm_prop, BoundaryMode::Url))
        }
        FieldFormatKind::Date => find_bounded_span(slice, trimmed, BoundaryMode::StrictToken),
        FieldFormatKind::Identifier => find_bounded_span(slice, trimmed, BoundaryMode::Identifier),
        FieldFormatKind::Text => find_bounded_span(slice, trimmed, BoundaryMode::WordEdges),
        _ => find_bounded_span(slice, trimmed, BoundaryMode::WordEdges),
    }
}

#[derive(Clone, Copy)]
enum BoundaryMode {
    Url,
    StrictToken,
    Identifier,
    WordEdges,
}

fn find_bounded_span(slice: &str, needle: &str, mode: BoundaryMode) -> Option<(usize, usize)> {
    if needle.is_empty() {
        return None;
    }
    let slice_bytes = slice.as_bytes();
    let needle_bytes = needle.as_bytes();
    if needle_bytes.len() > slice_bytes.len() {
        return None;
    }

    let first_ascii_alnum = needle_bytes.first().is_some_and(u8::is_ascii_alphanumeric);
    let last_ascii_alnum = needle_bytes.last().is_some_and(u8::is_ascii_alphanumeric);

    let mut pos = 0usize;
    while pos + needle_bytes.len() <= slice_bytes.len() {
        let end = pos + needle_bytes.len();
        let matched = if slice.is_char_boundary(pos) && slice.is_char_boundary(end) {
            if needle.is_ascii() {
                slice_bytes[pos..end].eq_ignore_ascii_case(needle_bytes)
            } else {
                &slice[pos..end] == needle
            }
        } else {
            false
        };
        if matched {
            let prev = (pos > 0).then(|| slice_bytes[pos - 1]);
            let next = (end < slice_bytes.len()).then(|| slice_bytes[end]);
            let ok = match mode {
                BoundaryMode::Url => {
                    let left_ok = prev.is_none_or(|b| !b.is_ascii_alphanumeric() && b != b'/');
                    let right_ok = next.is_none_or(|b| {
                        if b == b'.' {
                            return !slice_bytes
                                .get(end + 1)
                                .is_some_and(u8::is_ascii_alphanumeric);
                        }
                        !b.is_ascii_alphanumeric()
                            && !matches!(
                                b,
                                b'/' | b'-' | b'_' | b'?' | b'&' | b'=' | b'%' | b'#' | b'~' | b'+'
                            )
                    });
                    left_ok && right_ok
                }
                BoundaryMode::StrictToken => {
                    let left_sep_digit = matches!(prev, Some(b'-' | b'/'))
                        && pos >= 2
                        && slice_bytes[pos - 2].is_ascii_digit();
                    let right_sep_digit = matches!(next, Some(b'-' | b'/'))
                        && slice_bytes.get(end + 1).is_some_and(u8::is_ascii_digit);
                    let left_ok =
                        prev.is_none_or(|b| !b.is_ascii_alphanumeric()) && !left_sep_digit;
                    let right_ok =
                        next.is_none_or(|b| !b.is_ascii_alphanumeric()) && !right_sep_digit;
                    left_ok && right_ok
                }
                BoundaryMode::Identifier => {
                    let left_hyphen_alnum = prev == Some(b'-')
                        && pos >= 2
                        && slice_bytes[pos - 2].is_ascii_alphanumeric();
                    let right_hyphen_alnum = next == Some(b'-')
                        && slice_bytes
                            .get(end + 1)
                            .is_some_and(u8::is_ascii_alphanumeric);
                    let left_ok = prev.is_none_or(|b| !b.is_ascii_alphanumeric() && b != b'_')
                        && !left_hyphen_alnum;
                    let right_ok = next.is_none_or(|b| !b.is_ascii_alphanumeric() && b != b'_')
                        && !right_hyphen_alnum;
                    left_ok && right_ok
                }
                BoundaryMode::WordEdges => {
                    let left_ok = !first_ascii_alnum
                        || prev.is_none_or(|b| !b.is_ascii_alphanumeric() && b != b'_');
                    let right_ok = !last_ascii_alnum
                        || next.is_none_or(|b| !b.is_ascii_alphanumeric() && b != b'_');
                    left_ok && right_ok
                }
            };
            if ok {
                return Some((pos, end));
            }
        }
        let step = slice[pos..].chars().next().map_or(1, char::len_utf8);
        pos += step;
    }
    None
}

fn find_case_insensitive_span(haystack: &str, needle: &str) -> Option<(usize, usize)> {
    if needle.is_empty() {
        return None;
    }
    if let Some(pos) = haystack.find(needle) {
        return Some((pos, pos + needle.len()));
    }
    if needle.is_ascii() {
        let h_bytes = haystack.as_bytes();
        let n_bytes = needle.as_bytes();
        if n_bytes.len() <= h_bytes.len() {
            for pos in 0..=(h_bytes.len() - n_bytes.len()) {
                if haystack.is_char_boundary(pos)
                    && haystack.is_char_boundary(pos + n_bytes.len())
                    && h_bytes[pos..pos + n_bytes.len()].eq_ignore_ascii_case(n_bytes)
                {
                    return Some((pos, pos + n_bytes.len()));
                }
            }
        }
    }
    None
}

fn collapse_ws_lower(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_ws = false;
    for ch in s.trim().chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.extend(ch.to_lowercase());
            prev_ws = false;
        }
    }
    out
}

pub(super) fn unit_mentions_field(u: &KnowledgeUnit, raw_field: &str, norm_field: &str) -> bool {
    let low_raw = raw_field.trim().to_ascii_lowercase();
    let spaced = norm_field.replace('_', " ");
    if u.evidence_spans.iter().any(|ev| {
        let fp = ev.field_path.to_ascii_lowercase();
        fp.contains(&low_raw) || fp.contains(norm_field)
    }) {
        return true;
    }
    let low_text = u.text.to_ascii_lowercase();
    if (!low_raw.is_empty() && low_text.contains(&low_raw))
        || (!spaced.is_empty() && low_text.contains(&spaced))
    {
        return true;
    }
    u.location.heading_path.iter().any(|h| {
        let hl = h.to_ascii_lowercase();
        (!low_raw.is_empty() && hl.contains(&low_raw))
            || (!spaced.is_empty() && hl.contains(&spaced))
    })
}

pub(super) fn unit_mentions_canonical_unit(u: &KnowledgeUnit, canon: &str) -> bool {
    let low = u.text.to_ascii_lowercase();
    if low.contains(&canon.to_ascii_lowercase()) {
        return true;
    }
    match canon {
        "USD" => u.text.contains('$') || low.contains("dollar"),
        "EUR" => u.text.contains('€') || low.contains("euro"),
        "GBP" => u.text.contains('£') || low.contains("pound"),
        "CNY" => {
            u.text.contains('¥')
                || u.text.contains('￥')
                || low.contains("yuan")
                || low.contains("rmb")
        }
        "JPY" => u.text.contains('¥') || u.text.contains('￥') || low.contains("yen"),
        "%" => u.text.contains('%') || low.contains("percent"),
        _ => false,
    }
}

pub(super) fn value_as_check_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        other => other.to_string(),
    }
}
