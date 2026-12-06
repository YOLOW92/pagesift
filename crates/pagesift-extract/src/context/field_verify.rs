//! Deterministic field-level verifier validating format, unit/currency/period, numeric value,
//! and verbatim source span offsets against verified-active [`KnowledgeUnit`] evidence.
//!
//! Any field that cannot be deterministically grounded is downgraded to `unverified` (or
//! `contradicted`) with `sanitized_value = null`, never promoting model guesses as verified facts.

use pagesift_graph::context::{ContextSearchReport, KnowledgeUnit};
use pagesift_graph::normalize_field_key;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::context::field_verify_parse::{
    ParsedQuantity, canonicalize_unit_token, check_boolean_grounding, extract_period_hint,
    extract_quantities, find_text_value_in_slice, infer_format_kind, numbers_match,
    parse_bool_value, parse_proposed_quantity, resolve_evidence_slice,
    unit_mentions_canonical_unit, unit_mentions_field, units_compatible, validate_proposed_format,
    value_as_check_string,
};

// [推导] 默认数值浮点比较相对容差 1e-6（容许定点/十进制解析末位舍入，拒绝任何实质数值偏移）
const DEFAULT_NUMERIC_REL_TOL: f64 = 1e-6;

/// Expected deterministic format category for a candidate field claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FieldFormatKind {
    Text,
    Number,
    Money,
    Percentage,
    Date,
    Url,
    Boolean,
    Identifier,
}

/// Candidate field extraction to be deterministically checked against source evidence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FieldClaimInput {
    pub field_name: String,
    pub proposed_value: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_format: Option<FieldFormatKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_unit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub numeric_tolerance_rel: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cited_unit_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cited_doc_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cited_byte_start: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cited_byte_end: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cited_excerpt: Option<String>,
    #[serde(default)]
    pub source_is_model_guess: bool,
}

/// Deterministic verification outcome for a single field claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum FieldVerificationStatus {
    Verified,
    Unverified,
    Contradicted,
}

/// Auditable verification result for one [`FieldClaimInput`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifiedFieldResult {
    pub field_name: String,
    pub status: FieldVerificationStatus,
    pub proposed_value: Value,
    /// Holds `proposed_value` ONLY when `status == Verified`; strictly `Value::Null` otherwise.
    pub sanitized_value: Value,
    pub format_ok: bool,
    pub unit_ok: bool,
    pub numeric_ok: bool,
    pub span_ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_unit_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_doc_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_byte_range: Option<(usize, usize)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_excerpt: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasons: Vec<String>,
}

/// Aggregated deterministic field verification report over a batch of candidate fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FieldVerificationReport {
    pub fields: Vec<VerifiedFieldResult>,
    pub verified_count: usize,
    pub unverified_count: usize,
    pub contradicted_count: usize,
    pub all_verified: bool,
    /// Sanitized field map where every unverified or contradicted field is downgraded to `null`.
    pub sanitized_record: Map<String, Value>,
    /// True iff deterministic checks actually ran over non-empty claims against verified evidence.
    pub is_hard_ground_truth: bool,
}

/// Verify a batch of [`FieldClaimInput`] claims against the units inside a [`ContextSearchReport`].
pub fn verify_fields_against_report(
    claims: &[FieldClaimInput],
    report: &ContextSearchReport,
) -> FieldVerificationReport {
    let units: Vec<KnowledgeUnit> = report.hits.iter().map(|h| h.unit.clone()).collect();
    verify_fields_against_units(claims, &units)
}

/// Verify a batch of [`FieldClaimInput`] claims deterministically against candidate [`KnowledgeUnit`]s.
pub fn verify_fields_against_units(
    claims: &[FieldClaimInput],
    units: &[KnowledgeUnit],
) -> FieldVerificationReport {
    let mut fields = Vec::with_capacity(claims.len());
    let mut sanitized_record = Map::with_capacity(claims.len());
    let mut verified_count = 0usize;
    let mut unverified_count = 0usize;
    let mut contradicted_count = 0usize;

    for claim in claims {
        let res = verify_field_claim(claim, units);
        match res.status {
            FieldVerificationStatus::Verified => verified_count += 1,
            FieldVerificationStatus::Unverified => unverified_count += 1,
            FieldVerificationStatus::Contradicted => contradicted_count += 1,
        }
        sanitized_record.insert(res.field_name.clone(), res.sanitized_value.clone());
        fields.push(res);
    }

    let has_active_evidence = units.iter().any(|u| u.status.is_verified_active());
    FieldVerificationReport {
        all_verified: !fields.is_empty() && verified_count == fields.len(),
        fields,
        verified_count,
        unverified_count,
        contradicted_count,
        sanitized_record,
        is_hard_ground_truth: !claims.is_empty() && has_active_evidence,
    }
}

/// Deterministically verify one [`FieldClaimInput`] against candidate [`KnowledgeUnit`] evidence.
pub fn verify_field_claim(claim: &FieldClaimInput, units: &[KnowledgeUnit]) -> VerifiedFieldResult {
    let mut reasons: Vec<String> = Vec::new();
    if claim.proposed_value.is_null() {
        reasons.push("proposed_value_null".to_owned());
        return make_downgraded(
            claim,
            FieldVerificationStatus::Unverified,
            false,
            false,
            false,
            false,
            None,
            None,
            reasons,
        );
    }

    let format_kind = claim
        .expected_format
        .unwrap_or_else(|| infer_format_kind(claim));
    let expected_unit_canon = claim
        .expected_unit
        .as_deref()
        .and_then(canonicalize_unit_token);
    let expected_period = claim.expected_unit.as_deref().and_then(extract_period_hint);

    // 1. Validate format of `proposed_value`.
    let format_ok = validate_proposed_format(
        &claim.proposed_value,
        format_kind,
        expected_unit_canon.as_deref(),
    );
    if !format_ok {
        reasons.push(format!("format_invalid:{format_kind:?}"));
        return make_downgraded(
            claim,
            FieldVerificationStatus::Unverified,
            false,
            false,
            false,
            false,
            None,
            None,
            reasons,
        );
    }

    // Check internal consistency between proposed value's unit and `expected_unit`.
    let proposed_str = value_as_check_string(&claim.proposed_value);
    let proposed_qty = parse_proposed_quantity(&claim.proposed_value, format_kind);
    if let (Some(exp_u), Some(pq)) = (expected_unit_canon.as_deref(), proposed_qty.as_ref())
        && let Some(prop_u) = pq.unit.as_deref()
        && !units_compatible(prop_u, exp_u)
    {
        reasons.push(format!("unit_mismatch:expected={exp_u},proposed={prop_u}"));
        return make_downgraded(
            claim,
            FieldVerificationStatus::Contradicted,
            true,
            false,
            false,
            false,
            None,
            None,
            reasons,
        );
    }
    if let (Some(exp_p), Some(pq)) = (expected_period, proposed_qty.as_ref())
        && let Some(prop_p) = pq.period
        && prop_p != exp_p
    {
        reasons.push(format!(
            "period_mismatch:expected={exp_p:?},proposed={prop_p:?}"
        ));
        return make_downgraded(
            claim,
            FieldVerificationStatus::Contradicted,
            true,
            false,
            false,
            false,
            None,
            None,
            reasons,
        );
    }

    // 2. Filter candidate units honoring explicit citations and verified-active status.
    let mut scoped_units: Vec<&KnowledgeUnit> = units
        .iter()
        .filter(|u| {
            if let Some(cid) = claim.cited_unit_id.as_deref()
                && u.unit_id != cid
            {
                return false;
            }
            if let Some(did) = claim.cited_doc_id.as_deref()
                && u.location.doc_id != did
            {
                return false;
            }
            true
        })
        .collect();

    if scoped_units.is_empty() {
        reasons.push(if claim.cited_unit_id.is_some() {
            "cited_unit_not_found".to_owned()
        } else if claim.cited_doc_id.is_some() {
            "cited_doc_not_found".to_owned()
        } else {
            "no_evidence_units".to_owned()
        });
        return make_downgraded(
            claim,
            FieldVerificationStatus::Unverified,
            true,
            false,
            false,
            false,
            None,
            None,
            reasons,
        );
    }

    // Sort verified-active units ahead of non-active ones; prefer units mentioning the field name.
    let norm_field = normalize_field_key(&claim.field_name);
    scoped_units.sort_by_key(|u| {
        let active_rank = u8::from(!u.status.is_verified_active());
        let field_rank = u8::from(!unit_mentions_field(u, &claim.field_name, &norm_field));
        (active_rank, field_rank, u.unit_id.as_str())
    });

    let active_units: Vec<&KnowledgeUnit> = scoped_units
        .iter()
        .copied()
        .filter(|u| u.status.is_verified_active())
        .collect();
    if active_units.is_empty() {
        reasons.push("source_unit_not_verified_active".to_owned());
        return make_downgraded(
            claim,
            FieldVerificationStatus::Unverified,
            true,
            false,
            false,
            false,
            scoped_units.first().map(|u| u.unit_id.clone()),
            scoped_units.first().map(|u| u.location.doc_id.clone()),
            reasons,
        );
    }

    // 3. Evaluate each verified-active candidate unit for span + value + unit grounding.
    let tol = claim
        .numeric_tolerance_rel
        .filter(|t| t.is_finite() && *t >= 0.0)
        .unwrap_or(DEFAULT_NUMERIC_REL_TOL);

    let mut best_contradiction: Option<VerifiedFieldResult> = None;
    let mut last_failure_reasons: Vec<String> = Vec::new();
    let mut last_span_ok = false;

    for u in active_units {
        // 3A. Resolve and validate target text slice from explicit byte offsets / excerpt.
        let (target_slice, local_base, span_ok, span_err) = match resolve_evidence_slice(u, claim) {
            Ok((slice, base)) => (slice, base, true, None),
            Err(err) => ("", 0, false, Some(err)),
        };
        if !span_ok {
            if let Some(e) = span_err {
                last_failure_reasons.push(e);
            }
            continue;
        }
        last_span_ok = true;

        let explicit_citation = claim.cited_unit_id.is_some()
            || claim.cited_byte_start.is_some()
            || claim.cited_excerpt.is_some();
        let has_field_ctx =
            explicit_citation || unit_mentions_field(u, &claim.field_name, &norm_field);

        match format_kind {
            FieldFormatKind::Money | FieldFormatKind::Number | FieldFormatKind::Percentage => {
                let Some(pq) = proposed_qty.as_ref() else {
                    last_failure_reasons.push("proposed_numeric_parse_failed".to_owned());
                    continue;
                };
                let want_unit = pq.unit.as_deref().or(expected_unit_canon.as_deref());
                let want_period = pq.period.or(expected_period);

                let extracted = extract_quantities(target_slice);
                let mut found_num_unit_mismatch: Option<String> = None;
                let mut matched_exact: Option<&ParsedQuantity> = None;

                for q in &extracted {
                    if !numbers_match(pq.value, q.value, tol) {
                        continue;
                    }
                    // Guard bare unitless numbers without explicit citation against unrelated mentions (e.g. "Building 42").
                    if want_unit.is_none() && !has_field_ctx {
                        continue;
                    }
                    if let (Some(wu), Some(su)) = (want_unit, q.unit.as_deref())
                        && !units_compatible(wu, su)
                    {
                        found_num_unit_mismatch =
                            Some(format!("unit_mismatch:source={su},proposed={wu}"));
                        continue;
                    }
                    if let (Some(wp), Some(sp)) = (want_period, q.period)
                        && wp != sp
                    {
                        found_num_unit_mismatch =
                            Some(format!("period_mismatch:source={sp:?},proposed={wp:?}"));
                        continue;
                    }
                    if let Some(wp) = want_period
                        && q.period.is_none()
                    {
                        found_num_unit_mismatch =
                            Some(format!("expected_period_missing_in_source:{wp:?}"));
                        continue;
                    }
                    if let Some(wu) = want_unit
                        && q.unit.is_none()
                        && !unit_mentions_canonical_unit(u, wu)
                    {
                        found_num_unit_mismatch =
                            Some(format!("expected_unit_missing_in_source:{wu}"));
                        continue;
                    }
                    matched_exact = Some(q);
                    break;
                }

                if let Some(q) = matched_exact {
                    let abs_start = u.location.byte_start + local_base + q.local_start;
                    let abs_end = u.location.byte_start + local_base + q.local_end;
                    let excerpt = target_slice[q.local_start..q.local_end].trim().to_owned();
                    return VerifiedFieldResult {
                        field_name: claim.field_name.clone(),
                        status: FieldVerificationStatus::Verified,
                        proposed_value: claim.proposed_value.clone(),
                        sanitized_value: claim.proposed_value.clone(),
                        format_ok: true,
                        unit_ok: true,
                        numeric_ok: true,
                        span_ok: true,
                        evidence_unit_id: Some(u.unit_id.clone()),
                        evidence_doc_id: Some(u.location.doc_id.clone()),
                        matched_byte_range: Some((abs_start, abs_end)),
                        matched_excerpt: Some(excerpt),
                        reasons: Vec::new(),
                    };
                }

                if let Some(mismatch_reason) = found_num_unit_mismatch {
                    let is_conflict = mismatch_reason.starts_with("unit_mismatch:")
                        || mismatch_reason.starts_with("period_mismatch:");
                    if is_conflict && best_contradiction.is_none() {
                        best_contradiction = Some(make_downgraded(
                            claim,
                            FieldVerificationStatus::Contradicted,
                            true,
                            false,
                            true,
                            true,
                            Some(u.unit_id.clone()),
                            Some(u.location.doc_id.clone()),
                            vec![mismatch_reason],
                        ));
                    } else {
                        last_failure_reasons.push(mismatch_reason);
                    }
                    continue;
                }

                // Check for numeric contradiction when this unit governs the field with a different number.
                if has_field_ctx && !extracted.is_empty() {
                    let has_conflicting_same_unit = extracted.iter().any(|q| {
                        let unit_aligned = match (want_unit, q.unit.as_deref()) {
                            (Some(wu), Some(su)) => units_compatible(wu, su),
                            (None, _) => true,
                            (Some(_), None) => explicit_citation,
                        };
                        unit_aligned && !numbers_match(pq.value, q.value, tol)
                    });
                    if has_conflicting_same_unit && best_contradiction.is_none() {
                        best_contradiction = Some(make_downgraded(
                            claim,
                            FieldVerificationStatus::Contradicted,
                            true,
                            true,
                            false,
                            true,
                            Some(u.unit_id.clone()),
                            Some(u.location.doc_id.clone()),
                            vec!["numeric_value_contradicted_by_source".to_owned()],
                        ));
                        continue;
                    }
                }
                last_failure_reasons.push("numeric_value_not_grounded".to_owned());
            }
            FieldFormatKind::Boolean => {
                let Some(prop_bool) = parse_bool_value(&claim.proposed_value) else {
                    last_failure_reasons.push("boolean_parse_failed".to_owned());
                    continue;
                };
                if let Some((m_start, m_end, negated)) =
                    check_boolean_grounding(target_slice, &claim.field_name, &norm_field)
                {
                    let supported = prop_bool != negated;
                    if supported {
                        let abs_start = u.location.byte_start + local_base + m_start;
                        let abs_end = u.location.byte_start + local_base + m_end;
                        return VerifiedFieldResult {
                            field_name: claim.field_name.clone(),
                            status: FieldVerificationStatus::Verified,
                            proposed_value: claim.proposed_value.clone(),
                            sanitized_value: claim.proposed_value.clone(),
                            format_ok: true,
                            unit_ok: true,
                            numeric_ok: true,
                            span_ok: true,
                            evidence_unit_id: Some(u.unit_id.clone()),
                            evidence_doc_id: Some(u.location.doc_id.clone()),
                            matched_byte_range: Some((abs_start, abs_end)),
                            matched_excerpt: Some(target_slice[m_start..m_end].to_owned()),
                            reasons: Vec::new(),
                        };
                    }
                    if best_contradiction.is_none() {
                        best_contradiction = Some(make_downgraded(
                            claim,
                            FieldVerificationStatus::Contradicted,
                            true,
                            true,
                            true,
                            true,
                            Some(u.unit_id.clone()),
                            Some(u.location.doc_id.clone()),
                            vec!["negated_in_source_context".to_owned()],
                        ));
                    }
                } else {
                    last_failure_reasons.push("boolean_field_not_grounded".to_owned());
                }
            }
            FieldFormatKind::Date
            | FieldFormatKind::Url
            | FieldFormatKind::Identifier
            | FieldFormatKind::Text => {
                let requires_field_ctx = !explicit_citation
                    && (claim.source_is_model_guess
                        || (format_kind == FieldFormatKind::Text
                            && proposed_str.trim().len() <= 12));
                if requires_field_ctx && !has_field_ctx {
                    last_failure_reasons.push(if claim.source_is_model_guess {
                        "model_guess_missing_field_context".to_owned()
                    } else {
                        "short_text_missing_field_context".to_owned()
                    });
                    continue;
                }
                if let Some((m_start, m_end)) =
                    find_text_value_in_slice(target_slice, &proposed_str, format_kind)
                {
                    let abs_start = u.location.byte_start + local_base + m_start;
                    let abs_end = u.location.byte_start + local_base + m_end;
                    return VerifiedFieldResult {
                        field_name: claim.field_name.clone(),
                        status: FieldVerificationStatus::Verified,
                        proposed_value: claim.proposed_value.clone(),
                        sanitized_value: claim.proposed_value.clone(),
                        format_ok: true,
                        unit_ok: true,
                        numeric_ok: true,
                        span_ok: true,
                        evidence_unit_id: Some(u.unit_id.clone()),
                        evidence_doc_id: Some(u.location.doc_id.clone()),
                        matched_byte_range: Some((abs_start, abs_end)),
                        matched_excerpt: Some(target_slice[m_start..m_end].to_owned()),
                        reasons: Vec::new(),
                    };
                }
                last_failure_reasons.push(if claim.source_is_model_guess {
                    "ungrounded_model_guess".to_owned()
                } else {
                    "value_not_found_in_evidence".to_owned()
                });
            }
        }
    }

    if let Some(contradicted) = best_contradiction {
        return contradicted;
    }

    if last_failure_reasons.is_empty() {
        last_failure_reasons.push(if claim.source_is_model_guess {
            "ungrounded_model_guess".to_owned()
        } else {
            "evidence_grounding_failed".to_owned()
        });
    } else {
        last_failure_reasons.sort();
        last_failure_reasons.dedup();
    }

    make_downgraded(
        claim,
        FieldVerificationStatus::Unverified,
        true,
        false,
        false,
        last_span_ok,
        None,
        None,
        last_failure_reasons,
    )
}

#[allow(clippy::too_many_arguments)]
fn make_downgraded(
    claim: &FieldClaimInput,
    status: FieldVerificationStatus,
    format_ok: bool,
    unit_ok: bool,
    numeric_ok: bool,
    span_ok: bool,
    evidence_unit_id: Option<String>,
    evidence_doc_id: Option<String>,
    reasons: Vec<String>,
) -> VerifiedFieldResult {
    VerifiedFieldResult {
        field_name: claim.field_name.clone(),
        status,
        proposed_value: claim.proposed_value.clone(),
        sanitized_value: Value::Null,
        format_ok,
        unit_ok,
        numeric_ok,
        span_ok,
        evidence_unit_id,
        evidence_doc_id,
        matched_byte_range: None,
        matched_excerpt: None,
        reasons,
    }
}
