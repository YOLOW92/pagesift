//! Implicit set, range, category, and coverage conditional-dependency predicate indexing
//! for 1.7 Resolve Live invalidation.
//!
//! Builds dual predicate sets (`scope_category:*`, `scope_range:*`, `scope_set:*`,
//! `scope_coverage:*`, plus backward-compatible `scope_source:*`, `scope_term:*`,
//! `scope_metric:*`) so that newly arriving entities or in-range objects trigger
//! conclusion revalidation even when previously cited documents remain unchanged.

use std::collections::BTreeSet;

use pagesift_graph::context::{KnowledgeUnit, UnitKind};
use pagesift_graph::norm::NormalizedValue;
use pagesift_graph::resolve::{
    AtomicClaim, ClaimQuantifier, ClaimVerdict, ResolveCheckRequest, ScopeDependency,
};
use serde::{Deserialize, Serialize};

use crate::context::search::ContextIndex;
use crate::context::temporal_eval::{collect_unit_years, utc_year_from_unix_ms};
use crate::context::tokenize_unified::{
    MAX_YEAR, MIN_YEAR, analyze_query, analyze_text, scan_years_into,
};
use crate::resolve::evidence_eval::extract_distinctive_entity_labels;
use crate::resolve::quant::{ExtractedQuantity, UnitDim, extract_quantities};

// [策略] 单条声明最多展开 12 个年度范围桶，避免超大跨度导致谓词索引膨胀
const MAX_EXPANDED_RANGE_YEARS: u64 = 12;
// [策略] 每条范围敏感声明取前 6 个核心概念词建立词项负依赖谓词
const MAX_SCOPE_CONCEPT_TERMS: usize = 6;
// [策略] 过滤长度 < 3 的极短词避免范围索引误触发
const MIN_SCOPE_TERM_LEN: usize = 3;

const RANGE_BOUND_CUES: &str = "between |under $|below $|over $|above $|under |below |\
at least |at most |no more than |less than |more than |within |range of |<=|>=|\
since 20|since 19|from 20|until 20|低于|高于|不超过|至少|之间|以内|区间|至20|到20";

const SET_AGG_CUES: &str = "across all |across the |among all |among |combined across|\
total across|in the category|in this category|top 3|top 5|top 10|entire fleet|\
all plans|all vendors|every vendor|every plan|all products|all regions|\
所有|全部|同类|行业内|前三|前五|前十|合计";

const CATEGORY_RULES: &[(&str, &str)] = &[
    (
        "pricing",
        "price|pricing|cost|cheap|expensive|plan|tier|billing|subscription|fee|价格|售价|套餐|收费|便宜|费用",
    ),
    (
        "security",
        "security|incident|breach|cve|vulnerab|outage|exploit|disclosure|安全|漏洞|故障|事故|入侵",
    ),
    (
        "performance",
        "benchmark|latency|throughput|fastest|slowest|qps|rps|performance|speed|memory|性能|基准|延迟|吞吐|最快",
    ),
    (
        "financial",
        "revenue|profit|margin|earnings|growth|yoy|qoq|mom|arr|mrr|fiscal|quarter|财报|营收|收入|利润|同比|环比",
    ),
    (
        "compliance",
        "compliance|license|gdpr|hipaa|soc2|iso27001|regulation|policy|audit|合规|许可|监管|审计|认证",
    ),
    (
        "product",
        "vendor|provider|database|cloud|model|engine|sdk|release|version|platform|service|厂商|产品|模型|版本|引擎|平台",
    ),
];

const COHORT_RULES: &[(&str, &str)] = &[
    ("plan", "plan|plans|tier|tiers|套餐|档位"),
    (
        "vendor",
        "vendor|vendors|provider|providers|supplier|厂商|供应商",
    ),
    (
        "company",
        "company|companies|firm|firms|competitor|competitors|公司|企业|竞品",
    ),
    ("model", "model|models|llm|模型"),
    (
        "region",
        "region|regions|country|countries|market|地区|区域|市场",
    ),
    ("product", "product|products|sku|service|services|产品|服务"),
    ("engine", "engine|engines|database|databases|引擎|数据库"),
    (
        "incident",
        "incident|incidents|outage|outages|breach|事故|故障",
    ),
    ("release", "release|releases|version|versions|发布|版本"),
    ("benchmark", "benchmark|benchmarks|test|基准"),
];

const PRICE_CUES: &str = "$|€|£|¥|usd|eur|cny|price|cost|cheap|expensive|元|价|便宜";
const INCIDENT_CUES: &str = "incident|outage|breach|disclosure|public record|cve-|vulnerability|\
advisory|postmortem|reported|disclosed|故障|事故|漏洞|公开记录|披露";
const EXCEPTION_MEMBER_CUES: &str = "except|excluding|unless|does not|not support|unsupported|\
limitation|deprecated|new |launched|released|introduced|除外|不含|不支持|限制|新增|发布";

/// Structural axis matched when a new or modified unit triggers a conclusion's [`ScopeDependency`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ScopeDimension {
    Category,
    Range,
    Set,
    Coverage,
    Source,
    Term,
    Metric,
}

/// Detailed match evaluation showing why a newly arrived [`KnowledgeUnit`] triggers revalidation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScopeTriggerMatch {
    pub triggered: bool,
    pub matched_predicates: Vec<String>,
    pub matched_dimensions: Vec<ScopeDimension>,
    /// Entities introduced by the unit that were NOT present in `scope.observed_entities`.
    pub new_entities: Vec<String>,
}

/// Build explicit [`ScopeDependency`] predicates (including `scope_category:*`, `scope_range:*`,
/// `scope_set:*`, `scope_coverage:*`) for incremental negative/range/set invalidation in Live.
pub fn build_scope_dependency(
    req: &ResolveCheckRequest,
    verdicts: &[ClaimVerdict],
    index: &ContextIndex,
) -> ScopeDependency {
    let mut subject_keys: BTreeSet<String> = BTreeSet::new();
    if let Some(sk) = &req.subject_key {
        subject_keys.insert(sk.clone());
    }
    let mut observed_entities: BTreeSet<String> = BTreeSet::new();
    let mut predicates: BTreeSet<String> = BTreeSet::new();
    let mut has_neg_or_univ = false;

    for sid in &req.source_ids {
        predicates.insert(format!("source:{sid}"));
    }

    let req_domain_slug = req
        .domain
        .as_deref()
        .map(normalize_slug)
        .filter(|s| !s.is_empty());

    for v in verdicts {
        for ent in extract_distinctive_entity_labels(&v.claim) {
            observed_entities.insert(ent);
        }
        let mut evidence_table_headers: BTreeSet<String> = BTreeSet::new();
        for ev in v
            .supporting_evidence
            .iter()
            .chain(v.refuting_evidence.iter())
        {
            if let Some(u) = index.units.get(&ev.unit_id) {
                if let Some(sk) = &u.subject_key {
                    subject_keys.insert(sk.key.clone());
                }
                if let Some(tm) = &u.location.table_meta {
                    for h in &tm.headers {
                        let slug = normalize_slug(h);
                        if slug.len() >= MIN_SCOPE_TERM_LEN {
                            evidence_table_headers.insert(slug);
                        }
                    }
                }
            }
        }

        if !claim_has_implicit_scope_dependency(&v.claim) {
            continue;
        }
        has_neg_or_univ = true;

        for sid in &req.source_ids {
            predicates.insert(format!("scope_source:{sid}"));
            predicates.insert(format!("scope_coverage:source:{sid}"));
        }
        if req.source_ids.is_empty() {
            predicates.insert("scope_source:*".to_owned());
            predicates.insert("scope_coverage:source:*".to_owned());
        }

        let qa = analyze_query(&v.claim.text);
        for (stem, _) in qa.lexical_concepts.iter().take(MAX_SCOPE_CONCEPT_TERMS) {
            if stem.len() >= MIN_SCOPE_TERM_LEN {
                predicates.insert(format!("scope_term:{stem}"));
            }
        }

        let combined_raw = match req.query.as_deref() {
            Some(q) if !q.is_empty() => format!("{} {q}", v.claim.text),
            _ => v.claim.text.clone(),
        };
        let combined_low = combined_raw.to_ascii_lowercase();

        // `scope_category:*`
        let mut categories = detect_rules(&combined_low, &combined_raw, CATEGORY_RULES);
        if let Some(ref dom) = req_domain_slug {
            predicates.insert(format!("scope_category:domain:{dom}"));
            categories.insert(dom.clone());
        }
        for cat in &categories {
            predicates.insert(format!("scope_category:{cat}"));
        }

        // `scope_range:*`
        let mut years = extract_year_range_values(&combined_raw, &v.claim.asserted_years);
        if let Some(eff_ms) = req.effective_at_ms
            && eff_ms > 0
        {
            let y = utc_year_from_unix_ms(eff_ms);
            if (u64::from(MIN_YEAR)..=u64::from(MAX_YEAR)).contains(&y) {
                years.insert(y);
            }
        }
        for y in &years {
            predicates.insert(format!("scope_range:year:{y}"));
            predicates.insert(format!("scope_range:decade:{}s", (y / 10) * 10));
        }
        for qtag in extract_quarter_and_fiscal_tags(&combined_low) {
            predicates.insert(format!("scope_range:{qtag}"));
        }

        let claim_quants = extract_quantities(&v.claim.text);
        let metric_dims = extract_metric_dims(&claim_quants, &combined_low, &combined_raw);
        let has_range_bound = has_range_bound_cue(&combined_low, &combined_raw);
        for dim in &metric_dims {
            predicates.insert(format!("scope_range:metric:{dim}"));
            if has_range_bound {
                predicates.insert(format!("scope_range:bound:{dim}"));
                predicates.insert(format!("scope_coverage:range_complete:{dim}"));
            }
        }
        if qa.features.has_units_or_currency
            || matches_pipe_list(&combined_low, &combined_raw, PRICE_CUES)
            || metric_dims.iter().any(|d| d.starts_with("money:"))
        {
            predicates.insert("scope_metric:price".to_owned());
        }

        // `scope_set:*`
        let cohorts = detect_rules(&combined_low, &combined_raw, COHORT_RULES);
        for cohort in &cohorts {
            predicates.insert(format!("scope_set:{cohort}"));
            predicates.insert(format!("scope_coverage:cohort_complete:{cohort}"));
        }
        if let Some(sk) = &req.subject_key {
            let slug = normalize_slug(sk);
            if !slug.is_empty() {
                predicates.insert(format!("scope_set:subject:{slug}"));
            }
        }
        for col in evidence_table_headers {
            predicates.insert(format!("scope_set:col:{col}"));
        }

        // `scope_coverage:*`
        emit_quantifier_coverage(
            v.claim.quantifier,
            &categories,
            &metric_dims,
            has_range_bound,
            &years,
            &mut predicates,
        );
    }

    if has_neg_or_univ {
        for u in index.units.values() {
            for ent in extract_unit_entity_keys(u) {
                observed_entities.insert(ent);
            }
        }
    }

    ScopeDependency {
        domain_kind: req.domain_kind,
        source_ids: req.source_ids.clone(),
        subject_keys: subject_keys.into_iter().collect(),
        observed_entities: observed_entities.into_iter().collect(),
        scope_predicates: predicates.into_iter().collect(),
        has_negative_or_universal_dependency: has_neg_or_univ,
        as_of_ms: req.as_of_ms,
        effective_at_ms: req.effective_at_ms,
    }
}

/// Extract matching scope-predicate keys for a newly appearing or modified [`KnowledgeUnit`]
/// during Live change propagation (exact dual of [`build_scope_dependency`]).
pub fn unit_scope_trigger_predicates(source_id: &str, unit: &KnowledgeUnit) -> Vec<String> {
    let mut preds = BTreeSet::new();
    preds.insert(format!("scope_source:{source_id}"));
    preds.insert("scope_source:*".to_owned());
    preds.insert(format!("scope_coverage:source:{source_id}"));
    preds.insert("scope_coverage:source:*".to_owned());

    let lex = analyze_text(&unit.text);
    for term in lex.term_freqs.keys() {
        if term.len() >= MIN_SCOPE_TERM_LEN {
            preds.insert(format!("scope_term:{term}"));
        }
    }

    let heading_joined = unit.location.heading_path.join(" ");
    let combined_raw = if heading_joined.is_empty() {
        unit.text.clone()
    } else {
        format!("{heading_joined} {}", unit.text)
    };
    let combined_low = combined_raw.to_ascii_lowercase();

    let categories = detect_rules(&combined_low, &combined_raw, CATEGORY_RULES);
    for cat in &categories {
        preds.insert(format!("scope_category:{cat}"));
        preds.insert(format!("scope_category:domain:{cat}"));
    }
    if let Some(sk) = &unit.subject_key {
        let sk_slug = normalize_slug(&sk.key);
        if !sk_slug.is_empty() {
            preds.insert(format!("scope_set:subject:{sk_slug}"));
            if let Some(dom) = sk.key.split(':').next() {
                let dslug = normalize_slug(dom);
                if dslug.len() >= MIN_SCOPE_TERM_LEN {
                    preds.insert(format!("scope_category:domain:{dslug}"));
                }
            }
        }
    }

    let mut unit_years = collect_unit_years(unit);
    unit_years.extend(extract_year_range_values(&combined_raw, &[]));
    for y in &unit_years {
        preds.insert(format!("scope_range:year:{y}"));
        preds.insert(format!("scope_range:decade:{}s", (y / 10) * 10));
    }
    if !unit_years.is_empty() {
        preds.insert("scope_coverage:range_complete:temporal".to_owned());
    }
    for qtag in extract_quarter_and_fiscal_tags(&combined_low) {
        preds.insert(format!("scope_range:{qtag}"));
    }

    let unit_quants = extract_quantities(&unit.text);
    let metric_dims = extract_metric_dims(&unit_quants, &combined_low, &combined_raw);
    for dim in &metric_dims {
        preds.insert(format!("scope_range:metric:{dim}"));
        preds.insert(format!("scope_range:bound:{dim}"));
        preds.insert(format!("scope_coverage:range_complete:{dim}"));
        preds.insert(format!("scope_coverage:superlative_extremum:{dim}"));
    }
    if !unit_quants.is_empty() {
        preds.insert("scope_coverage:superlative_extremum:general".to_owned());
    }
    if (lex.has_units_or_currency || unit.has_units_or_currency || !unit_quants.is_empty())
        && (matches_pipe_list(&combined_low, &combined_raw, PRICE_CUES)
            || metric_dims.iter().any(|d| d.starts_with("money:")))
    {
        preds.insert("scope_metric:price".to_owned());
    }

    let cohorts = detect_rules(&combined_low, &combined_raw, COHORT_RULES);
    for cohort in &cohorts {
        preds.insert(format!("scope_set:{cohort}"));
        preds.insert(format!("scope_coverage:cohort_complete:{cohort}"));
    }
    if unit.kind == UnitKind::Table
        && let Some(tm) = &unit.location.table_meta
    {
        for h in &tm.headers {
            let slug = normalize_slug(h);
            if slug.len() >= MIN_SCOPE_TERM_LEN {
                preds.insert(format!("scope_set:col:{slug}"));
            }
        }
    }

    if matches_pipe_list(&combined_low, &combined_raw, INCIDENT_CUES) {
        preds.insert("scope_coverage:negative_absence:general".to_owned());
        for cat in &categories {
            preds.insert(format!("scope_coverage:negative_absence:{cat}"));
        }
    }
    if matches_pipe_list(&combined_low, &combined_raw, EXCEPTION_MEMBER_CUES) || !cohorts.is_empty()
    {
        preds.insert("scope_coverage:universal_rule:general".to_owned());
        for cat in &categories {
            preds.insert(format!("scope_coverage:universal_rule:{cat}"));
        }
    }

    preds.into_iter().collect()
}

/// Extract normalized entity identifiers observed inside a [`KnowledgeUnit`].
pub fn extract_unit_entity_keys(unit: &KnowledgeUnit) -> Vec<String> {
    let mut out = BTreeSet::new();
    if let Some(sk) = &unit.subject_key
        && !sk.key.trim().is_empty()
    {
        out.insert(sk.key.trim().to_ascii_lowercase());
    }
    for a in &unit.entity_anchors {
        if let Some(val) = a
            .strip_prefix("id:")
            .or_else(|| a.strip_prefix("ent:"))
            .or_else(|| a.strip_prefix("sym:"))
            && !val.trim().is_empty()
        {
            out.insert(val.trim().to_ascii_lowercase());
        }
    }
    out.into_iter().collect()
}

/// Return entity identifiers present in `unit` that were NOT yet observed in `scope.observed_entities`.
pub fn detect_new_scope_entities(scope: &ScopeDependency, unit: &KnowledgeUnit) -> Vec<String> {
    let known: BTreeSet<String> = scope
        .observed_entities
        .iter()
        .map(|e| e.trim().to_ascii_lowercase())
        .collect();
    extract_unit_entity_keys(unit)
        .into_iter()
        .filter(|ent| !known.contains(ent))
        .collect()
}

/// Evaluate whether `unit` entering `source_id` triggers `scope`, returning matched predicates,
/// matched dimensions (`Category`/`Range`/`Set`/`Coverage`/etc.), and newly introduced entities.
pub fn evaluate_scope_trigger(
    scope: &ScopeDependency,
    source_id: &str,
    unit: &KnowledgeUnit,
) -> ScopeTriggerMatch {
    if !scope.source_ids.is_empty() && !scope.source_ids.iter().any(|s| s == source_id) {
        return ScopeTriggerMatch::default();
    }
    let unit_preds: BTreeSet<String> = unit_scope_trigger_predicates(source_id, unit)
        .into_iter()
        .collect();
    let mut matched = Vec::new();
    let mut dims = BTreeSet::new();
    for p in &scope.scope_predicates {
        if unit_preds.contains(p) {
            matched.push(p.clone());
            dims.insert(classify_predicate_dimension(p));
        }
    }
    let new_entities = detect_new_scope_entities(scope, unit);
    let triggered = !matched.is_empty()
        || (scope.has_negative_or_universal_dependency && !new_entities.is_empty());
    ScopeTriggerMatch {
        triggered,
        matched_predicates: matched,
        matched_dimensions: dims.into_iter().collect(),
        new_entities,
    }
}

/// Classify a scope predicate string into its [`ScopeDimension`].
pub fn classify_predicate_dimension(predicate: &str) -> ScopeDimension {
    if predicate.starts_with("scope_category:") {
        ScopeDimension::Category
    } else if predicate.starts_with("scope_range:") {
        ScopeDimension::Range
    } else if predicate.starts_with("scope_set:") {
        ScopeDimension::Set
    } else if predicate.starts_with("scope_coverage:") {
        ScopeDimension::Coverage
    } else if predicate.starts_with("scope_metric:") {
        ScopeDimension::Metric
    } else if predicate.starts_with("scope_term:") {
        ScopeDimension::Term
    } else {
        ScopeDimension::Source
    }
}

fn emit_quantifier_coverage(
    quantifier: ClaimQuantifier,
    categories: &BTreeSet<String>,
    metric_dims: &BTreeSet<String>,
    has_range_bound: bool,
    years: &BTreeSet<u64>,
    predicates: &mut BTreeSet<String>,
) {
    match quantifier {
        ClaimQuantifier::NegativeExistential => {
            if categories.is_empty() {
                predicates.insert("scope_coverage:negative_absence:general".to_owned());
            } else {
                for cat in categories {
                    predicates.insert(format!("scope_coverage:negative_absence:{cat}"));
                }
            }
        }
        ClaimQuantifier::Superlative => {
            if metric_dims.is_empty() {
                predicates.insert("scope_coverage:superlative_extremum:general".to_owned());
            } else {
                for dim in metric_dims {
                    predicates.insert(format!("scope_coverage:superlative_extremum:{dim}"));
                }
            }
        }
        ClaimQuantifier::Universal => {
            if categories.is_empty() {
                predicates.insert("scope_coverage:universal_rule:general".to_owned());
            } else {
                for cat in categories {
                    predicates.insert(format!("scope_coverage:universal_rule:{cat}"));
                }
            }
        }
        ClaimQuantifier::Existential => {
            if has_range_bound && metric_dims.is_empty() && !years.is_empty() {
                predicates.insert("scope_coverage:range_complete:temporal".to_owned());
            }
        }
    }
}

pub(crate) fn claim_has_implicit_scope_dependency(claim: &AtomicClaim) -> bool {
    if claim.quantifier.is_scope_sensitive() {
        return true;
    }
    let low = claim.text.to_ascii_lowercase();
    has_range_bound_cue(&low, &claim.text) || matches_pipe_list(&low, &claim.text, SET_AGG_CUES)
}

fn has_range_bound_cue(low: &str, raw: &str) -> bool {
    matches_pipe_list(low, raw, RANGE_BOUND_CUES) || extract_explicit_year_spans(raw).is_some()
}

fn matches_pipe_list(low: &str, raw: &str, pipe_list: &str) -> bool {
    pipe_list
        .split('|')
        .any(|pat| !pat.is_empty() && (low.contains(pat) || raw.contains(pat)))
}

fn detect_rules(low: &str, raw: &str, rules: &[(&str, &str)]) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for &(label, kws) in rules {
        if matches_pipe_list(low, raw, kws) {
            out.insert(label.to_owned());
        }
    }
    out
}

fn extract_year_range_values(raw: &str, asserted_years: &[u64]) -> BTreeSet<u64> {
    let mut years = BTreeSet::new();
    for &y in asserted_years {
        if (u64::from(MIN_YEAR)..=u64::from(MAX_YEAR)).contains(&y) {
            years.insert(y);
        }
    }
    scan_years_into(raw, &mut years);
    if let Some((start_y, end_y)) = extract_explicit_year_spans(raw) {
        let span_end = end_y.min(start_y.saturating_add(MAX_EXPANDED_RANGE_YEARS));
        for y in start_y..=span_end {
            years.insert(y);
        }
    }
    years
}

fn extract_explicit_year_spans(raw: &str) -> Option<(u64, u64)> {
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    while i + 4 <= bytes.len() {
        if bytes[i..i + 4].iter().all(u8::is_ascii_digit)
            && (i == 0 || !bytes[i - 1].is_ascii_digit())
            && let Ok(y1) = raw[i..i + 4].parse::<u64>()
            && (u64::from(MIN_YEAR)..=u64::from(MAX_YEAR)).contains(&y1)
        {
            let rest = &raw[i + 4..];
            let sep_len = if rest.starts_with("..") {
                2
            } else if rest.starts_with('-') || rest.starts_with('~') {
                1
            } else if rest.starts_with('–')
                || rest.starts_with('—')
                || rest.starts_with('至')
                || rest.starts_with('到')
            {
                rest.chars().next().map_or(0, char::len_utf8)
            } else if rest.starts_with(" to ") {
                4
            } else if rest.starts_with(" and ") {
                5
            } else {
                0
            };
            if sep_len > 0 {
                let tail = rest[sep_len..].trim_start();
                if tail.len() >= 4
                    && tail.as_bytes()[..4].iter().all(u8::is_ascii_digit)
                    && let Ok(y2) = tail[..4].parse::<u64>()
                    && (u64::from(MIN_YEAR)..=u64::from(MAX_YEAR)).contains(&y2)
                    && y2 >= y1
                {
                    return Some((y1, y2));
                }
            }
            i += 4;
            continue;
        }
        i += 1;
    }
    None
}

fn extract_quarter_and_fiscal_tags(low: &str) -> BTreeSet<String> {
    let mut tags = BTreeSet::new();
    let bytes = low.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] == b'q'
            && i + 1 < bytes.len()
            && matches!(bytes[i + 1], b'1'..=b'4')
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
        {
            let q = bytes[i + 1] as char;
            let rest = low[i + 2..].trim_start_matches([' ', '-', '_']);
            if let Some(y) = parse_leading_year(rest) {
                tags.insert(format!("quarter:{y}-q{q}"));
            }
        }
        if let Some(y) = parse_leading_year(&low[i..]) {
            let rest = low[i + 4..].trim_start_matches([' ', '-', '_']);
            if rest.len() >= 2
                && rest.as_bytes()[0] == b'q'
                && matches!(rest.as_bytes()[1], b'1'..=b'4')
            {
                tags.insert(format!("quarter:{y}-q{}", rest.as_bytes()[1] as char));
            }
        }
        if i + 2 <= bytes.len()
            && &low[i..i + 2] == "fy"
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
        {
            let rest = low[i + 2..].trim_start_matches([' ', '-', '_']);
            if let Some(y) = parse_leading_year(rest) {
                tags.insert(format!("fiscal:fy{y}"));
            }
        }
    }
    tags
}

fn parse_leading_year(s: &str) -> Option<u64> {
    if s.len() >= 4
        && s.as_bytes()[..4].iter().all(u8::is_ascii_digit)
        && let Ok(y) = s[..4].parse::<u64>()
        && (u64::from(MIN_YEAR)..=u64::from(MAX_YEAR)).contains(&y)
    {
        Some(y)
    } else {
        None
    }
}

fn extract_metric_dims(quants: &[ExtractedQuantity], low: &str, raw: &str) -> BTreeSet<String> {
    let mut dims = BTreeSet::new();
    for q in quants {
        match &q.value {
            NormalizedValue::Money { currency, .. } => {
                if currency != "UNKNOWN" {
                    dims.insert(format!("money:{}", currency.to_ascii_lowercase()));
                } else {
                    dims.insert("money:any".to_owned());
                }
            }
            _ => {
                if let Some(dim) = q.canonical_unit_dim {
                    dims.insert(unit_dim_slug(dim).to_owned());
                }
            }
        }
    }
    if matches_pipe_list(low, raw, PRICE_CUES) && !dims.iter().any(|d| d.starts_with("money:")) {
        dims.insert("money:any".to_owned());
    }
    if low.contains("latency")
        || low.contains("fastest")
        || raw.contains("延迟")
        || raw.contains("最快")
    {
        dims.insert("duration_ms".to_owned());
    }
    if low.contains("throughput")
        || low.contains("qps")
        || low.contains("rps")
        || raw.contains("吞吐")
    {
        dims.insert("rate_per_sec".to_owned());
    }
    if low.contains("growth")
        || low.contains("margin")
        || raw.contains("增长率")
        || raw.contains("同比")
    {
        dims.insert("percent".to_owned());
    }
    dims
}

fn unit_dim_slug(dim: UnitDim) -> &'static str {
    match dim {
        UnitDim::BytesBinary => "bytes_binary",
        UnitDim::BytesDecimal => "bytes_decimal",
        UnitDim::DurationMs => "duration_ms",
        UnitDim::Percent => "percent",
        UnitDim::RatePerSec => "rate_per_sec",
    }
}

fn normalize_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_sep = true;
    for ch in raw.trim().chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            prev_sep = false;
        } else if !prev_sep {
            out.push('_');
            prev_sep = true;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    out
}
