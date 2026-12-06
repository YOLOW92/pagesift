//! Natural-language numeric derivation extraction (signed quantities, ratio multiples,
//! YoY/QoQ/MoM growth cues, sum/difference operand pairing) for `numeric_chain.rs`.

use pagesift_graph::norm::NormalizedValue;

use crate::resolve::numeric_chain::{
    GrowthBasis, NumericChainSpec, NumericChainVerdict, NumericOp, NumericOperand, NumericStep,
    NumericTolerance, check_same_domain, quantity_scalar, verify_numeric_chain,
};
use crate::resolve::quant::{ExtractedQuantity, UnitDim, extract_quantities};

// [协议] 固定点标度因子 10_000（与 NormalizedValue 保持一致）
const SCALE_E4: f64 = 10_000.0;
// [推导] 零基期判定浮点下界 1e-9
const BASE_ZERO_EPS: f64 = 1e-9;
// [策略] 证据内就近检索年份/季度锚点的字符窗口半径 56 字符（在两量中点处自动截断防串扰）
const TEMPORAL_CONTEXT_WINDOW: usize = 56;
// [策略] 非结构化多数字证据推断子集加总的最大参与项数上限 4
const MAX_SUBSET_SUM_OPERANDS: usize = 4;

const SUM_CUES: &str = "total |combined |sum of|sum is|equals | + |合计|总计|总额|共计";
const DIFF_CUES: &str = "difference|savings|saving |saved |reduced by|dropped by|\
decreased by|less than| - |差值|节省|降低了|减少了";
const DECREASE_CUES: &str = "decreas|declin|fell|drop|shrank|down |下降|减少|下跌";

/// Inspect a natural-language claim (and candidate evidence snippets) for multi-step arithmetic
/// or YoY/QoQ/MoM growth derivations and deterministically verify them.
pub fn verify_claim_numeric_derivation(
    claim_text: &str,
    evidence_texts: &[&str],
) -> Option<NumericChainVerdict> {
    let low = claim_text.to_ascii_lowercase();
    let claim_quants = extract_signed_quantities(claim_text);
    let tol = NumericTolerance::default();

    // 1. Growth rate (YoY / QoQ / MoM / percent change)
    if let Some((basis, is_decrease)) = detect_growth_basis(&low, claim_text)
        && let Some(pct_q) = claim_quants
            .iter()
            .find(|q| q.canonical_unit_dim == Some(UnitDim::Percent))
            .cloned()
    {
        let mut claimed_pct = pct_q;
        if is_decrease && claimed_pct.base_scalar.is_some_and(|v| v > 0.0) {
            negate_quantity(&mut claimed_pct);
        }

        // Prefer explicit in-claim operands (e.g. "from $80M to $100M" or "to $100M from $80M")
        let in_claim: Vec<ExtractedQuantity> = claim_quants
            .iter()
            .filter(|q| q.canonical_unit_dim != Some(UnitDim::Percent))
            .cloned()
            .collect();

        let pair = if in_claim.len() >= 2 {
            let mut p = vec![in_claim[0].clone(), in_claim[1].clone()];
            order_growth_pair_from_text(claim_text, &mut p);
            Some((p.remove(0), p.remove(0)))
        } else {
            collect_evidence_comparable_pair(evidence_texts, true)
        };

        if let Some((base, current)) = pair {
            let spec = NumericChainSpec {
                steps: vec![NumericStep {
                    label: format!("growth_{basis:?}"),
                    op: NumericOp::GrowthRate { basis },
                    operands: vec![
                        NumericOperand::Literal(base),
                        NumericOperand::Literal(current),
                    ],
                }],
                claimed_output: claimed_pct,
                tolerance: tol,
            };
            return Some(verify_numeric_chain(&spec));
        }
    }

    // 2. Ratio / multiple ("2.5x faster (1000 ms vs 400 ms)", "3 times higher", "2.5 倍")
    if let Some(ratio_q) = extract_ratio_multiple(claim_text) {
        let in_claim: Vec<ExtractedQuantity> = claim_quants
            .iter()
            .filter(|q| q.canonical_unit_dim != Some(UnitDim::Percent))
            .cloned()
            .collect();
        let pair = if in_claim.len() >= 2 {
            Some((in_claim[0].clone(), in_claim[1].clone()))
        } else {
            collect_evidence_comparable_pair(evidence_texts, false)
        };
        if let Some((mut a, mut b)) = pair {
            let sa = quantity_scalar(&a).unwrap_or(0.0);
            let sb = quantity_scalar(&b).unwrap_or(0.0);
            if ratio_q.base_scalar.is_some_and(|r| r >= 1.0)
                && sb.abs() > sa.abs()
                && sa.abs() > BASE_ZERO_EPS
            {
                std::mem::swap(&mut a, &mut b);
            }
            let spec = NumericChainSpec {
                steps: vec![NumericStep {
                    label: "ratio_multiple".to_owned(),
                    op: NumericOp::Ratio,
                    operands: vec![NumericOperand::Literal(a), NumericOperand::Literal(b)],
                }],
                claimed_output: ratio_q,
                tolerance: tol,
            };
            return Some(verify_numeric_chain(&spec));
        }
    }

    // 3. Explicit Sum / Combined Total
    if matches_pipe(&low, claim_text, SUM_CUES) {
        let non_pct: Vec<ExtractedQuantity> = claim_quants
            .iter()
            .filter(|q| q.canonical_unit_dim != Some(UnitDim::Percent))
            .cloned()
            .collect();
        if non_pct.len() >= 3 {
            let (claimed, parts) = split_claimed_and_parts(&low, claim_text, &non_pct);
            let spec = NumericChainSpec {
                steps: vec![NumericStep {
                    label: "sum_components".to_owned(),
                    op: NumericOp::Sum,
                    operands: parts.into_iter().map(NumericOperand::Literal).collect(),
                }],
                claimed_output: claimed,
                tolerance: tol,
            };
            return Some(verify_numeric_chain(&spec));
        } else if non_pct.len() == 1
            && let Some(ev_parts) =
                select_unambiguous_evidence_sum(evidence_texts, &non_pct[0], tol)
        {
            let spec = NumericChainSpec {
                steps: vec![NumericStep {
                    label: "sum_from_evidence".to_owned(),
                    op: NumericOp::Sum,
                    operands: ev_parts.into_iter().map(NumericOperand::Literal).collect(),
                }],
                claimed_output: non_pct[0].clone(),
                tolerance: tol,
            };
            return Some(verify_numeric_chain(&spec));
        }
    }

    // 4. Explicit Difference / Savings / Reduction
    if matches_pipe(&low, claim_text, DIFF_CUES) {
        let non_pct: Vec<ExtractedQuantity> = claim_quants
            .iter()
            .filter(|q| q.canonical_unit_dim != Some(UnitDim::Percent))
            .cloned()
            .collect();
        if non_pct.len() >= 3 {
            let (claimed, pair) = split_claimed_and_diff_pair(&low, claim_text, &non_pct);
            if pair.len() == 2 {
                let spec = NumericChainSpec {
                    steps: vec![NumericStep {
                        label: "difference".to_owned(),
                        op: NumericOp::Difference,
                        operands: vec![
                            NumericOperand::Literal(pair[0].clone()),
                            NumericOperand::Literal(pair[1].clone()),
                        ],
                    }],
                    claimed_output: claimed,
                    tolerance: tol,
                };
                return Some(verify_numeric_chain(&spec));
            }
        }
    }

    None
}

/// Extract typed quantities preserving unary negative signs across English, CJK, and currency-first
/// forms (e.g. `-$10M`, `$-10M`, `基期利润为-$10M`, `从-$10M增至$20M`, `-25%`, `-50 ms`).
pub fn extract_signed_quantities(text: &str) -> Vec<ExtractedQuantity> {
    let norm = normalize_currency_minus(text);
    let mut base = extract_quantities(&norm);
    let mut cursor = 0usize;
    for q in &mut base {
        if let Some(rel) = norm[cursor..].find(&q.raw_span) {
            let start = cursor + rel;
            cursor = start + q.raw_span.len();
            if is_unary_minus_before(&norm, start) {
                negate_quantity(q);
            }
        }
    }
    base
}

/// Normalize currency-prefix minus forms (`$-10M`, `€-5`, `¥-100`, `$−10`) into standard `-$10M`
/// so `extract_quantities` and unary-minus detection treat them identically.
fn normalize_currency_minus(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < n {
        let c = chars[i];
        if matches!(c, '$' | '€' | '£' | '¥' | '￥') && i + 2 < n {
            let mut j = i + 1;
            while j < n && chars[j] == ' ' {
                j += 1;
            }
            if j + 1 < n && matches!(chars[j], '-' | '−') && chars[j + 1].is_ascii_digit() {
                out.push('-');
                out.push(c);
                i = j + 1;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

fn is_unary_minus_before(text: &str, span_start: usize) -> bool {
    let trimmed = text[..span_start].trim_end_matches(' ');
    let before_minus = if let Some(rest) = trimmed.strip_suffix('−') {
        rest
    } else if let Some(rest) = trimmed.strip_suffix('-') {
        rest
    } else {
        return false;
    };
    match before_minus.chars().next_back() {
        None => true,
        // Treat `-` as unary minus unless directly glued to an ASCII identifier/number/currency/range
        // endpoint (protects `$10-$20`, `2024-2026`, `SKU-100`, while supporting `基期为-$10M`, `从-$10M`).
        Some(c) => {
            !(c.is_ascii_alphanumeric() || matches!(c, '.' | '$' | '€' | '£' | '¥' | '￥' | '%'))
        }
    }
}

fn negate_quantity(q: &mut ExtractedQuantity) {
    if let Some(s) = &mut q.base_scalar {
        *s = -(*s).abs();
    }
    match &mut q.value {
        NormalizedValue::Money { amount_e4, raw, .. } => {
            *amount_e4 = -(*amount_e4).abs();
            if !raw.starts_with('-') {
                *raw = format!("-{raw}");
            }
        }
        NormalizedValue::Number { value_e4, raw, .. } => {
            *value_e4 = -(*value_e4).abs();
            if !raw.starts_with('-') {
                *raw = format!("-{raw}");
            }
        }
        _ => {}
    }
    if !q.raw_span.starts_with('-') {
        q.raw_span = format!("-{}", q.raw_span);
    }
}

/// Order `[base, current]` operands for growth claims, respecting `"to X from Y"` phrasing
/// and explicit chronological year/quarter anchors (`2024` before `2025`, `Q1` before `Q2`).
fn order_growth_pair_from_text(text: &str, pair: &mut [ExtractedQuantity]) {
    if pair.len() < 2 {
        return;
    }
    let norm = normalize_currency_minus(text);
    let low = norm.to_ascii_lowercase();
    let s0 = pair[0].raw_span.to_ascii_lowercase();
    let s1 = pair[1].raw_span.to_ascii_lowercase();
    let Some(p0) = low.find(&s0) else {
        return;
    };
    let Some(rel1) = low[p0 + s0.len()..].find(&s1) else {
        return;
    };
    let p1 = p0 + s0.len() + rel1;

    // 1. Check explicit chronological anchor near each quantity (split on clause boundary to prevent crosstalk)
    let split = clause_split_between(&norm, p0 + s0.len(), p1);
    if let (Some(t0), Some(t1)) = (
        nearest_temporal_key_bounded(&norm, p0, s0.len(), 0, split),
        nearest_temporal_key_bounded(&norm, p1, s1.len(), split, norm.len()),
    ) && t0 > t1
    {
        pair.swap(0, 1);
        return;
    }

    // 2. Check reverse English/CJK phrasing: "to <q0> from <q1>", "<q0>, up/down from <q1>"
    let before0_start = floor_char_boundary(&low, p0.saturating_sub(14));
    let before0 = &low[before0_start..p0];
    let between = &low[p0 + s0.len()..p1];
    let q0_has_to = before0.trim_end().ends_with("to")
        || before0.contains(" to ")
        || before0.contains("reached")
        || before0.contains("达到");
    let q1_has_from = between.contains("from") || between.contains("基期");
    if q0_has_to && q1_has_from {
        pair.swap(0, 1);
    }
}

/// Collect a same-domain comparable pair `(base, current)` from evidence texts.
/// NEVER mixes incompatible units/currencies (returns `None` instead of fabricating a cross-dimension
/// refutation), and orders chronologically when year/quarter tags or reverse phrasing exist.
fn collect_evidence_comparable_pair(
    evidence_texts: &[&str],
    chronological: bool,
) -> Option<(ExtractedQuantity, ExtractedQuantity)> {
    let mut tagged: Vec<(ExtractedQuantity, Option<u64>, usize)> = Vec::new();
    for (txt_idx, &txt) in evidence_texts.iter().enumerate() {
        let norm = normalize_currency_minus(txt);
        let qs = extract_signed_quantities(txt);
        let mut spans: Vec<(ExtractedQuantity, usize, usize)> = Vec::new();
        let mut cursor = 0usize;
        for q in qs {
            if q.canonical_unit_dim == Some(UnitDim::Percent) {
                continue;
            }
            if let Some(rel) = norm[cursor..].find(&q.raw_span) {
                let start = cursor + rel;
                let len = q.raw_span.len();
                cursor = start + len;
                spans.push((q, start, len));
            } else {
                spans.push((q, 0, 0));
            }
        }
        for (idx, (q, start, len)) in spans.iter().enumerate() {
            let lo = if idx > 0 {
                clause_split_between(&norm, spans[idx - 1].1 + spans[idx - 1].2, *start)
            } else {
                0
            };
            let hi = if idx + 1 < spans.len() {
                clause_split_between(&norm, *start + *len, spans[idx + 1].1)
            } else {
                norm.len()
            };
            let tkey = (*len > 0)
                .then(|| nearest_temporal_key_bounded(&norm, *start, *len, lo, hi))
                .flatten();
            tagged.push((q.clone(), tkey, txt_idx));
        }
    }

    // Prefer a same-domain pair where BOTH entries carry distinct chronological anchors (e.g. 2024 & 2025)
    if chronological {
        for i in 0..tagged.len() {
            for j in (i + 1)..tagged.len() {
                if check_same_domain(&tagged[i].0, &tagged[j].0)
                    && let (Some(ti), Some(tj)) = (tagged[i].1, tagged[j].1)
                    && ti != tj
                {
                    return if ti < tj {
                        Some((tagged[i].0.clone(), tagged[j].0.clone()))
                    } else {
                        Some((tagged[j].0.clone(), tagged[i].0.clone()))
                    };
                }
            }
        }
    }

    // Fallback: first same-domain pair across evidence (strictly guarding unit/currency compatibility!)
    for i in 0..tagged.len() {
        for j in (i + 1)..tagged.len() {
            if check_same_domain(&tagged[i].0, &tagged[j].0) {
                let mut pair = vec![tagged[i].0.clone(), tagged[j].0.clone()];
                if chronological {
                    if let (Some(ti), Some(tj)) = (tagged[i].1, tagged[j].1)
                        && ti > tj
                    {
                        pair.swap(0, 1);
                    } else if tagged[i].2 == tagged[j].2 {
                        order_growth_pair_from_text(evidence_texts[tagged[i].2], &mut pair);
                    }
                }
                return Some((pair.remove(0), pair.remove(0)));
            }
        }
    }
    None
}

/// Extract a compact chronological sort key `year * 10 + quarter` from text immediately surrounding a span,
/// bounded within `[min_bound, max_bound]` to prevent stealing a neighboring quantity's year.
fn nearest_temporal_key_bounded(
    text: &str,
    byte_start: usize,
    byte_len: usize,
    min_bound: usize,
    max_bound: usize,
) -> Option<u64> {
    let win_start = floor_char_boundary(
        text,
        byte_start
            .saturating_sub(TEMPORAL_CONTEXT_WINDOW)
            .max(min_bound),
    );
    let win_end = ceil_char_boundary(
        text,
        (byte_start + byte_len + TEMPORAL_CONTEXT_WINDOW)
            .min(max_bound)
            .min(text.len()),
    );
    if win_start >= win_end {
        return None;
    }
    let slice = &text[win_start..win_end];
    let bytes = slice.as_bytes();
    let mut best: Option<(usize, u64)> = None;
    let center = byte_start.saturating_sub(win_start);

    for i in 0..bytes.len() {
        if i + 4 <= bytes.len()
            && bytes[i..i + 4].iter().all(u8::is_ascii_digit)
            && (i == 0 || !bytes[i - 1].is_ascii_digit())
            && (i + 4 == bytes.len() || !bytes[i + 4].is_ascii_digit())
            && let Ok(y) = slice[i..i + 4].parse::<u64>()
            && (1970..=2099).contains(&y)
        {
            let q = extract_nearby_quarter(slice, i);
            let dist = i.abs_diff(center);
            let key = y * 10 + q;
            if best.is_none_or(|(bd, _)| dist < bd) {
                best = Some((dist, key));
            }
        }
    }
    best.map(|(_, k)| k)
}

fn extract_nearby_quarter(slice: &str, year_pos: usize) -> u64 {
    let low = slice.to_ascii_lowercase();
    let before_start = floor_char_boundary(&low, year_pos.saturating_sub(5));
    let after_start = (year_pos + 4).min(low.len());
    let after_end = ceil_char_boundary(&low, (year_pos + 9).min(low.len()));
    let before = &low[before_start..year_pos];
    let after = &low[after_start..after_end];
    for seg in [before, after] {
        for (pat, q) in [("q1", 1), ("q2", 2), ("q3", 3), ("q4", 4)] {
            if seg.contains(pat) {
                return q;
            }
        }
    }
    0
}

/// Find a clean clause split offset in `[end0, start1]` between two adjacent quantities so neither
/// quantity steals the other's year/quarter tag and a 4-digit year is never sliced in half.
fn clause_split_between(text: &str, end0: usize, start1: usize) -> usize {
    let end0 = ceil_char_boundary(text, end0.min(text.len()));
    let start1 = floor_char_boundary(text, start1.min(text.len()));
    if end0 >= start1 {
        return start1;
    }
    let gap = &text[end0..start1];
    // 1. Prefer explicit sentence/clause punctuation between the two quantities
    for (rel, ch) in gap.char_indices() {
        if matches!(ch, '。' | ';' | '；' | '，' | ',') {
            return end0 + rel + ch.len_utf8();
        }
    }
    // 2. Next prefer explicit conjunction / comparative transition words
    let gap_low = gap.to_ascii_lowercase();
    for sep in [
        " and ",
        " while ",
        " whereas ",
        " from ",
        " to ",
        " vs ",
        " versus ",
    ] {
        if let Some(rel) = gap_low.find(sep) {
            return end0 + rel + sep.len();
        }
    }
    // 3. Fallback to midpoint, nudged out of any ASCII digit run so 4-digit years stay intact
    let mut mid = floor_char_boundary(text, (end0 + start1) / 2);
    let bytes = text.as_bytes();
    if mid > end0 && mid < start1 && bytes[mid].is_ascii_digit() && bytes[mid - 1].is_ascii_digit()
    {
        let mut left = mid;
        while left > end0 && bytes[left - 1].is_ascii_digit() {
            left -= 1;
        }
        let mut right = mid;
        while right < start1 && bytes[right].is_ascii_digit() {
            right += 1;
        }
        mid = if (start1 - right) < (left - end0) {
            left
        } else {
            right
        };
    }
    mid
}

fn floor_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn ceil_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx < s.len() && !s.is_char_boundary(idx) {
        idx += 1;
    }
    idx
}

/// Safely select evidence sum operands for a 1-number total claim (`"Total revenue was $150M"`):
/// - Prevents self-cannibalization when evidence contains BOTH the total AND its components
///   (`"Total revenue was $150M, comprising $90M cloud and $60M enterprise"` -> returns `[$90M, $60M]`).
/// - Returns `None` when evidence is multi-number ambiguous and already matches or does not form an
///   unambiguous component list, avoiding false refutations.
fn select_unambiguous_evidence_sum(
    evidence_texts: &[&str],
    target: &ExtractedQuantity,
    tol: NumericTolerance,
) -> Option<Vec<ExtractedQuantity>> {
    let target_s = quantity_scalar(target)?;
    let same_domain: Vec<ExtractedQuantity> = evidence_texts
        .iter()
        .flat_map(|&txt| extract_signed_quantities(txt))
        .filter(|q| check_same_domain(target, q))
        .collect();
    if same_domain.len() < 2 {
        return None;
    }
    let eps = tol.abs_tol.max(target_s.abs().max(1.0) * tol.relative_tol);

    // Exclude quantities that repeat the target total itself (avoids `$150M + $90M + $60M = $300M`!).
    let mut skipped_target_once = false;
    let mut non_target = Vec::with_capacity(same_domain.len());
    for q in &same_domain {
        if !skipped_target_once && quantity_scalar(q).is_some_and(|s| (s - target_s).abs() <= eps) {
            skipped_target_once = true;
            continue;
        }
        non_target.push(q.clone());
    }

    // 1. If the remaining components (after excluding the repeated total) sum to target -> exact match!
    if non_target.len() >= 2 {
        let sum_non_target: f64 = non_target.iter().filter_map(quantity_scalar).sum();
        if (sum_non_target - target_s).abs() <= eps * (non_target.len() as f64) {
            return Some(non_target);
        }
    }

    // 2. If all same-domain quantities directly sum to target -> exact match!
    let sum_all: f64 = same_domain.iter().filter_map(quantity_scalar).sum();
    if (sum_all - target_s).abs() <= eps * (same_domain.len() as f64) {
        return Some(same_domain);
    }

    // 3. Check small subsets (2..=4 components) from `non_target` that sum to target.
    if let Some(subset) = find_matching_sum_subset(&non_target, target_s, eps) {
        return Some(subset);
    }

    // 4. If evidence ALREADY directly stated the target value itself, never falsely refute it!
    if skipped_target_once {
        return None;
    }

    // 5. Only return an unambiguous mismatch when evidence has exactly 2 non-target operands
    //    (e.g. "Plan A is $90 and Plan B is $60" vs claim "Combined cost is $200").
    if same_domain.len() == 2 {
        return Some(same_domain);
    }
    None
}

fn find_matching_sum_subset(
    items: &[ExtractedQuantity],
    target_s: f64,
    eps: f64,
) -> Option<Vec<ExtractedQuantity>> {
    let n = items.len().min(8);
    let vals: Vec<f64> = items[..n]
        .iter()
        .map(|q| quantity_scalar(q).unwrap_or(0.0))
        .collect();
    for mask in 1u16..(1u16 << n) {
        let bits = mask.count_ones() as usize;
        if !(2..=MAX_SUBSET_SUM_OPERANDS).contains(&bits) {
            continue;
        }
        let mut s = 0.0;
        for (i, &v) in vals.iter().enumerate() {
            if (mask & (1u16 << i)) != 0 {
                s += v;
            }
        }
        if (s - target_s).abs() <= eps * (bits as f64) {
            let mut chosen = Vec::with_capacity(bits);
            for (i, item) in items[..n].iter().enumerate() {
                if (mask & (1u16 << i)) != 0 {
                    chosen.push(item.clone());
                }
            }
            return Some(chosen);
        }
    }
    None
}

fn detect_growth_basis(low: &str, raw: &str) -> Option<(GrowthBasis, bool)> {
    let is_decrease = matches_pipe(low, raw, DECREASE_CUES);
    if low.contains("yoy")
        || low.contains("year-over-year")
        || low.contains("year over year")
        || raw.contains("同比")
    {
        return Some((GrowthBasis::YoY, is_decrease));
    }
    if low.contains("qoq") || low.contains("quarter-over-quarter") || raw.contains("季度环比") {
        return Some((GrowthBasis::QoQ, is_decrease));
    }
    if low.contains("mom") || low.contains("month-over-month") || raw.contains("月环比") {
        return Some((GrowthBasis::MoM, is_decrease));
    }
    if low.contains("period-over-period") || low.contains("sequential") || raw.contains("环比") {
        return Some((GrowthBasis::PeriodOverPeriod, is_decrease));
    }
    if low.contains("grew")
        || low.contains("growth")
        || low.contains("increased by")
        || low.contains("rose by")
        || is_decrease
        || raw.contains("增长")
        || raw.contains("涨幅")
    {
        return Some((GrowthBasis::GenericPercentChange, is_decrease));
    }
    None
}

fn extract_ratio_multiple(text: &str) -> Option<ExtractedQuantity> {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut i = 0usize;
    while i < n {
        if chars[i].is_ascii_digit() && (i == 0 || !chars[i - 1].is_ascii_alphanumeric()) {
            let start = i;
            let mut buf = String::new();
            let mut dot = false;
            while i < n {
                if chars[i].is_ascii_digit() {
                    buf.push(chars[i]);
                    i += 1;
                } else if chars[i] == '.' && !dot && i + 1 < n && chars[i + 1].is_ascii_digit() {
                    dot = true;
                    buf.push('.');
                    i += 1;
                } else {
                    break;
                }
            }
            let mut j = i;
            while j < n && chars[j] == ' ' {
                j += 1;
            }
            let tail: String = chars[j..n.min(j + 8)].iter().collect();
            let tail_low = tail.to_ascii_lowercase();
            let end_opt = if (tail_low.starts_with('x')
                && (j + 1 == n || !chars[j + 1].is_ascii_alphanumeric()))
                || tail.starts_with('倍')
            {
                Some(j + 1)
            } else if tail_low.starts_with("times") {
                Some(j + 5)
            } else {
                None
            };
            if let (Some(end), Ok(val)) = (end_opt, buf.parse::<f64>())
                && val.is_finite()
            {
                let span: String = chars[start..end].iter().collect();
                return Some(ExtractedQuantity {
                    value: NormalizedValue::Number {
                        value_e4: (val * SCALE_E4).round() as i64,
                        unit: Some("x".to_owned()),
                        raw: span.clone(),
                    },
                    raw_span: span,
                    is_money: false,
                    canonical_unit_dim: None,
                    base_scalar: Some(val),
                });
            }
            continue;
        }
        i += 1;
    }
    None
}

fn matches_pipe(low: &str, raw: &str, pipe_list: &str) -> bool {
    pipe_list
        .split('|')
        .any(|pat| !pat.is_empty() && (low.contains(pat) || raw.contains(pat)))
}

fn split_claimed_and_parts(
    low: &str,
    raw: &str,
    quants: &[ExtractedQuantity],
) -> (ExtractedQuantity, Vec<ExtractedQuantity>) {
    if low.contains("equals") || low.contains(" = ") || raw.contains('＝') {
        (
            quants.last().unwrap().clone(),
            quants[..quants.len() - 1].to_vec(),
        )
    } else {
        (quants[0].clone(), quants[1..].to_vec())
    }
}

fn split_claimed_and_diff_pair(
    low: &str,
    raw: &str,
    quants: &[ExtractedQuantity],
) -> (ExtractedQuantity, Vec<ExtractedQuantity>) {
    if low.contains(" = ") || low.contains("equals") || raw.contains('＝') {
        (quants.last().unwrap().clone(), quants[..2].to_vec())
    } else {
        let claimed = quants[0].clone();
        let mut pair = quants[1..3].to_vec();
        let s0 = quantity_scalar(&pair[0]).unwrap_or(0.0);
        let s1 = quantity_scalar(&pair[1]).unwrap_or(0.0);
        let sc = quantity_scalar(&claimed).unwrap_or(0.0);
        if sc >= 0.0 && s1 > s0 {
            pair.swap(0, 1);
        }
        (claimed, pair)
    }
}
