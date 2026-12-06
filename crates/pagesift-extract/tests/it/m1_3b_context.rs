use pagesift_extract::classifier::{PageType, classify, extract_features};
use pagesift_extract::context::{
    ContextIndex, ContextLearnState, compile_context_pack, reconcile_resource_units,
};
use pagesift_extract::{
    extract_structured, extract_structured_dom, extract_structured_with_evidence,
    extract_structured_with_evidence_dom,
};
use pagesift_graph::ObservationOutcome;
use pagesift_graph::context::{
    AssetKind, AssetSpecStamp, ContextPackRequest, ContextSearchHit, ContextSearchReport,
    KnowledgeUnit, MaintenanceMode, PackOrdering, PackSelector, SearchDimensionScores,
    UnitChangeKind, UnitKind, UnitLineage, UnitLineageKind, UnitLocation, UnitMatchMode,
    UnitStatus, ValidityStatus,
};
use pagesift_graph::model::SourceKind;
use pagesift_graph::sha256_hex;
use pagesift_html::Html;

fn make_unit(
    doc_id: &str,
    heading: &str,
    text: &str,
    byte_start: usize,
    tokens: usize,
) -> KnowledgeUnit {
    let content_hash = format!("uch_{}", &sha256_hex(text.as_bytes())[..16]);
    let unit_id = KnowledgeUnit::mint_unit_id(
        "https://example.com/guide",
        UnitKind::Paragraph,
        heading,
        &content_hash,
        byte_start,
    );
    let revision_id = KnowledgeUnit::compute_revision_id(&unit_id, &content_hash, &[], None);
    KnowledgeUnit {
        unit_id,
        revision_id,
        content_hash,
        kind: UnitKind::Paragraph,
        text: text.to_owned(),
        tokens,
        subject_key: None,
        entity_anchors: Vec::new(),
        has_negation_or_qualifier: false,
        has_units_or_currency: false,
        location: UnitLocation {
            doc_id: doc_id.to_owned(),
            resource_key: "https://example.com/guide".to_owned(),
            source_url: "https://example.com/guide".to_owned(),
            source_kind: SourceKind::Html,
            block_ids: vec![format!("{doc_id}#b{byte_start}")],
            byte_start,
            byte_end: byte_start + text.len(),
            page_number: None,
            heading_path: vec![heading.to_owned()],
            code_language: None,
            table_meta: None,
        },
        lineage: UnitLineage::created(),
        status: UnitStatus::Active,
        temporal: None,
        origin_root: "https://example.com/guide".to_owned(),
        origin_independent: true,
        claim_ids: Vec::new(),
        evidence_spans: Vec::new(),
        observed_at_ms: 1_700_000_000_000,
    }
}

#[test]
fn yolowhtml_has_body_meta_pruning_and_dom_reuse_parity() {
    let head_only_html = r#"<!doctype html>
<html>
<head>
  <title>Head Meta Page</title>
  <meta property="og:title" content="Head OG Title" />
  <meta name="description" content="Concise head description" />
  <script type="application/ld+json">
    {"@context":"https://schema.org","@type":"Article","headline":"Head JSON Headline"}
  </script>
</head>
<body>
  <article>
    <p>Paragraph one with technical content.</p>
    <p>Paragraph two with benchmark measurements.</p>
    <p>Paragraph three with additional details.</p>
    <pre><code>fn main() { println!("hello"); }</code></pre>
    <pre><code>let x = 42;</code></pre>
  </article>
</body>
</html>"#;

    let dom_head_only = Html::parse(head_only_html);
    assert!(
        !dom_head_only.has_body_meta(),
        "head-only metadata document should allow body pruning"
    );
    assert_eq!(
        extract_structured_dom(&dom_head_only),
        extract_structured(head_only_html)
    );
    let ev_dom =
        extract_structured_with_evidence_dom(&dom_head_only, Some("https://example.com/docs/a"));
    let ev_str =
        extract_structured_with_evidence(head_only_html, Some("https://example.com/docs/a"));
    assert_eq!(ev_dom.data, ev_str.data);
    assert_eq!(ev_dom.traces.len(), ev_str.traces.len());
    assert!(
        ev_dom
            .data
            .json_ld
            .iter()
            .any(|v| v["headline"] == "Head JSON Headline")
    );

    let feat = extract_features(&dom_head_only, Some("https://example.com/docs/a"));
    assert_eq!(feat.url_hint, Some(PageType::Documentation));
    assert_eq!(classify(&dom_head_only, None), PageType::Documentation);

    let body_meta_html = r#"<!doctype html>
<html>
<head><title>Body Meta Page</title></head>
<body>
  <meta property="og:site_name" content="BodySite" />
  <script type="application/ld+json">
    {"@context":"https://schema.org","@type":"Product","name":"Widget Pro"}
  </script>
  <p>Main product overview.</p>
</body>
</html>"#;
    let dom_body_meta = Html::parse(body_meta_html);
    assert!(
        dom_body_meta.has_body_meta(),
        "body <meta>/<script> must set has_body_meta()"
    );
    let body_structured = extract_structured_dom(&dom_body_meta);
    assert_eq!(
        body_structured
            .opengraph
            .get("og:site_name")
            .and_then(|v| v.as_str()),
        Some("BodySite")
    );
    assert!(
        body_structured
            .json_ld
            .iter()
            .any(|v| v["name"] == "Widget Pro")
    );
}

#[test]
fn symmetric_ambiguous_contract_marks_both_duplicates_and_many_to_one() {
    let old_text = "Cluster ingress throughput sustains forty thousand requests per second under strict memory limits across worker nodes.";
    let old_u = make_unit("doc_1", "Throughput", old_text, 0, 18);

    // 1-to-2 duplicate rewritten copies (slightly rewritten so Stage 1A/1B exact-hash does not match)
    let dup1 = make_unit(
        "doc_2",
        "Throughput",
        "Cluster ingress throughput sustains forty thousand requests per second under strict memory limits across worker nodes Alpha.",
        0,
        19,
    );
    let dup2 = make_unit(
        "doc_2",
        "Throughput",
        "Cluster ingress throughput sustains forty thousand requests per second under strict memory limits across worker nodes Beta.",
        200,
        19,
    );

    for mode in [UnitMatchMode::BoundedUot, UnitMatchMode::GreedyDice] {
        let res = reconcile_resource_units(
            std::slice::from_ref(&old_u),
            vec![dup1.clone(), dup2.clone()],
            &ObservationOutcome::VerifiedContent,
            false,
            1_700_000_010_000,
            mode,
        );
        assert_eq!(res.live_units.len(), 2);
        for u in &res.live_units {
            assert_eq!(
                u.lineage.relation,
                UnitLineageKind::Ambiguous,
                "mode={mode:?}: both duplicate units must carry relation=Ambiguous"
            );
            assert_eq!(
                serde_json::to_value(u.lineage.relation).unwrap(),
                serde_json::json!("ambiguous")
            );
            assert!(
                u.lineage.ambiguous,
                "mode={mode:?}: both duplicate units must have lineage.ambiguous=true"
            );
            assert_ne!(
                u.unit_id, old_u.unit_id,
                "mode={mode:?}: ambiguous duplicates must not inherit parent unit_id"
            );
            assert_eq!(u.lineage.parent_unit_ids, vec![old_u.unit_id.clone()]);
        }

        let amb_transitions: Vec<_> = res
            .transitions
            .iter()
            .filter(|t| t.change_kind == UnitChangeKind::AmbiguousLineage)
            .collect();
        assert_eq!(
            amb_transitions.len(),
            2,
            "mode={mode:?}: both duplicate units must emit AmbiguousLineage transitions"
        );
        for tr in amb_transitions {
            assert!(
                tr.reason
                    .as_deref()
                    .is_some_and(|r| r.contains("ambiguous")),
                "transition reason must contain 'ambiguous': {:?}",
                tr.reason
            );
            assert_eq!(tr.parent_unit_ids, vec![old_u.unit_id.clone()]);
        }
    }

    // Many-to-1 competing old units -> 1 new unit
    let old_a = make_unit(
        "doc_1",
        "Limits",
        "Rate limiter permits fifty requests per minute per tenant workspace.",
        0,
        11,
    );
    let old_b = make_unit(
        "doc_1",
        "Limits",
        "Rate limiter permits fifty requests per minute per tenant account.",
        100,
        11,
    );
    let merged_amb = make_unit(
        "doc_2",
        "Limits",
        "Rate limiter permits fifty requests per minute per tenant profile.",
        0,
        11,
    );

    let many_to_one = reconcile_resource_units(
        &[old_a.clone(), old_b.clone()],
        vec![merged_amb],
        &ObservationOutcome::VerifiedContent,
        false,
        1_700_000_020_000,
        UnitMatchMode::BoundedUot,
    );
    assert_eq!(many_to_one.live_units.len(), 1);
    let u = &many_to_one.live_units[0];
    assert_eq!(u.lineage.relation, UnitLineageKind::Ambiguous);
    assert!(u.lineage.ambiguous);
    assert_eq!(u.lineage.parent_unit_ids.len(), 2);
    assert!(
        many_to_one
            .transitions
            .iter()
            .any(|t| t.change_kind == UnitChangeKind::AmbiguousLineage
                && t.reason.as_deref().is_some_and(|r| r.contains("ambiguous")))
    );

    // True complementary split must still resolve as SplitFrom (not falsely marked Ambiguous)
    let split_parent = make_unit(
        "doc_1",
        "Architecture",
        "Parser tokenizes incoming HTML documents cleanly. Scheduler distributes crawl requests fairly across hosts.",
        0,
        16,
    );
    let split_c1 = make_unit(
        "doc_2",
        "Architecture",
        "Parser tokenizes incoming HTML documents cleanly using zero-copy streaming buffers and strict validation.",
        0,
        15,
    );
    let split_c2 = make_unit(
        "doc_2",
        "Architecture",
        "Scheduler distributes crawl requests fairly across hosts via adaptive latency-aware waterfill queues.",
        110,
        15,
    );
    let split_res = reconcile_resource_units(
        &[split_parent],
        vec![split_c1, split_c2],
        &ObservationOutcome::VerifiedContent,
        false,
        1_700_000_030_000,
        UnitMatchMode::BoundedUot,
    );
    assert!(
        split_res
            .live_units
            .iter()
            .all(|lu| lu.lineage.relation == UnitLineageKind::SplitFrom && !lu.lineage.ambiguous),
        "complementary split must remain SplitFrom"
    );

    // ContextPack header output for ambiguous units must include `| lineage:ambiguous`
    let amb_unit = u.clone();
    let report = ContextSearchReport {
        query: "rate limiter".to_owned(),
        hits: vec![ContextSearchHit {
            unit: amb_unit,
            rank_score: 0.9,
            dimensions: SearchDimensionScores::default(),
            validity_status: ValidityStatus::ValidAtTarget,
            matched_terms: vec!["rate".to_owned()],
            matched_strategies: vec!["lexical_bm25".to_owned()],
            conflict_counterpart: false,
        }],
        dimensions: SearchDimensionScores::default(),
        independent_source_count: 1,
        origin_roots: vec!["https://example.com/guide".to_owned()],
        conflicts: Vec::new(),
        fact_clusters: Vec::new(),
        strategies_used: vec!["lexical_bm25".to_owned()],
        visibilities: Vec::new(),
        learn_applied: false,
        warnings: Vec::new(),
    };
    let mut pack_req = ContextPackRequest::default();
    pack_req.search.query = "rate limiter".to_owned();
    pack_req.budget_tokens = 256;
    pack_req.selector = PackSelector::TopKGreedy;
    pack_req.ordering = PackOrdering::ScoreDescending;
    let pack = compile_context_pack(&pack_req, &report, 10);
    assert!(
        pack.compiled_context.contains(" | lineage:ambiguous"),
        "compiled pack must surface ambiguous lineage marker: {}",
        pack.compiled_context
    );
    assert!(pack.total_tokens <= pack.effective_budget_tokens);

    // Ensure ContextLearnState import stays wired cleanly
    let _learn = ContextLearnState::default();
}

#[test]
fn asset_spec_stamp_granular_invalidation_avoids_lexical_rebuild_on_model_change() {
    let spec_v1 = AssetSpecStamp::default();
    let mut index = ContextIndex::new(spec_v1.clone());

    let u1 = make_unit(
        "doc_1",
        "Pricing",
        "Enterprise tier costs ninety nine dollars per seat monthly.",
        0,
        10,
    );
    let u2 = make_unit(
        "doc_1",
        "SLA",
        "Uptime SLA guarantees ninety nine point nine percent availability.",
        100,
        10,
    );

    let init = index.apply_updates(&[u1.clone(), u2.clone()], &[], &spec_v1);
    assert!(matches!(init.mode, MaintenanceMode::FullRebuild { .. }));
    index.register_derived_asset_deps(
        &u1,
        &[
            AssetKind::Embedding,
            AssetKind::Summary,
            AssetKind::FieldExtraction,
            AssetKind::PackCache,
        ],
        &spec_v1,
    );

    // Model-only change must NOT trigger FullRebuild of LexicalIndex/StructureIndex
    let mut spec_model_v2 = spec_v1.clone();
    spec_model_v2.model_id = "embed-model-v2".to_owned();
    let model_summary = index.apply_updates(&[], &[], &spec_model_v2);
    assert_eq!(
        model_summary.mode,
        MaintenanceMode::Incremental,
        "model_id-only change must stay Incremental and avoid FullRebuild"
    );
    assert!(
        !model_summary.invalidated_assets.iter().any(|inv| matches!(
            inv.asset_kind,
            AssetKind::LexicalIndex
                | AssetKind::StructureIndex
                | AssetKind::GraphIndex
                | AssetKind::SemanticSketch
        )),
        "core local indexes must not be invalidated on model_id-only change: {:?}",
        model_summary.invalidated_assets
    );
    for expected_kind in [
        AssetKind::Embedding,
        AssetKind::Summary,
        AssetKind::FieldExtraction,
        AssetKind::PackCache,
    ] {
        assert!(
            model_summary
                .invalidated_assets
                .iter()
                .any(|inv| inv.unit_id == u1.unit_id
                    && inv.asset_kind == expected_kind
                    && inv.reason == "model_id_changed"),
            "missing model invalidation for {expected_kind:?}: {:?}",
            model_summary.invalidated_assets
        );
    }
    assert!(model_summary.reused_asset_count >= 8);

    // Re-register derived assets under model_v2 and move u1's location (same content_hash)
    index.register_derived_asset_deps(
        &u1,
        &[
            AssetKind::Embedding,
            AssetKind::FieldExtraction,
            AssetKind::PackCache,
        ],
        &spec_model_v2,
    );
    let mut u1_relocated = u1.clone();
    u1_relocated.location.heading_path = vec!["Billing".to_owned()];
    u1_relocated.location.byte_start = 320;
    u1_relocated.location.byte_end = 320 + u1_relocated.text.len();
    let loc_summary = index.apply_updates(&[u1_relocated], &[], &spec_model_v2);
    assert_eq!(loc_summary.mode, MaintenanceMode::Incremental);
    assert!(
        !loc_summary.invalidated_assets.iter().any(|inv| matches!(
            inv.asset_kind,
            AssetKind::LexicalIndex | AssetKind::SemanticSketch | AssetKind::Embedding
        )),
        "pure relocation must keep LexicalIndex/SemanticSketch/Embedding valid: {:?}",
        loc_summary.invalidated_assets
    );
    assert!(
        loc_summary
            .invalidated_assets
            .iter()
            .any(|inv| inv.asset_kind == AssetKind::StructureIndex
                && inv.reason == "location_or_structure_changed")
    );
    assert!(
        loc_summary
            .invalidated_assets
            .iter()
            .any(|inv| inv.asset_kind == AssetKind::FieldExtraction
                && inv.reason == "location_or_structure_changed")
    );

    // Tokenizer version change MUST trigger FullRebuild
    let mut spec_tok_v2 = spec_model_v2.clone();
    spec_tok_v2.tokenizer_version = 2;
    let tok_summary = index.apply_updates(&[], &[], &spec_tok_v2);
    assert!(
        matches!(tok_summary.mode, MaintenanceMode::FullRebuild { .. }),
        "tokenizer_version change must trigger FullRebuild: {:?}",
        tok_summary.mode
    );
    assert!(
        tok_summary
            .invalidated_assets
            .iter()
            .any(|inv| inv.asset_kind == AssetKind::LexicalIndex
                && inv.reason == "tokenizer_version_changed")
    );
}

#[test]
fn finding_a_2to1_competing_vs_true_complementary_merge() {
    let old_p1 = make_unit(
        "doc_1",
        "Limits",
        "Rate limiter permits fifty requests per minute alpha beta gamma delta.",
        0,
        11,
    );
    let old_p2 = make_unit(
        "doc_1",
        "Limits",
        "Rate limiter permits fifty requests per minute epsilon zeta eta theta.",
        100,
        11,
    );
    let competing_new = make_unit(
        "doc_2",
        "Limits",
        "Rate limiter permits fifty requests per minute omega sigma tau kappa.",
        0,
        11,
    );

    for mode in [UnitMatchMode::BoundedUot, UnitMatchMode::GreedyDice] {
        let res = reconcile_resource_units(
            &[old_p1.clone(), old_p2.clone()],
            vec![competing_new.clone()],
            &ObservationOutcome::VerifiedContent,
            false,
            1_700_000_050_000,
            mode,
        );
        assert_eq!(res.live_units.len(), 1);
        let u = &res.live_units[0];
        assert_eq!(
            u.lineage.relation,
            UnitLineageKind::Ambiguous,
            "mode={mode:?}: equal-length 2-to-1 competing replacement must be Ambiguous, not MergedFrom"
        );
        assert!(
            u.lineage.ambiguous,
            "mode={mode:?}: ambiguous flag must be true"
        );
        assert_eq!(u.lineage.parent_unit_ids.len(), 2);
    }

    // One-sided padded replacement (longer than max parent and retains one parent's distinctive
    // token while ignoring the other competing parent) must NOT trigger MergedFrom
    let pad_p1 = make_unit(
        "doc_1",
        "Limits",
        "Rate limiter permits fifty requests per minute tenant alpha gamma delta.",
        0,
        11,
    );
    let pad_p2 = make_unit(
        "doc_1",
        "Limits",
        "Rate limiter permits fifty requests per minute tenant beta epsilon zeta.",
        100,
        11,
    );
    let one_sided_padded = make_unit(
        "doc_2",
        "Limits",
        "Rate limiter permits fifty requests per minute tenant alpha omega sigma tau kappa lambda mu.",
        0,
        15,
    );
    let one_sided_res = reconcile_resource_units(
        &[pad_p1, pad_p2],
        vec![one_sided_padded],
        &ObservationOutcome::VerifiedContent,
        false,
        1_700_000_051_000,
        UnitMatchMode::BoundedUot,
    );
    assert_eq!(
        one_sided_res.live_units[0].lineage.relation,
        UnitLineageKind::Ambiguous
    );
    assert!(one_sided_res.live_units[0].lineage.ambiguous);

    // Genuine complementary 2-to-1 merge must still resolve as MergedFrom
    let merge_p1 = make_unit(
        "doc_1",
        "Pipeline",
        "Parser tokenizes incoming HTML documents cleanly using zero-copy streaming buffers.",
        0,
        11,
    );
    let merge_p2 = make_unit(
        "doc_1",
        "Pipeline",
        "Scheduler distributes crawl requests fairly across hosts via adaptive waterfill queues.",
        100,
        11,
    );
    let merged_ok = make_unit(
        "doc_2",
        "Pipeline",
        "Parser tokenizes incoming HTML documents cleanly using zero-copy streaming buffers, while scheduler distributes crawl requests fairly across hosts via adaptive waterfill queues.",
        0,
        23,
    );
    let merge_res = reconcile_resource_units(
        &[merge_p1.clone(), merge_p2.clone()],
        vec![merged_ok],
        &ObservationOutcome::VerifiedContent,
        false,
        1_700_000_052_000,
        UnitMatchMode::BoundedUot,
    );
    assert_eq!(merge_res.live_units.len(), 1);
    let mu = &merge_res.live_units[0];
    assert_eq!(mu.lineage.relation, UnitLineageKind::MergedFrom);
    assert!(!mu.lineage.ambiguous);
    assert_eq!(mu.lineage.parent_unit_ids.len(), 2);
}

#[test]
fn finding_b_upsert_without_cached_lex_preserves_valid_derived_deps() {
    let spec_v1 = AssetSpecStamp::default();
    let mut index = ContextIndex::new(spec_v1.clone());
    let u1 = make_unit(
        "doc_1",
        "Pricing",
        "Enterprise tier costs ninety nine dollars per seat monthly.",
        0,
        10,
    );
    let u2 = make_unit(
        "doc_1",
        "SLA",
        "Uptime SLA guarantees ninety nine point nine percent availability.",
        100,
        10,
    );
    index.apply_updates(&[u1.clone(), u2], &[], &spec_v1);
    index.register_derived_asset_deps(
        &u1,
        &[
            AssetKind::Embedding,
            AssetKind::Summary,
            AssetKind::FieldExtraction,
            AssetKind::PackCache,
        ],
        &spec_v1,
    );

    // Simulate missing unit_lex entry while relocating u1 (content_hash & spec_v1 unchanged)
    index.unit_lex.remove(&u1.unit_id);
    let mut u1_reloc = u1.clone();
    u1_reloc.location.heading_path = vec!["Billing".to_owned()];
    u1_reloc.location.byte_start = 160;
    u1_reloc.location.byte_end = 160 + u1_reloc.text.len();

    let summary = index.apply_updates(&[u1_reloc], &[], &spec_v1);
    assert_eq!(summary.mode, MaintenanceMode::Incremental);
    let retained_kinds: Vec<AssetKind> = index
        .derived_asset_deps
        .get(&u1.unit_id)
        .map(|list| list.iter().map(|d| d.asset_kind).collect())
        .unwrap_or_default();
    assert!(
        retained_kinds.contains(&AssetKind::Embedding)
            && retained_kinds.contains(&AssetKind::Summary),
        "Embedding & Summary must be preserved when upsert_unit_incremental rebuilds missing unit_lex: {retained_kinds:?}"
    );
    assert!(
        !retained_kinds.contains(&AssetKind::FieldExtraction)
            && !retained_kinds.contains(&AssetKind::PackCache),
        "structure-dependent FieldExtraction & PackCache must be invalidated on relocation: {retained_kinds:?}"
    );
    assert!(index.unit_lex.contains_key(&u1.unit_id));
}

#[test]
fn finding_c_same_offset_1to2_clone_mints_distinct_unit_ids() {
    let text = "Cluster ingress throughput sustains forty thousand requests per second under strict memory limits.";
    let old_exact = make_unit("doc_1", "Throughput", text, 0, 14);
    let clone_same_offset = make_unit("doc_2", "Throughput", text, 0, 14);
    let clone_shifted = make_unit("doc_2", "Throughput", text, 200, 14);
    assert_eq!(
        clone_same_offset.unit_id, old_exact.unit_id,
        "precondition: fresh unit at same offset deterministically mints identical unit_id"
    );

    for mode in [UnitMatchMode::BoundedUot, UnitMatchMode::GreedyDice] {
        let res = reconcile_resource_units(
            std::slice::from_ref(&old_exact),
            vec![clone_same_offset.clone(), clone_shifted.clone()],
            &ObservationOutcome::VerifiedContent,
            false,
            1_700_000_060_000,
            mode,
        );
        assert_eq!(res.live_units.len(), 2);
        for u in &res.live_units {
            assert_eq!(u.lineage.relation, UnitLineageKind::Ambiguous);
            assert!(u.lineage.ambiguous);
            assert_ne!(
                u.unit_id, old_exact.unit_id,
                "mode={mode:?}: ambiguous clone must not keep colliding old unit_id"
            );
            assert_eq!(
                u.revision_id,
                KnowledgeUnit::compute_revision_id(
                    &u.unit_id,
                    &u.content_hash,
                    &u.claim_ids,
                    u.temporal.as_ref(),
                )
            );
        }
        assert_ne!(res.live_units[0].unit_id, res.live_units[1].unit_id);

        let withdrawn_ids: Vec<&str> = res
            .transitions
            .iter()
            .filter(|t| t.change_kind == UnitChangeKind::ConfirmedWithdrawn)
            .map(|t| t.unit_id.as_str())
            .collect();
        let ambiguous_ids: Vec<&str> = res
            .transitions
            .iter()
            .filter(|t| t.change_kind == UnitChangeKind::AmbiguousLineage)
            .map(|t| t.unit_id.as_str())
            .collect();
        assert_eq!(ambiguous_ids.len(), 2);
        for amb_id in ambiguous_ids {
            assert!(
                !withdrawn_ids.contains(&amb_id),
                "mode={mode:?}: same unit_id must never emit both ConfirmedWithdrawn and AmbiguousLineage"
            );
        }
    }
}
