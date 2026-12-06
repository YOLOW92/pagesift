//! Comprehensive unit tests for 1.7 Resolve deep extensions in `pagesift-extract`:
//! - Implicit set/range/category/coverage conditional dependencies (`scope_rules.rs`)
//! - Multi-step numeric chain verification & Brier/ECE calibration (`numeric_chain.rs` + `learn.rs` + `check.rs`)
//! - Adaptive counter-evidence depth & competing-hypothesis discriminating queries (`counter.rs`)
//! - Normalized `originRoot` lineage & MCS vulnerability export (`origin_export.rs`)

use pagesift_graph::context::AssetSpecStamp;
use pagesift_graph::resolve::{
    CounterHypothesis, CounterProbeKind, ProofStandard, QuantitativeMismatchKind, ResolutionState,
    ResolveCheckRequest, ResolveLearnFeedback, ScopeDomainKind,
};
use pagesift_graph::{DocNode, SourceKind, SubjectKey, SubjectKeySource, sha256_hex};

use crate::context::{ContextIndex, UnitBuildInput, extract_units_from_document};
use crate::resolve::{
    GrowthBasis, NumericChainSpec, NumericChainStatus, NumericOp, NumericOperand, NumericStep,
    NumericTolerance, ResolveLearnState, ScopeDimension, build_graph_origin_overview,
    build_origin_root_summary, build_origin_root_summary_from_revision,
    compute_adaptive_counter_depth, evaluate_scope_trigger, extract_signed_quantities,
    finalize_counter_audit_coverage, generate_discriminating_hypothesis_probes,
    plan_counter_probes, run_local_counter_probes, validate_calibration_batch,
    verify_answer_deterministic, verify_numeric_chain,
};

fn add_doc(
    idx: &mut ContextIndex,
    url: &str,
    md: &str,
    origin_root: &str,
    origin_indep: bool,
    subject_key: Option<&str>,
) {
    let ch = sha256_hex(md.as_bytes());
    let node = DocNode {
        doc_id: format!("doc_{}", &ch[..12]),
        resource_key: pagesift_graph::normalize_resource_key(url),
        requested_url: url.into(),
        final_url: url.into(),
        canonical_url: None,
        source_kind: SourceKind::Html,
        observed_at_ms: 1_770_000_000_000,
        status_code: 200,
        engine: "test".into(),
        content_hash: Some(ch),
        raw_hash: None,
        text_hash: None,
        etag: None,
        last_modified: None,
        title: None,
    };
    let sk = subject_key.map(|k| SubjectKey {
        key: k.to_owned(),
        source: SubjectKeySource::ExplicitConfig,
        raw: k.to_owned(),
    });
    let units = extract_units_from_document(&UnitBuildInput {
        doc_node: &node,
        markdown: md,
        subject_key: sk.as_ref(),
        temporal: None,
        blocks: &[],
        claims: &[],
        evidence: &[],
        origin_root,
        origin_independent: origin_indep,
        max_table_unit_tokens: 512,
    });
    idx.apply_updates(&units, &[], &AssetSpecStamp::default());
}

#[test]
fn numeric_chain_in_deterministic_check_verifies_grounded_yoy_and_refutes_errors_and_invalid_bases()
{
    let mut idx = ContextIndex::default();
    add_doc(
        &mut idx,
        "https://ir.acme.example/fy2025",
        "# Financial Results\n\nAcme reported FY2024 revenue of $80M and FY2025 revenue of $100M.\n",
        "ir.acme.example",
        true,
        Some("financial:acme"),
    );

    let mut learn = ResolveLearnState::default();

    // 1. Grounded YoY derivation from corpus operands ($80M -> $100M = +25% YoY) => Supported
    let req_ok = ResolveCheckRequest {
        answer: "Acme revenue grew 25% YoY.".into(),
        domain: Some("financial".into()),
        ..ResolveCheckRequest::default()
    };
    let c_ok = verify_answer_deterministic(&req_ok, &idx, &[], &mut learn, 1_770_000_000_000);
    assert_eq!(c_ok.state, ResolutionState::Supported, "{c_ok:?}");
    assert_eq!(c_ok.claims[0].quantitative_valid, Some(true));

    // 2. Wrong YoY calculation ($80M -> $100M claimed as 45% YoY) => Refuted
    let req_bad = ResolveCheckRequest {
        answer: "Acme revenue grew 45% YoY.".into(),
        domain: Some("financial".into()),
        ..ResolveCheckRequest::default()
    };
    let c_bad = verify_answer_deterministic(&req_bad, &idx, &[], &mut learn, 1_770_000_000_000);
    assert_eq!(c_bad.state, ResolutionState::Refuted, "{c_bad:?}");
    assert_eq!(c_bad.claims[0].quantitative_valid, Some(false));

    // 3. Zero base period growth claim => deterministically Refuted (zero_base_period_growth_undefined)
    let req_zero = ResolveCheckRequest {
        answer: "Acme AI revenue grew 100% YoY from $0 to $10M.".into(),
        ..ResolveCheckRequest::default()
    };
    let c_zero = verify_answer_deterministic(&req_zero, &idx, &[], &mut learn, 1_770_000_000_000);
    assert_eq!(c_zero.state, ResolutionState::Refuted);
    assert!(
        c_zero.claims[0]
            .reasons
            .iter()
            .any(|r| r.contains("zero_base_period_growth_undefined"))
    );

    // 4. Negative base period growth claim => deterministically Refuted
    let req_neg = ResolveCheckRequest {
        answer: "Acme net profit grew 150% YoY from -$10M to $5M.".into(),
        ..ResolveCheckRequest::default()
    };
    let c_neg = verify_answer_deterministic(&req_neg, &idx, &[], &mut learn, 1_770_000_000_000);
    assert_eq!(c_neg.state, ResolutionState::Refuted);
    assert!(
        c_neg.claims[0]
            .reasons
            .iter()
            .any(|r| r.contains("negative_base_period_growth_invalid"))
    );

    // 5. Three-step chain (Sum -> Difference -> QoQ GrowthRate) + Ratio check
    let q30 = extract_signed_quantities("$30M").remove(0);
    let q20 = extract_signed_quantities("$20M").remove(0);
    let q10 = extract_signed_quantities("$10M").remove(0);
    let q50 = extract_signed_quantities("$50M").remove(0);
    let q25pct = extract_signed_quantities("25%").remove(0);
    let chain3 = verify_numeric_chain(&NumericChainSpec {
        steps: vec![
            NumericStep {
                label: "q1_gross".into(),
                op: NumericOp::Sum,
                operands: vec![NumericOperand::Literal(q30), NumericOperand::Literal(q20)],
            },
            NumericStep {
                label: "q1_net".into(),
                op: NumericOp::Difference,
                operands: vec![NumericOperand::StepOutput(0), NumericOperand::Literal(q10)],
            },
            NumericStep {
                label: "q2_qoq".into(),
                op: NumericOp::GrowthRate {
                    basis: GrowthBasis::QoQ,
                },
                operands: vec![NumericOperand::StepOutput(1), NumericOperand::Literal(q50)],
            },
        ],
        claimed_output: q25pct,
        tolerance: NumericTolerance::default(),
    });
    assert_eq!(chain3.status, NumericChainStatus::Verified);
    assert_eq!(chain3.step_results.len(), 3);
    assert_eq!(
        chain3.quantitative_check.kind,
        QuantitativeMismatchKind::Matched
    );

    // 6. Batch Brier/ECE calibration validation helper
    let good_q = validate_calibration_batch(
        "financial:existential",
        &[0.90, 0.88, 0.12, 0.10, 0.85, 0.15],
        &[true, true, false, false, true, false],
        None,
        None,
    )
    .expect("quality");
    assert!(good_q.passed);
    let bad_q = validate_calibration_batch(
        "bad:existential",
        &[0.95, 0.95, 0.05, 0.05, 0.95, 0.05],
        &[false, false, true, true, false, true],
        None,
        None,
    )
    .expect("quality");
    assert!(!bad_q.passed);
}

#[test]
fn adaptive_counter_depth_scales_with_standard_spof_learning_budget_and_generates_discriminating_queries()
 {
    let mut idx = ContextIndex::default();
    add_doc(
        &mut idx,
        "https://vendor-a.example/pricing",
        "Plan Pro costs $99/yr for developers.",
        "vendor-a.example",
        true,
        None,
    );
    let mut cold_learn = ResolveLearnState::default();

    let c_scintilla = verify_answer_deterministic(
        &ResolveCheckRequest {
            answer: "Plan Pro costs $99/yr.".into(),
            proof_standard: ProofStandard::Scintilla,
            ..ResolveCheckRequest::default()
        },
        &idx,
        &[],
        &mut cold_learn,
        1_770_000_000_000,
    );
    let c_strict = verify_answer_deterministic(
        &ResolveCheckRequest {
            answer: "Plan Pro is the cheapest plan at $99/yr.".into(),
            proof_standard: ProofStandard::StrictUniversal,
            domain_kind: ScopeDomainKind::OpenWorld,
            ..ResolveCheckRequest::default()
        },
        &idx,
        &[],
        &mut cold_learn,
        1_770_000_000_000,
    );

    let d_scin = compute_adaptive_counter_depth(&c_scintilla, &cold_learn, 10, true, true);
    let d_strict = compute_adaptive_counter_depth(&c_strict, &cold_learn, 10, true, true);
    assert!(
        d_strict.target_network_probes > d_scin.target_network_probes,
        "StrictUniversal + OpenWorld + SPOF must demand deeper probing than Scintilla: strict={d_strict:?} scin={d_scin:?}"
    );
    assert!(d_strict.discriminating_probe_slots >= 1);

    // Budget clamping & explicit unresearched reporting
    let d_tight = compute_adaptive_counter_depth(&c_strict, &cold_learn, 1, true, true);
    assert_eq!(d_tight.target_network_probes, 1);
    assert!(
        d_tight
            .unresearched_aspects
            .iter()
            .any(|s| s.contains("network_counter_depth_truncated"))
    );

    // Warm ResolveLearnState with high counter discovery rate increases desired probing depth
    let mut hot_learn = ResolveLearnState::default();
    for _ in 0..10 {
        hot_learn.observe_feedback(&ResolveLearnFeedback {
            domain: "pricing".into(),
            claim_kind: "Existential".into(),
            raw_score: 0.8,
            grounded_supported: true,
            is_hard_ground_truth: true,
            counter_probe_kind: Some(CounterProbeKind::OfficialErrataOrUpdate),
            counter_found: Some(true),
            verifier_version: None,
        });
    }
    let d_hot = compute_adaptive_counter_depth(&c_scintilla, &hot_learn, 10, true, true);
    assert!(
        d_hot.desired_network_probes > d_scin.desired_network_probes,
        "high learned discovery rate must raise desired probe depth: hot={d_hot:?} cold={d_scin:?}"
    );

    // Competing hypothesis discriminating queries
    let plans = plan_counter_probes(&c_strict, &hot_learn);
    assert!(
        plans
            .iter()
            .any(|p| p.kind == CounterProbeKind::CompetingHypothesis),
        "strict/scope-sensitive conclusion must include CompetingHypothesis probe"
    );

    let synth_hyp = CounterHypothesis {
        hypothesis_id: "chyp_test1".into(),
        claim_id: c_strict.claims[0].claim.claim_id.clone(),
        description: "annual enterprise discount bundle excludes starter tier".into(),
        supporting_roots: vec!["audit.example".into()],
        evidence: Vec::new(),
    };
    let discrim = generate_discriminating_hypothesis_probes(&c_strict, &[synth_hyp], 2);
    assert_eq!(discrim.len(), 1);
    assert_eq!(discrim[0].kind, CounterProbeKind::CompetingHypothesis);
    assert!(discrim[0].query.contains("versus"));

    // Finalized coverage statement reports both searched coverage and unresearched aspects
    let mut c_clean = c_scintilla.clone();
    let clean_plans = plan_counter_probes(&c_clean, &cold_learn);
    let mut audit = run_local_counter_probes(&mut c_clean, &clean_plans, &idx, None, false);
    let d_offline = compute_adaptive_counter_depth(&c_clean, &cold_learn, 4, false, false);
    finalize_counter_audit_coverage(&mut audit, &d_offline, 0);
    assert!(audit.coverage_statement.contains("absence_is_not_proof"));
    assert!(audit.coverage_statement.contains("coverage[local="));
    assert!(audit.coverage_statement.contains("unresearched=["));
    assert!(
        audit
            .coverage_statement
            .contains("external_network_acquisition_disabled")
    );
}

#[test]
fn origin_export_folds_reprints_computes_mcs_vulnerability_and_aligns_mesh_fields() {
    let mut idx = ContextIndex::default();
    add_doc(
        &mut idx,
        "https://vendor-a.example/pricing",
        "Plan Pro costs $99/yr for developer teams.",
        "vendor-a.example",
        true,
        None,
    );
    // Syndicated reprint pointing back to vendor-a.example
    add_doc(
        &mut idx,
        "https://reprint-blog.example/post",
        "Plan Pro costs $99/yr for developer teams.",
        "vendor-a.example",
        false,
        None,
    );

    let mut learn = ResolveLearnState::default();
    let c_spof = verify_answer_deterministic(
        &ResolveCheckRequest {
            answer: "Plan Pro costs $99/yr.".into(),
            conclusion_id: Some("c_single_root".into()),
            ..ResolveCheckRequest::default()
        },
        &idx,
        &[],
        &mut learn,
        1_770_000_000_000,
    );

    let summary = build_origin_root_summary(&c_spof);
    assert_eq!(summary.independent_origin_roots, vec!["vendor-a.example"]);
    assert!(
        summary.collapsed_origin_roots >= 1,
        "reprint must be counted as collapsed: {summary:?}"
    );
    assert_eq!(summary.spof_origin_roots, vec!["vendor-a.example"]);
    let vuln = summary
        .root_vulnerabilities
        .iter()
        .find(|v| v.origin_root_key == "vendor-a.example")
        .expect("root vulnerability");
    assert!(vuln.is_single_point_of_failure);
    assert_eq!(vuln.min_cut_set_order, Some(1));
    assert_eq!(vuln.vulnerability_tier, "critical_spof");
    assert!(vuln.structural_criticality >= 0.99);

    // Verify non-transitive ForwardedProvenance trust tier never amplifies mirror
    let entry = summary
        .origin_root_entries
        .iter()
        .find(|e| e.origin_root_key == "vendor-a.example")
        .expect("origin entry");
    let fwd = entry
        .forwarded_provenance
        .iter()
        .find(|f| f.forwarder_node.is_some())
        .expect("mirror forwarded provenance");
    assert_eq!(fwd.origin_node, "vendor-a.example");
    assert!(fwd.effective_trust_tier <= fwd.origin_trust_tier);
    assert!(fwd.effective_trust_tier <= fwd.forwarder_trust_tier);

    // Revision export matches live record export
    let rev_summary = build_origin_root_summary_from_revision(&c_spof.to_revision());
    assert_eq!(
        rev_summary.independent_origin_roots,
        summary.independent_origin_roots
    );
    assert_eq!(rev_summary.spof_origin_roots, summary.spof_origin_roots);

    // Add second independent source -> root vulnerability drops from critical_spof (order 1) to elevated (order 2)!
    add_doc(
        &mut idx,
        "https://independent-audit.example/pricing-review",
        "Independent audit confirmed Plan Pro costs $99/yr for developer teams.",
        "independent-audit.example",
        true,
        None,
    );
    let c_redundant = verify_answer_deterministic(
        &ResolveCheckRequest {
            answer: "Plan Pro costs $99/yr.".into(),
            conclusion_id: Some("c_two_roots".into()),
            ..ResolveCheckRequest::default()
        },
        &idx,
        &[],
        &mut learn,
        1_770_000_000_000,
    );
    let sum2 = build_origin_root_summary(&c_redundant);
    assert_eq!(sum2.independent_origin_roots.len(), 2);
    assert!(sum2.spof_origin_roots.is_empty());
    assert!(
        sum2.root_vulnerabilities
            .iter()
            .all(|v| v.min_cut_set_order == Some(2) && v.vulnerability_tier == "elevated")
    );

    // Graph-wide overview exposes shared fan-in and SPOF concentration
    let overview = build_graph_origin_overview(&[c_spof, c_redundant]);
    assert_eq!(overview.independent_origin_roots.len(), 2);
    assert_eq!(
        overview.shared_origin_root_fanin["vendor-a.example"].len(),
        2
    );
    assert_eq!(
        overview.shared_spof_roots["vendor-a.example"],
        vec!["c_single_root"]
    );
    assert_eq!(
        overview.highest_risk_roots[0].origin_root_key,
        "vendor-a.example"
    );

    // Also verify ScopeDependency cross-range matching for quarter + fiscal tags
    let c_range = verify_answer_deterministic(
        &ResolveCheckRequest {
            answer: "In Q1 2025 through Q4 2025, all vendor plans stayed below $150/yr.".into(),
            source_ids: vec!["mkt".into()],
            ..ResolveCheckRequest::default()
        },
        &idx,
        &[],
        &mut learn,
        1_770_000_000_000,
    );
    let mut new_idx = ContextIndex::default();
    add_doc(
        &mut new_idx,
        "https://newco.example/q1-2025",
        "In Q1 2025, NewCo introduced a vendor plan priced at $199/yr.",
        "newco.example",
        true,
        Some("pricing:newco"),
    );
    let u_new = new_idx.units.values().next().unwrap();
    let trigger = evaluate_scope_trigger(&c_range.scope, "mkt", u_new);
    assert!(trigger.triggered);
    assert!(trigger.matched_dimensions.contains(&ScopeDimension::Range));
    assert!(trigger.matched_dimensions.contains(&ScopeDimension::Set));
    assert!(
        trigger
            .matched_dimensions
            .contains(&ScopeDimension::Category)
    );
}

#[test]
fn scope_rules_emit_dual_predicates_detect_new_entities_and_preserve_existential_cutoff() {
    use crate::resolve::{build_scope_dependency, decompose_claims};
    use pagesift_graph::context::TableStructureMeta;

    let mut idx = ContextIndex::default();
    add_doc(
        &mut idx,
        "https://cloud-a.example/plans",
        "# Pricing\n\n| Plan | Annual Price |\n|---|---|\n| CloudA Pro | $99/yr |\n",
        "cloud-a.example",
        true,
        Some("pricing:clouda"),
    );

    let req = ResolveCheckRequest {
        answer: "Between 2024 and 2026, all cloud vendor plans under $100/yr include encryption."
            .into(),
        domain: Some("pricing".into()),
        source_ids: vec!["cloud-src".into()],
        ..ResolveCheckRequest::default()
    };
    let mut learn = ResolveLearnState::default();
    let conc = verify_answer_deterministic(&req, &idx, &[], &mut learn, 1_770_000_000_000);
    assert!(conc.scope.has_negative_or_universal_dependency);
    assert!(
        conc.scope
            .scope_predicates
            .contains(&"scope_category:pricing".to_owned())
    );
    assert!(
        conc.scope
            .scope_predicates
            .contains(&"scope_range:year:2025".to_owned())
    );
    assert!(
        conc.scope
            .scope_predicates
            .contains(&"scope_range:metric:money:usd".to_owned())
    );
    assert!(
        conc.scope
            .scope_predicates
            .contains(&"scope_set:plan".to_owned())
    );
    assert!(
        conc.scope
            .scope_predicates
            .contains(&"scope_set:vendor".to_owned())
    );
    assert!(
        conc.scope
            .scope_predicates
            .iter()
            .any(|p| p.starts_with("scope_coverage:"))
    );

    let mut new_idx = ContextIndex::default();
    add_doc(
        &mut new_idx,
        "https://novadb.example/plans",
        "In 2025, NovaDB launched a new vendor plan at $49/yr excluding encryption.",
        "novadb.example",
        true,
        Some("pricing:novadb"),
    );
    let mut u_new = new_idx.units.values().next().unwrap().clone();
    u_new.location.table_meta = Some(TableStructureMeta {
        caption: None,
        headers: vec!["Plan".into(), "Annual Price".into()],
        row_count: 1,
        col_count: 2,
        is_slice: false,
    });
    let hit = evaluate_scope_trigger(&conc.scope, "cloud-src", &u_new);
    assert!(hit.triggered);
    assert!(hit.matched_dimensions.contains(&ScopeDimension::Category));
    assert!(hit.matched_dimensions.contains(&ScopeDimension::Range));
    assert!(hit.matched_dimensions.contains(&ScopeDimension::Set));
    assert!(hit.matched_dimensions.contains(&ScopeDimension::Coverage));
    assert!(hit.new_entities.iter().any(|e| e.contains("novadb")));

    let cross = evaluate_scope_trigger(&conc.scope, "other-src", &u_new);
    assert!(!cross.triggered);

    // Plain existential fact MUST NOT attach broad scope_* predicates
    let plain_req = ResolveCheckRequest {
        answer: "Plan Pro costs $99/yr.".into(),
        source_ids: vec!["market".into()],
        ..ResolveCheckRequest::default()
    };
    let plain_claim = decompose_claims(&plain_req.answer, &[]).remove(0);
    let plain_verdict =
        verify_answer_deterministic(&plain_req, &idx, &[], &mut learn, 1_770_000_000_000);
    let _ = plain_claim;
    let plain_scope = build_scope_dependency(&plain_req, &plain_verdict.claims, &idx);
    assert!(!plain_scope.has_negative_or_universal_dependency);
    assert_eq!(
        plain_scope.scope_predicates,
        vec!["source:market".to_owned()]
    );
}

#[test]
fn numeric_chain_checks_currency_period_unit_diff_and_learn_brier_ece_gate() {
    use crate::resolve::{
        MAX_ALLOWED_CALIB_BRIER, MAX_ALLOWED_CALIB_ECE, predict_calibrated_support,
        verify_claim_numeric_derivation,
    };

    // Currency mismatch in sum
    let cur = verify_claim_numeric_derivation("Total cost is $150 ($100 + €50).", &[])
        .expect("currency mismatch detected");
    assert_eq!(cur.status, NumericChainStatus::UnitOrCurrencyMismatch);

    // Billing period mismatch in difference
    let per = verify_claim_numeric_derivation("Net savings of $0/mo ($99/mo - $99/yr).", &[])
        .expect("period mismatch detected");
    assert_eq!(per.status, NumericChainStatus::BillingPeriodMismatch);

    // Cross-unit same-dimension difference (1 s - 250 ms = 750 ms)
    let unit_ok =
        verify_claim_numeric_derivation("Latency was reduced by 750 ms from 1 s to 250 ms.", &[])
            .expect("unit diff detected");
    assert_eq!(unit_ok.status, NumericChainStatus::Verified);

    // Ratio multiple check
    let ratio_ok =
        verify_claim_numeric_derivation("Engine A is 2.5x faster (1000 ms vs 400 ms).", &[])
            .expect("ratio detected");
    assert_eq!(ratio_ok.status, NumericChainStatus::Verified);

    // ResolveLearnState::predict domain isolation + Brier/ECE gate
    let mut st = ResolveLearnState::default();
    for i in 0..24 {
        let s = if i % 2 == 0 { 0.88 } else { 0.20 };
        let y = i % 2 == 0;
        st.observe_feedback(&ResolveLearnFeedback {
            domain: "pricing".into(),
            claim_kind: "Existential".into(),
            raw_score: s,
            grounded_supported: y,
            is_hard_ground_truth: true,
            counter_probe_kind: None,
            counter_found: None,
            verifier_version: None,
        });
    }
    let good = predict_calibrated_support(&mut st, "pricing", "Existential", 0.88, true);
    assert!(good.probability.is_some());
    assert!(good.brier_score.unwrap() <= MAX_ALLOWED_CALIB_BRIER);
    assert!(good.ece.unwrap() <= MAX_ALLOWED_CALIB_ECE);

    // Noisy 50/50 bucket at identical raw score -> Brier ~0.25 -> abstains cleanly!
    for i in 0..24 {
        st.observe_feedback(&ResolveLearnFeedback {
            domain: "noisy".into(),
            claim_kind: "Existential".into(),
            raw_score: 0.80,
            grounded_supported: i % 2 == 0,
            is_hard_ground_truth: true,
            counter_probe_kind: None,
            counter_found: None,
            verifier_version: None,
        });
    }
    let noisy = predict_calibrated_support(&mut st, "noisy", "Existential", 0.80, true);
    assert!(noisy.probability.is_none());
    assert!(
        noisy
            .abstain_reason
            .as_deref()
            .is_some_and(|r| r.contains("calibration_gate_failed"))
    );
}

#[test]
fn numeric_parse_guards_against_sum_cannibalization_cross_dim_reverse_order_and_cjk_minus() {
    use crate::resolve::verify_claim_numeric_derivation;

    // 2a: Sum self-cannibalization guard — evidence stating both total ($150M) and components ($90M + $60M)
    let mut idx = ContextIndex::default();
    add_doc(
        &mut idx,
        "https://ir.example/total",
        "Total revenue was $150M, comprising $90M cloud and $60M enterprise.",
        "ir.example",
        true,
        None,
    );
    let mut learn = ResolveLearnState::default();
    let c_sum = verify_answer_deterministic(
        &ResolveCheckRequest {
            answer: "Total revenue was $150M.".into(),
            ..ResolveCheckRequest::default()
        },
        &idx,
        &[],
        &mut learn,
        1_770_000_000_000,
    );
    assert_eq!(
        c_sum.state,
        ResolutionState::Supported,
        "explicit total + components must NEVER self-cannibalize into Refuted: {c_sum:?}"
    );

    // 2b-i: Unrelated multi-dimension evidence ($20/mo and 100 GB) must NOT falsely trigger UnitOrCurrencyMismatch
    let cross_dim = verify_claim_numeric_derivation(
        "Usage growth was 20% YoY.",
        &["Plan costs $20/mo and includes 100 GB storage."],
    );
    assert!(
        cross_dim.is_none(),
        "unrelated multi-dimension evidence must not fabricate mismatch: {cross_dim:?}"
    );

    // 2b-ii: Reverse English phrasing ("to $100M from $80M") must compute +25%, NOT -20%
    let rev_phrase =
        verify_claim_numeric_derivation("Revenue grew 25% YoY to $100M from $80M.", &[])
            .expect("growth detected");
    assert_eq!(
        rev_phrase.status,
        NumericChainStatus::Verified,
        "{rev_phrase:?}"
    );

    // 2b-iii: Reverse chronological order in English & CJK evidence (exercises UTF-8 char-boundary safety around years)
    let rev_ev = verify_claim_numeric_derivation(
        "Acme revenue grew 25% YoY.",
        &["In 2025 Acme revenue reached $100M, up from $80M in 2024."],
    )
    .expect("chronological pair detected");
    assert_eq!(rev_ev.status, NumericChainStatus::Verified, "{rev_ev:?}");

    let rev_cjk =
        verify_claim_numeric_derivation("2025年营收达到$100M，2024年为$80M，同比增长25%。", &[])
            .expect("CJK reverse chronological growth detected");
    assert_eq!(rev_cjk.status, NumericChainStatus::Verified, "{rev_cjk:?}");

    // 2c: CJK glued negative sign + currency-first `$-10M` MUST trigger InvalidBasePeriod (never bypass!)
    for bad_case in [
        "基期利润为-$10M，增长到$20M，同比增长300%。",
        "从-$10M增至$20M，同比增幅300%。",
        "Net income grew 200% YoY from $-10M to $10M.",
    ] {
        let res = verify_claim_numeric_derivation(bad_case, &[])
            .unwrap_or_else(|| panic!("expected detection for: {bad_case}"));
        assert_eq!(
            res.status,
            NumericChainStatus::InvalidBasePeriod,
            "negative base must be blocked for '{bad_case}': {res:?}"
        );
    }
}

#[test]
fn price_and_unit_tokens_never_become_entity_anchors_and_price_change_is_refuted() {
    use crate::context::analyze_text;
    use crate::resolve::decompose_claims;

    // Sentence-ending `.`/`!`/`?`, decimal currencies, and numeric+unit tokens must not enter `exact_symbols`
    // or `sym:` entity anchors, while real dotted identifiers remain preserved.
    let lex = analyze_text(
        "Plan Pro costs $99/yr. Decimal tier costs $99.99/yr! Latency is 12.5ms? See pagesift.toml and std.io.read.",
    );
    assert!(!lex.exact_symbols.contains("$99/yr"));
    assert!(!lex.exact_symbols.contains("$99/yr."));
    assert!(!lex.exact_symbols.contains("$99.99/yr"));
    assert!(!lex.exact_symbols.contains("12.5ms"));
    assert!(lex.exact_symbols.contains("pagesift.toml"));
    assert!(lex.exact_symbols.contains("std.io.read"));

    for claim_text in [
        "Plan Pro costs $99/yr.",
        "Plan Pro costs $99.99/yr.",
        "Plan Pro latency is 12.5ms.",
    ] {
        let claims = decompose_claims(claim_text, &[]);
        assert_eq!(claims.len(), 1);
        assert!(
            !claims[0]
                .entity_anchors
                .iter()
                .any(|a| a.starts_with("sym:")),
            "quantity token leaked into sym: anchors for '{claim_text}': {:?}",
            claims[0].entity_anchors
        );
    }

    // Price change from `$99/yr.` / `$99.99/yr` to `$149/yr.` MUST evaluate to `Refuted`, never `Insufficient`.
    let mut idx = ContextIndex::default();
    add_doc(
        &mut idx,
        "https://vendor.example/pricing",
        "# Pricing\n\nPlan Pro costs $149/yr.\n",
        "vendor.example",
        true,
        None,
    );
    let mut learn = ResolveLearnState::default();
    for answer in ["Plan Pro costs $99/yr.", "Plan Pro costs $99.99/yr."] {
        let conclusion = verify_answer_deterministic(
            &ResolveCheckRequest {
                answer: answer.to_owned(),
                ..ResolveCheckRequest::default()
            },
            &idx,
            &[],
            &mut learn,
            1_770_000_000_000,
        );
        assert_eq!(
            conclusion.state,
            ResolutionState::Refuted,
            "price change to $149/yr. must refute '{answer}', got {conclusion:?}"
        );
    }
}
