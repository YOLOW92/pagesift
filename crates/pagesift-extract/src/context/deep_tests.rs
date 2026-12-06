use std::collections::{BTreeMap, BTreeSet};

use pagesift_graph::context::{
    AssetSpecStamp, ContextPackRequest, ContextSearchHit, ContextSearchReport,
    ContextSearchRequest, KnowledgeUnit, PackOrdering, PackSelector, SearchDimensionScores,
    UnitChangeKind, UnitKind, UnitLineage, UnitLineageKind, UnitLocation, UnitMatchMode,
    UnitStatus, UnitTransition, ValidityStatus,
};
use pagesift_graph::{
    CitationEdge, ConflictKind, ConflictRecord, ConflictSeverity, ConflictVariant, DocNode,
    EvidenceAlignment, EvidenceSpan, ExtractionMethod, LinkRole, MoneyPeriod, NormalizedValue,
    ObservationOutcome, SourceKind, TemporalSemantics, parse_timestamp_ms, sha256_hex,
};
use serde_json::json;

use super::*;
use crate::context::tokenize_unified::analyze_query;

fn make_doc(doc_id: &str, url: &str, ts: u64) -> DocNode {
    DocNode {
        doc_id: doc_id.to_owned(),
        resource_key: url.to_owned(),
        requested_url: url.to_owned(),
        final_url: url.to_owned(),
        canonical_url: None,
        source_kind: SourceKind::Html,
        observed_at_ms: ts,
        status_code: 200,
        engine: "http".to_owned(),
        content_hash: Some(format!("ch_{doc_id}")),
        raw_hash: None,
        text_hash: None,
        etag: None,
        last_modified: None,
        title: Some("Deep Test Doc".to_owned()),
    }
}

fn make_unit_with_url(
    url: &str,
    doc_id: &str,
    heading: &str,
    text: &str,
    byte_start: usize,
    tokens: usize,
) -> KnowledgeUnit {
    let content_hash = format!("uch_{}", &sha256_hex(text.as_bytes())[..16]);
    let unit_id =
        KnowledgeUnit::mint_unit_id(url, UnitKind::Paragraph, heading, &content_hash, byte_start);
    let revision_id = KnowledgeUnit::compute_revision_id(&unit_id, &content_hash, &[], None);
    let feat = analyze_text(text);
    KnowledgeUnit {
        unit_id,
        revision_id,
        content_hash,
        kind: UnitKind::Paragraph,
        text: text.to_owned(),
        tokens,
        subject_key: None,
        entity_anchors: feat.entity_anchors,
        has_negation_or_qualifier: feat.has_negation_or_qualifier,
        has_units_or_currency: feat.has_units_or_currency,
        location: UnitLocation {
            doc_id: doc_id.to_owned(),
            resource_key: url.to_owned(),
            source_url: url.to_owned(),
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
        origin_root: url.to_owned(),
        origin_independent: true,
        claim_ids: Vec::new(),
        evidence_spans: Vec::new(),
        observed_at_ms: 1_750_000_000_000,
    }
}

#[test]
fn ambiguous_same_byte_offset_synthetic_clones_stay_distinct_and_avoid_old_id() {
    let url = "https://example.com/clones";
    let old_text = "Cluster ingress throughput sustains forty thousand requests per second under strict memory ceilings across worker pools.";
    let old_u = make_unit_with_url(url, "doc_v1", "Throughput", old_text, 0, 18);

    // Case A: Exact synthetic clones at identical `byte_start = 0` whose initial `unit_id` collides with `old_u`
    // AND with each other inside the same batch!
    let clone_exact_1 = make_unit_with_url(url, "doc_v2", "Throughput", old_text, 0, 18);
    let clone_exact_2 = make_unit_with_url(url, "doc_v2", "Throughput", old_text, 0, 18);
    assert_eq!(clone_exact_1.unit_id, old_u.unit_id);
    assert_eq!(clone_exact_2.unit_id, old_u.unit_id);

    for mode in [UnitMatchMode::BoundedUot, UnitMatchMode::GreedyDice] {
        let rec = reconcile_resource_units(
            std::slice::from_ref(&old_u),
            vec![clone_exact_1.clone(), clone_exact_2.clone()],
            &ObservationOutcome::VerifiedContent,
            false,
            1_750_000_010_000,
            mode,
        );
        assert_eq!(rec.live_units.len(), 2);
        let ids: BTreeSet<&str> = rec.live_units.iter().map(|u| u.unit_id.as_str()).collect();
        assert_eq!(
            ids.len(),
            2,
            "mode={mode:?}: identical-offset synthetic clones must get distinct unit_ids: {:?}",
            rec.live_units
                .iter()
                .map(|u| &u.unit_id)
                .collect::<Vec<_>>()
        );
        for u in &rec.live_units {
            assert_eq!(u.lineage.relation, UnitLineageKind::Ambiguous);
            assert!(u.lineage.ambiguous);
            assert_ne!(u.unit_id, old_u.unit_id);
        }
        let amb_tr_ids: BTreeSet<&str> = rec
            .transitions
            .iter()
            .filter(|t| t.change_kind == UnitChangeKind::AmbiguousLineage)
            .map(|t| t.unit_id.as_str())
            .collect();
        assert_eq!(amb_tr_ids, ids);
    }

    // Case B: Slightly rewritten synthetic clones both at `byte_start = 0` (initial IDs != old_u,
    // but collide with each other in the same batch).
    let edited_text = "Cluster ingress throughput sustains forty thousand requests per second under strict memory ceilings across worker nodes.";
    let clone_edit_1 = make_unit_with_url(url, "doc_v3", "Throughput", edited_text, 0, 18);
    let clone_edit_2 = make_unit_with_url(url, "doc_v3", "Throughput", edited_text, 0, 18);
    assert_ne!(clone_edit_1.unit_id, old_u.unit_id);
    assert_eq!(clone_edit_1.unit_id, clone_edit_2.unit_id);

    let rec_edit = reconcile_resource_units(
        std::slice::from_ref(&old_u),
        vec![clone_edit_1, clone_edit_2],
        &ObservationOutcome::VerifiedContent,
        false,
        1_750_000_020_000,
        UnitMatchMode::BoundedUot,
    );
    assert_eq!(rec_edit.live_units.len(), 2);
    assert_ne!(
        rec_edit.live_units[0].unit_id, rec_edit.live_units[1].unit_id,
        "edited identical-offset synthetic clones must not share a unit_id"
    );
    assert!(
        rec_edit
            .live_units
            .iter()
            .all(|u| u.lineage.relation == UnitLineageKind::Ambiguous && u.lineage.ambiguous)
    );
}

#[test]
fn long_range_overflow_beyond_64_uot_nodes_matches_far_relocated_rewrites() {
    let url = "https://example.com/long-spec";
    let total = 84usize;
    assert!(total > uot::MAX_UOT_NODES);

    // Build 84 old units where each carries unique topical terms & anchors so Stage 1 exact hash
    // does not match after slight edits, forcing > MAX_UOT_NODES=64 UOT matching.
    let mut old_units = Vec::with_capacity(total);
    let mut new_units = Vec::with_capacity(total);
    for i in 0..total {
        let old_txt = format!(
            "Subsystem alpha{i:03} enforces quota parameter --cap-slot-{i:03} with deterministic ring buffer telemetry."
        );
        let new_txt = format!(
            "Subsystem alpha{i:03} enforces quota parameter --cap-slot-{i:03} with deterministic ring buffer telemetry revised."
        );
        old_units.push(make_unit_with_url(
            url,
            "doc_long_v1",
            &format!("Section {i:03}"),
            &old_txt,
            i * 128,
            16,
        ));
        new_units.push(make_unit_with_url(
            url,
            "doc_long_v2",
            &format!("Section {i:03}"),
            &new_txt,
            i * 128,
            17,
        ));
    }

    // Move unit #2 far across the 64-node chunk boundary to index #81, and #80 to index #3!
    new_units.swap(2, 81);
    new_units.swap(80, 3);
    // Replace index #50 with a conflicting SKU entity (`SKU-999` vs `SKU-888`) to verify guards hold in long-range pass.
    old_units[50] = make_unit_with_url(
        url,
        "doc_long_v1",
        "Catalog Guard",
        "SKU-888 enterprise appliance delivers deterministic pipeline routing at $99 monthly.",
        50 * 128,
        14,
    );
    new_units[50] = make_unit_with_url(
        url,
        "doc_long_v2",
        "Catalog Guard",
        "SKU-999 enterprise appliance delivers deterministic pipeline routing at $99 monthly.",
        50 * 128,
        14,
    );

    let target_old_2_id = old_units[2].unit_id.clone();
    let target_old_80_id = old_units[80].unit_id.clone();
    let guard_old_50_id = old_units[50].unit_id.clone();

    let rec = reconcile_resource_units(
        &old_units,
        new_units,
        &ObservationOutcome::VerifiedContent,
        false,
        1_750_000_050_000,
        UnitMatchMode::BoundedUot,
    );

    let moved_2 = rec
        .live_units
        .iter()
        .find(|u| u.text.contains("--cap-slot-002"))
        .expect("far-moved unit 002");
    assert_eq!(
        moved_2.unit_id, target_old_2_id,
        "long-range overflow pass must preserve unit_id across 64-node boundary"
    );
    assert_eq!(moved_2.lineage.relation, UnitLineageKind::Rewritten);

    let moved_80 = rec
        .live_units
        .iter()
        .find(|u| u.text.contains("--cap-slot-080"))
        .expect("far-moved unit 080");
    assert_eq!(moved_80.unit_id, target_old_80_id);
    assert_eq!(moved_80.lineage.relation, UnitLineageKind::Rewritten);

    let sku_999 = rec
        .live_units
        .iter()
        .find(|u| u.text.contains("SKU-999"))
        .expect("SKU-999 unit");
    assert_ne!(sku_999.unit_id, guard_old_50_id);
    assert_eq!(sku_999.lineage.relation, UnitLineageKind::Created);
}

#[test]
fn cross_doc_batch_aligns_migration_split_merge_and_preserves_ambiguity() {
    let now = 1_750_000_100_000u64;

    // 1. Exact + Rewritten Cross-URL Migration
    let old_mig_exact = make_unit_with_url(
        "https://docs.example/v1/limits",
        "d_old_1",
        "Limits",
        "Tenant burst ceiling enforces 5000 requests per minute on regional gateways.",
        0,
        12,
    );
    let old_mig_edit = make_unit_with_url(
        "https://docs.example/v1/auth",
        "d_old_2",
        "Auth",
        "Bearer tokens expire automatically after thirty minutes unless refreshed via rotate endpoint.",
        0,
        14,
    );
    // 2. Cross-URL Split parent
    let old_split = make_unit_with_url(
        "https://docs.example/v1/monolith",
        "d_old_3",
        "Pipeline",
        "HTML tokenizer parses streaming DOM elements without recursion. Crawler scheduler enforces per-host politeness budgets cleanly.",
        0,
        17,
    );
    // 3. Cross-URL Merge parents
    let old_merge_a = make_unit_with_url(
        "https://docs.example/v1/tls",
        "d_old_4",
        "TLS",
        "Transport layer mandates TLS 1.3 cipher suites with strict ALPN negotiation.",
        0,
        13,
    );
    let old_merge_b = make_unit_with_url(
        "https://docs.example/v1/ssrf",
        "d_old_5",
        "SSRF",
        "Outbound guard blocks RFC1918 private networks and cloud metadata addresses before dialing.",
        0,
        13,
    );
    // 4. Cross-URL Ambiguity donor
    let old_amb = make_unit_with_url(
        "https://docs.example/v1/sla",
        "d_old_6",
        "SLA",
        "Regional control plane guarantees ninety nine point nine percent uptime across primary zones.",
        0,
        14,
    );
    // 5. Unverified (transient 503) unit must NEVER act as a cross-URL donor!
    let mut old_unverified = make_unit_with_url(
        "https://docs.example/v1/transient",
        "d_old_7",
        "Transient",
        "Transient outage diagnostic payload for canary probe validation.",
        0,
        9,
    );
    old_unverified.status = UnitStatus::Unverified {
        since_ms: now,
        reason: "503".to_owned(),
    };

    let mut retired: Vec<KnowledgeUnit> = vec![
        old_mig_exact.clone(),
        old_mig_edit.clone(),
        old_split.clone(),
        old_merge_a.clone(),
        old_merge_b.clone(),
        old_amb.clone(),
    ]
    .into_iter()
    .map(|mut u| {
        u.status = UnitStatus::Withdrawn {
            at_ms: now,
            reason: "resource_confirmed_gone".to_owned(),
        };
        u
    })
    .collect();
    retired.push(old_unverified.clone());

    let new_mig_exact = make_unit_with_url(
        "https://docs.example/v2/limits",
        "d_new_1",
        "Limits",
        &old_mig_exact.text,
        0,
        12,
    );
    let new_mig_edit = make_unit_with_url(
        "https://docs.example/v2/auth",
        "d_new_2",
        "Auth",
        "Bearer tokens expire automatically after thirty minutes unless refreshed via token rotate endpoint.",
        0,
        15,
    );
    let new_split_a = make_unit_with_url(
        "https://docs.example/v2/parser",
        "d_new_3a",
        "Parser",
        "HTML tokenizer parses streaming DOM elements without recursion using bounded buffers.",
        0,
        12,
    );
    let new_split_b = make_unit_with_url(
        "https://docs.example/v2/scheduler",
        "d_new_3b",
        "Scheduler",
        "Crawler scheduler enforces per-host politeness budgets cleanly across active worker rings.",
        0,
        13,
    );
    let new_merged = make_unit_with_url(
        "https://docs.example/v2/security",
        "d_new_4",
        "Security",
        "Transport layer mandates TLS 1.3 cipher suites with strict ALPN negotiation while outbound guard blocks RFC1918 private networks and cloud metadata addresses before dialing.",
        0,
        27,
    );
    let new_amb_1 = make_unit_with_url(
        "https://docs.example/v2/sla-us",
        "d_new_5a",
        "SLA",
        "Regional control plane guarantees ninety nine point nine percent uptime across primary zones Alpha.",
        0,
        15,
    );
    let new_amb_2 = make_unit_with_url(
        "https://docs.example/v2/sla-eu",
        "d_new_5b",
        "SLA",
        "Regional control plane guarantees ninety nine point nine percent uptime across primary zones Beta.",
        0,
        15,
    );
    let new_from_unverified = make_unit_with_url(
        "https://docs.example/v2/transient",
        "d_new_6",
        "Transient",
        &old_unverified.text,
        0,
        9,
    );

    let mut res_map: BTreeMap<String, Vec<KnowledgeUnit>> = BTreeMap::new();
    for u in [
        new_mig_exact,
        new_mig_edit,
        new_split_a,
        new_split_b,
        new_merged,
        new_amb_1,
        new_amb_2,
        new_from_unverified,
    ] {
        res_map
            .entry(u.location.resource_key.clone())
            .or_default()
            .push(u);
    }

    let mut transitions = Vec::new();
    for u in &retired {
        if matches!(u.status, UnitStatus::Withdrawn { .. }) {
            transitions.push(UnitTransition {
                unit_id: u.unit_id.clone(),
                change_kind: UnitChangeKind::ConfirmedWithdrawn,
                prev_revision_id: Some(u.revision_id.clone()),
                curr_revision_id: None,
                resource_key: u.location.resource_key.clone(),
                doc_id: None,
                parent_unit_ids: Vec::new(),
                child_unit_ids: Vec::new(),
                reason: Some("resource_confirmed_gone".to_owned()),
            });
        }
    }
    for units in res_map.values() {
        for u in units {
            transitions.push(UnitTransition {
                unit_id: u.unit_id.clone(),
                change_kind: UnitChangeKind::Appeared,
                prev_revision_id: None,
                curr_revision_id: Some(u.revision_id.clone()),
                resource_key: u.location.resource_key.clone(),
                doc_id: Some(u.location.doc_id.clone()),
                parent_unit_ids: Vec::new(),
                child_unit_ids: Vec::new(),
                reason: None,
            });
        }
    }

    let stats = reconcile_cross_doc_batch(
        &mut res_map,
        &mut retired,
        &mut transitions,
        now,
        UnitMatchMode::BoundedUot,
    );
    assert_eq!(stats.migrated_exact, 1);
    assert_eq!(stats.migrated_rewritten, 1);
    assert_eq!(stats.split_parents, 1);
    assert_eq!(stats.merged_targets, 1);
    assert_eq!(stats.ambiguous_targets, 2);

    // Exact migration kept stable `unit_id` and was removed from `retired`
    let live_limits = &res_map["https://docs.example/v2/limits"][0];
    assert_eq!(live_limits.unit_id, old_mig_exact.unit_id);
    assert_eq!(live_limits.lineage.relation, UnitLineageKind::Relocated);
    assert!(
        live_limits
            .lineage
            .notes
            .as_deref()
            .is_some_and(|n| n.starts_with("cross_url_migrated_from:"))
    );
    assert!(!retired.iter().any(|u| u.unit_id == old_mig_exact.unit_id));

    // Rewritten migration kept stable `unit_id`
    let live_auth = &res_map["https://docs.example/v2/auth"][0];
    assert_eq!(live_auth.unit_id, old_mig_edit.unit_id);
    assert_eq!(live_auth.lineage.relation, UnitLineageKind::Rewritten);
    assert!(!retired.iter().any(|u| u.unit_id == old_mig_edit.unit_id));

    // Cross-URL Split children point back to `old_split.unit_id`, parent became `Superseded`
    for rk in [
        "https://docs.example/v2/parser",
        "https://docs.example/v2/scheduler",
    ] {
        let child = &res_map[rk][0];
        assert_eq!(child.lineage.relation, UnitLineageKind::SplitFrom);
        assert_eq!(
            child.lineage.parent_unit_ids,
            vec![old_split.unit_id.clone()]
        );
    }
    let sup_split = retired
        .iter()
        .find(|u| u.unit_id == old_split.unit_id)
        .expect("superseded split parent");
    assert!(matches!(sup_split.status, UnitStatus::Superseded { .. }));

    // Cross-URL Merge target carries both old parent IDs
    let live_sec = &res_map["https://docs.example/v2/security"][0];
    assert_eq!(live_sec.lineage.relation, UnitLineageKind::MergedFrom);
    assert!(
        live_sec
            .lineage
            .parent_unit_ids
            .contains(&old_merge_a.unit_id)
    );
    assert!(
        live_sec
            .lineage
            .parent_unit_ids
            .contains(&old_merge_b.unit_id)
    );

    // Cross-URL Ambiguity marked symmetrically on both URLs without inheriting parent ID
    for rk in [
        "https://docs.example/v2/sla-us",
        "https://docs.example/v2/sla-eu",
    ] {
        let amb = &res_map[rk][0];
        assert_eq!(amb.lineage.relation, UnitLineageKind::Ambiguous);
        assert!(amb.lineage.ambiguous);
        assert_ne!(amb.unit_id, old_amb.unit_id);
    }

    // Unverified unit was NOT consumed as a donor
    let live_trans = &res_map["https://docs.example/v2/transient"][0];
    assert_ne!(live_trans.unit_id, old_unverified.unit_id);
    assert_eq!(live_trans.lineage.relation, UnitLineageKind::Created);
}

#[test]
fn hybrid_retrieval_classifies_intents_and_recalls_two_hop_citations_safely() {
    // 1. Dynamic intent classification & adaptive weight separation
    let sym_req = ContextSearchRequest {
        query: "--max-requests BurstRps".to_owned(),
        ..Default::default()
    };
    let sym_qa = analyze_query(&sym_req.query);
    let sym_w = classify_query_intent(
        &sym_req,
        &sym_qa.features,
        &BTreeSet::new(),
        sym_qa.lexical_concepts.len(),
    );
    assert_eq!(sym_w.intent, QueryIntent::ExactSymbol);

    let temp_req = ContextSearchRequest {
        query: "2025 enterprise pricing".to_owned(),
        effective_at_ms: parse_timestamp_ms("2025-06-01T00:00:00Z"),
        ..Default::default()
    };
    let temp_qa = analyze_query(&temp_req.query);
    let temp_w = classify_query_intent(
        &temp_req,
        &temp_qa.features,
        &BTreeSet::from([2025]),
        temp_qa.lexical_concepts.len(),
    );
    assert_eq!(temp_w.intent, QueryIntent::Temporal);
    assert!(temp_w.w_freshness > sym_w.w_freshness);

    let ent_req = ContextSearchRequest {
        query: "enterprise SLA".to_owned(),
        required_fields: vec!["uptime".to_owned()],
        ..Default::default()
    };
    let ent_qa = analyze_query(&ent_req.query);
    let ent_w = classify_query_intent(
        &ent_req,
        &ent_qa.features,
        &BTreeSet::new(),
        ent_qa.lexical_concepts.len(),
    );
    assert_eq!(ent_w.intent, QueryIntent::EntityFocused);
    assert!(ent_w.w_support > sym_w.w_support);

    let open_req = ContextSearchRequest {
        query: "distributed fault tolerance architecture overview".to_owned(),
        ..Default::default()
    };
    let open_qa = analyze_query(&open_req.query);
    let open_w = classify_query_intent(
        &open_req,
        &open_qa.features,
        &BTreeSet::new(),
        open_qa.lexical_concepts.len(),
    );
    assert_eq!(open_w.intent, QueryIntent::OpenTopic);
    assert!(open_w.lex_vs_sketch_alpha < sym_w.lex_vs_sketch_alpha);
    assert!(open_w.w_independence > sym_w.w_independence);

    // 2. Two-hop `CitationEdge` expansion + Navigation filtering + temporal/asOf enforcement
    let mut idx = ContextIndex::new(AssetSpecStamp::default());
    let mut learn = ContextLearnState::default();

    let d_a = make_doc("doc_a", "https://site.example/api", 1_750_000_000_000);
    let d_b = make_doc("doc_b", "https://site.example/limits", 1_750_000_000_000);
    let d_c = make_doc("doc_c", "https://site.example/sla.pdf", 1_750_000_000_000);
    let d_nav = make_doc("doc_nav", "https://site.example/about", 1_750_000_000_000);
    let d_exp = make_doc(
        "doc_exp",
        "https://site.example/old-2022",
        1_750_000_000_000,
    );

    let t_exp = TemporalSemantics {
        observed_at_ms: d_exp.observed_at_ms,
        published_at: None,
        published_at_ms: None,
        modified_at: None,
        modified_at_ms: None,
        valid_from: Some("2022-01-01T00:00:00Z".to_owned()),
        valid_until: Some("2022-12-31T23:59:59Z".to_owned()),
    };

    let mut units = Vec::new();
    units.extend(extract_units_from_document(&UnitBuildInput::simple(
        &d_a,
        "Configure `--burst-quota` flag on API gateway endpoints.",
    )));
    units.extend(extract_units_from_document(&UnitBuildInput::simple(
        &d_b,
        "Gateway admission controller enforces regional token bucket replenishment.",
    )));
    units.extend(extract_units_from_document(&UnitBuildInput::simple(
        &d_c,
        "Contractual uptime guarantee provides 99.95% availability credits.",
    )));
    units.extend(extract_units_from_document(&UnitBuildInput::simple(
        &d_nav,
        "Company headquarters and leadership biography page.",
    )));
    units.extend(extract_units_from_document(&UnitBuildInput {
        doc_node: &d_exp,
        markdown: "Archived 2022 legacy policy discontinued prior to migration.",
        subject_key: None,
        temporal: Some(&t_exp),
        blocks: &[],
        claims: &[],
        evidence: &[],
        origin_root: "https://site.example",
        origin_independent: true,
        max_table_unit_tokens: 512,
    }));
    idx.apply_updates(&units, &[], &AssetSpecStamp::default());

    let citations = vec![
        CitationEdge {
            from_doc_id: "doc_a".to_owned(),
            from_resource_key: "https://site.example/api".to_owned(),
            to_url: "https://site.example/limits".to_owned(),
            to_resource_key: "https://site.example/limits".to_owned(),
            role: LinkRole::Citation,
            occurrences: 2,
            samples: Vec::new(),
            crawled: true,
        },
        CitationEdge {
            from_doc_id: "doc_b".to_owned(),
            from_resource_key: "https://site.example/limits".to_owned(),
            to_url: "https://site.example/sla.pdf".to_owned(),
            to_resource_key: "https://site.example/sla.pdf".to_owned(),
            role: LinkRole::Attachment,
            occurrences: 1,
            samples: Vec::new(),
            crawled: true,
        },
        CitationEdge {
            from_doc_id: "doc_a".to_owned(),
            from_resource_key: "https://site.example/api".to_owned(),
            to_url: "https://site.example/about".to_owned(),
            to_resource_key: "https://site.example/about".to_owned(),
            role: LinkRole::Navigation,
            occurrences: 5,
            samples: Vec::new(),
            crawled: true,
        },
        CitationEdge {
            from_doc_id: "doc_a".to_owned(),
            from_resource_key: "https://site.example/api".to_owned(),
            to_url: "https://site.example/old-2022".to_owned(),
            to_resource_key: "https://site.example/old-2022".to_owned(),
            role: LinkRole::Citation,
            occurrences: 1,
            samples: Vec::new(),
            crawled: true,
        },
    ];

    let sreq = ContextSearchRequest {
        query: "--burst-quota".to_owned(),
        effective_at_ms: parse_timestamp_ms("2025-06-15T00:00:00Z"),
        enable_semantic_sketch: false,
        ..Default::default()
    };

    // Backward-compatible `search` returns direct hit only
    let rep_plain = idx.search(&sreq, &[], &[], Vec::new(), &mut learn);
    assert_eq!(rep_plain.hits.len(), 1);
    assert_eq!(rep_plain.hits[0].unit.location.doc_id, "doc_a");

    // `search_with_citations` recalls Hop-1 (`doc_b`) + Hop-2 (`doc_c`), skipping `Navigation` & expired `doc_exp`
    let rep_cit = idx.search_with_citations(&sreq, &[], &[], &citations, Vec::new(), &mut learn);
    assert!(
        rep_cit
            .strategies_used
            .iter()
            .any(|s| s == "citation_graph_2hop")
    );
    let doc_ids: BTreeSet<&str> = rep_cit
        .hits
        .iter()
        .map(|h| h.unit.location.doc_id.as_str())
        .collect();
    assert!(doc_ids.contains("doc_a"));
    assert!(doc_ids.contains("doc_b"), "missing 1-hop citation doc_b");
    assert!(doc_ids.contains("doc_c"), "missing 2-hop citation doc_c");
    assert!(
        !doc_ids.contains("doc_nav"),
        "Navigation link must not expand"
    );
    assert!(
        !doc_ids.contains("doc_exp"),
        "Expired cited doc must be filtered by effective_at_ms"
    );
    assert!(rep_cit.hits.iter().any(|h| {
        h.unit.location.doc_id == "doc_b"
            && h.matched_strategies
                .iter()
                .any(|s| s == "citation_graph_hop1")
    }));
    assert!(rep_cit.hits.iter().any(|h| {
        h.unit.location.doc_id == "doc_c"
            && h.matched_strategies
                .iter()
                .any(|s| s == "citation_graph_hop2")
    }));

    // Strictly honor `limit` on non-conflict hits:
    // - limit=1 disables citation overflow and returns <= 1 hit without claiming 2-hop recall.
    let mut sreq_lim1 = sreq.clone();
    sreq_lim1.limit = 1;
    let rep_lim1 =
        idx.search_with_citations(&sreq_lim1, &[], &[], &citations, Vec::new(), &mut learn);
    assert_eq!(rep_lim1.hits.len(), 1);
    assert_eq!(rep_lim1.hits[0].unit.location.doc_id, "doc_a");
    assert!(
        !rep_lim1
            .strategies_used
            .iter()
            .any(|s| s == "citation_graph_2hop")
    );

    // - limit=2 caps total non-conflict hits at 2 and preserves rank_score descending order.
    let mut sreq_lim2 = sreq.clone();
    sreq_lim2.limit = 2;
    let rep_lim2 =
        idx.search_with_citations(&sreq_lim2, &[], &[], &citations, Vec::new(), &mut learn);
    assert_eq!(rep_lim2.hits.len(), 2);
    assert!(rep_lim2.hits[0].rank_score >= rep_lim2.hits[1].rank_score);
}

#[test]
fn pack_adapt_switches_dynamically_and_preserves_explicit_overrides() {
    let make_hits = |n: usize, distinct_sources: usize| -> Vec<ContextSearchHit> {
        (0..n)
            .map(|i| {
                let src = format!("https://src{}.example/page-{i}", i % distinct_sources.max(1));
                let text = format!(
                    "Detailed architecture analysis segment {i} covering distributed consensus replication latency throughput guarantees and resource isolation."
                );
                let mut u = make_unit_with_url(&src, &format!("d{i}"), &format!("H{i}"), &text, i * 200, 18);
                u.origin_root = format!("https://src{}.example", i % distinct_sources.max(1));
                ContextSearchHit {
                    unit: u,
                    rank_score: 0.90 - (i as f32) * 0.01,
                    dimensions: SearchDimensionScores {
                        relevance: 0.85,
                        support: 0.80,
                        coverage: 0.70,
                        freshness_validity: 0.90,
                        calibrated_confidence: 0.80,
                        source_independence: 1.0,
                    },
                    validity_status: ValidityStatus::ValidAtTarget,
                    matched_terms: vec!["consensus".to_owned()],
                    matched_strategies: vec!["lexical_bm25".to_owned()],
                    conflict_counterpart: false,
                }
            })
            .collect()
    };

    // 1. Dense multi-source research under tight budget (<= 32 hits) -> BoundedDpp
    let research_report = ContextSearchReport {
        query: "distributed consensus replication".to_owned(),
        hits: make_hits(10, 5),
        dimensions: SearchDimensionScores::default(),
        independent_source_count: 5,
        origin_roots: (0..5).map(|i| format!("https://src{i}.example")).collect(),
        conflicts: Vec::new(),
        fact_clusters: Vec::new(),
        strategies_used: Vec::new(),
        visibilities: Vec::new(),
        learn_applied: false,
        warnings: Vec::new(),
    };
    let req_research = ContextPackRequest {
        search: ContextSearchRequest {
            query: "distributed consensus replication".to_owned(),
            ..Default::default()
        },
        budget_tokens: 180,
        ..Default::default()
    };
    let pack_dpp = compile_context_pack(&req_research, &research_report, 5);
    assert_eq!(pack_dpp.selector_used, PackSelector::BoundedDpp);
    assert_eq!(pack_dpp.ordering_used, PackOrdering::EdgeSalience);

    // 2. Oversized dense pool (> 32 hits) -> MmrGreedy
    let huge_report = ContextSearchReport {
        hits: make_hits(40, 8),
        independent_source_count: 8,
        ..research_report.clone()
    };
    let dec_mmr = adapt_pack_strategy(
        &req_research,
        &huge_report,
        200,
        1200,
        PackAdaptHints::auto(),
    );
    assert_eq!(dec_mmr.selector, PackSelector::MmrGreedy);

    // 3. Single-document temporal timeline -> DocumentOrder
    let timeline_report = ContextSearchReport {
        query: "2025 roadmap".to_owned(),
        hits: make_hits(4, 1),
        independent_source_count: 1,
        ..research_report.clone()
    };
    let req_timeline = ContextPackRequest {
        search: ContextSearchRequest {
            query: "2025 roadmap".to_owned(),
            effective_at_ms: parse_timestamp_ms("2025-06-01T00:00:00Z"),
            ..Default::default()
        },
        budget_tokens: 512,
        ..Default::default()
    };
    let pack_timeline = compile_context_pack(&req_timeline, &timeline_report, 5);
    assert_eq!(pack_timeline.ordering_used, PackOrdering::DocumentOrder);
    assert_eq!(pack_timeline.selector_used, PackSelector::TopKGreedy);

    // 4. Active conflict forces SubmodularClosure + EdgeSalience when not explicitly overridden
    let dummy_conflict = ConflictRecord {
        conflict_id: "c1".to_owned(),
        subject_key: "s".to_owned(),
        field_path: "/price".to_owned(),
        normalized_field: "price".to_owned(),
        kind: ConflictKind::ValueMismatch,
        severity: ConflictSeverity::High,
        variants: vec![
            ConflictVariant {
                value: NormalizedValue::Money {
                    amount_e4: 1_000_000,
                    currency: "USD".to_owned(),
                    period: MoneyPeriod::Monthly,
                    raw: "$100".to_owned(),
                },
                raw_values: vec![json!("$100")],
                support_count: 1,
                independent_source_count: 1,
                latest_observed_at_ms: 1,
                sources: vec!["https://src0.example/page-0".to_owned()],
                formats: vec!["html".to_owned()],
                engines: vec!["http".to_owned()],
                evidence: Vec::new(),
            },
            ConflictVariant {
                value: NormalizedValue::Money {
                    amount_e4: 1_200_000,
                    currency: "USD".to_owned(),
                    period: MoneyPeriod::Monthly,
                    raw: "$120".to_owned(),
                },
                raw_values: vec![json!("$120")],
                support_count: 1,
                independent_source_count: 1,
                latest_observed_at_ms: 2,
                sources: vec!["https://src1.example/page-1".to_owned()],
                formats: vec!["html".to_owned()],
                engines: vec!["http".to_owned()],
                evidence: Vec::new(),
            },
        ],
        preferred_hint: None,
    };
    let conflict_report = ContextSearchReport {
        conflicts: vec![dummy_conflict],
        ..research_report.clone()
    };
    let pack_conflict = compile_context_pack(&req_research, &conflict_report, 5);
    assert_eq!(pack_conflict.selector_used, PackSelector::SubmodularClosure);
    assert_eq!(pack_conflict.ordering_used, PackOrdering::EdgeSalience);

    // 5. Explicit caller overrides MUST NEVER be replaced!
    let req_explicit = ContextPackRequest {
        selector: PackSelector::MmrGreedy,
        ordering: PackOrdering::DocumentOrder,
        ..req_research.clone()
    };
    let pack_explicit = compile_context_pack(&req_explicit, &conflict_report, 5);
    assert_eq!(pack_explicit.selector_used, PackSelector::MmrGreedy);
    assert_eq!(pack_explicit.ordering_used, PackOrdering::DocumentOrder);

    let pack_explicit_default = compile_context_pack_adaptive(
        &req_timeline,
        &timeline_report,
        5,
        PackAdaptHints::explicit_only(),
    );
    assert_eq!(
        pack_explicit_default.selector_used,
        PackSelector::SubmodularClosure
    );
    assert_eq!(
        pack_explicit_default.ordering_used,
        PackOrdering::EdgeSalience
    );
}

#[test]
fn field_verify_validates_format_unit_numeric_span_and_downgrades_unverified_to_null() {
    let text = "Pro plan price is $140 monthly for SKU-404 with 99.9% uptime SLA. Legacy WebSockets are not supported. Docs: https://vendor.example/docs/v2 (effective 2026-01-15).";
    let unit = make_unit_with_url(
        "https://vendor.example/pricing",
        "doc_v26",
        "Pricing",
        text,
        100,
        28,
    );
    let mut unverified_unit = make_unit_with_url(
        "https://vendor.example/stale",
        "doc_stale",
        "Stale",
        "Enterprise discount is 25% off.",
        0,
        6,
    );
    unverified_unit.status = UnitStatus::Unverified {
        since_ms: 1_750_000_000_000,
        reason: "503".to_owned(),
    };

    let price_off = text.find("$140 monthly").unwrap();
    let claims = vec![
        // 1. Valid money + currency + period + exact document-global byte span
        FieldClaimInput {
            field_name: "price".to_owned(),
            proposed_value: json!("$140 monthly"),
            expected_format: Some(FieldFormatKind::Money),
            expected_unit: Some("USD/mo".to_owned()),
            numeric_tolerance_rel: None,
            cited_unit_id: Some(unit.unit_id.clone()),
            cited_doc_id: None,
            cited_byte_start: Some(100 + price_off),
            cited_byte_end: Some(100 + price_off + "$140 monthly".len()),
            cited_excerpt: Some("$140 monthly".to_owned()),
            source_is_model_guess: false,
        },
        // 2. Unit/currency mismatch (`EUR` vs `$140 USD`) -> Contradicted & null!
        FieldClaimInput {
            field_name: "price_eur".to_owned(),
            proposed_value: json!("140 EUR"),
            expected_format: Some(FieldFormatKind::Money),
            expected_unit: Some("EUR".to_owned()),
            numeric_tolerance_rel: None,
            cited_unit_id: Some(unit.unit_id.clone()),
            cited_doc_id: None,
            cited_byte_start: None,
            cited_byte_end: None,
            cited_excerpt: None,
            source_is_model_guess: true,
        },
        // 3. Period mismatch (`yearly` vs `monthly`) -> Contradicted & null!
        FieldClaimInput {
            field_name: "price_period".to_owned(),
            proposed_value: json!("$140 yearly"),
            expected_format: Some(FieldFormatKind::Money),
            expected_unit: Some("USD/yr".to_owned()),
            numeric_tolerance_rel: None,
            cited_unit_id: Some(unit.unit_id.clone()),
            cited_doc_id: None,
            cited_byte_start: None,
            cited_byte_end: None,
            cited_excerpt: None,
            source_is_model_guess: false,
        },
        // 4. Out-of-bounds span offset -> Unverified & null!
        FieldClaimInput {
            field_name: "sla_bad_span".to_owned(),
            proposed_value: json!("99.9%"),
            expected_format: Some(FieldFormatKind::Percentage),
            expected_unit: Some("%".to_owned()),
            numeric_tolerance_rel: None,
            cited_unit_id: Some(unit.unit_id.clone()),
            cited_doc_id: None,
            cited_byte_start: Some(5000),
            cited_byte_end: Some(5010),
            cited_excerpt: None,
            source_is_model_guess: false,
        },
        // 5. Ungrounded model guess -> Unverified & null!
        FieldClaimInput {
            field_name: "ceo_name".to_owned(),
            proposed_value: json!("Alice Hallucinated"),
            expected_format: Some(FieldFormatKind::Text),
            expected_unit: None,
            numeric_tolerance_rel: None,
            cited_unit_id: None,
            cited_doc_id: None,
            cited_byte_start: None,
            cited_byte_end: None,
            cited_excerpt: None,
            source_is_model_guess: true,
        },
        // 6. Negated boolean (`WebSockets: true` when text says `not supported`) -> Contradicted & null!
        FieldClaimInput {
            field_name: "WebSockets".to_owned(),
            proposed_value: json!(true),
            expected_format: Some(FieldFormatKind::Boolean),
            expected_unit: None,
            numeric_tolerance_rel: None,
            cited_unit_id: Some(unit.unit_id.clone()),
            cited_doc_id: None,
            cited_byte_start: None,
            cited_byte_end: None,
            cited_excerpt: None,
            source_is_model_guess: true,
        },
        // 7. Only backed by `UnitStatus::Unverified` unit -> MUST NOT verify!
        FieldClaimInput {
            field_name: "discount".to_owned(),
            proposed_value: json!("25%"),
            expected_format: Some(FieldFormatKind::Percentage),
            expected_unit: Some("%".to_owned()),
            numeric_tolerance_rel: None,
            cited_unit_id: Some(unverified_unit.unit_id.clone()),
            cited_doc_id: None,
            cited_byte_start: None,
            cited_byte_end: None,
            cited_excerpt: None,
            source_is_model_guess: false,
        },
        // 8. Valid identifier + valid URL + valid date
        FieldClaimInput {
            field_name: "sku".to_owned(),
            proposed_value: json!("SKU-404"),
            expected_format: Some(FieldFormatKind::Identifier),
            expected_unit: None,
            numeric_tolerance_rel: None,
            cited_unit_id: None,
            cited_doc_id: None,
            cited_byte_start: None,
            cited_byte_end: None,
            cited_excerpt: None,
            source_is_model_guess: false,
        },
        FieldClaimInput {
            field_name: "docs_url".to_owned(),
            proposed_value: json!("https://vendor.example/docs/v2"),
            expected_format: Some(FieldFormatKind::Url),
            expected_unit: None,
            numeric_tolerance_rel: None,
            cited_unit_id: None,
            cited_doc_id: None,
            cited_byte_start: None,
            cited_byte_end: None,
            cited_excerpt: None,
            source_is_model_guess: false,
        },
        FieldClaimInput {
            field_name: "effective_date".to_owned(),
            proposed_value: json!("2026-01-15"),
            expected_format: Some(FieldFormatKind::Date),
            expected_unit: None,
            numeric_tolerance_rel: None,
            cited_unit_id: None,
            cited_doc_id: None,
            cited_byte_start: None,
            cited_byte_end: None,
            cited_excerpt: None,
            source_is_model_guess: false,
        },
    ];

    let report = verify_fields_against_units(&claims, &[unit.clone(), unverified_unit]);
    assert!(report.is_hard_ground_truth);
    assert!(!report.all_verified);
    assert_eq!(report.verified_count, 4);
    assert_eq!(report.contradicted_count, 3);
    assert_eq!(report.unverified_count, 3);

    assert_eq!(report.sanitized_record["price"], json!("$140 monthly"));
    assert_eq!(report.sanitized_record["sku"], json!("SKU-404"));
    assert_eq!(
        report.sanitized_record["docs_url"],
        json!("https://vendor.example/docs/v2")
    );
    assert_eq!(
        report.sanitized_record["effective_date"],
        json!("2026-01-15")
    );

    // Every unverified or contradicted field MUST be downgraded to `null`!
    for bad in [
        "price_eur",
        "price_period",
        "sla_bad_span",
        "ceo_name",
        "WebSockets",
        "discount",
    ] {
        assert_eq!(
            report.sanitized_record[bad],
            serde_json::Value::Null,
            "field '{bad}' must be downgraded to null"
        );
    }

    // Verify exact byte range and UTF-8 boundary rejection on multibyte unit
    let utf8_unit = make_unit_with_url(
        "https://vendor.example/zh",
        "doc_zh",
        "定价",
        "专业版月费价格 ¥299",
        0,
        6,
    );
    let bad_utf8 = verify_field_claim(
        &FieldClaimInput {
            field_name: "price".to_owned(),
            proposed_value: json!("¥299"),
            expected_format: Some(FieldFormatKind::Money),
            expected_unit: Some("CNY".to_owned()),
            numeric_tolerance_rel: None,
            cited_unit_id: Some(utf8_unit.unit_id.clone()),
            cited_doc_id: None,
            cited_byte_start: Some(1), // mid-char boundary inside '专'
            cited_byte_end: Some(utf8_unit.text.len()),
            cited_excerpt: None,
            source_is_model_guess: false,
        },
        &[utf8_unit],
    );
    assert_eq!(bad_utf8.status, FieldVerificationStatus::Unverified);
    assert!(!bad_utf8.span_ok);
    assert_eq!(bad_utf8.sanitized_value, serde_json::Value::Null);
    assert!(
        bad_utf8
            .reasons
            .iter()
            .any(|r| r == "span_not_utf8_boundary")
    );
    let _ = (
        EvidenceAlignment::ExactBlock,
        ExtractionMethod::JsonLd {
            entity_type: None,
            entity_id: None,
        },
        EvidenceSpan {
            doc_id: String::new(),
            url: String::new(),
            block_id: None,
            chunk_idx: None,
            start: None,
            end: None,
            excerpt: String::new(),
            confidence: 1.0,
            alignment: EvidenceAlignment::ExactBlock,
            verified: true,
            field_path: String::new(),
            method: ExtractionMethod::JsonLd {
                entity_type: None,
                entity_id: None,
            },
        },
    );
}

#[test]
fn field_verify_guards_boundaries_negatives_currency_and_clause_periods() {
    let mk_claim = |field: &str,
                    val: serde_json::Value,
                    fmt: FieldFormatKind,
                    unit: Option<&str>,
                    guess: bool| FieldClaimInput {
        field_name: field.to_owned(),
        proposed_value: val,
        expected_format: Some(fmt),
        expected_unit: unit.map(str::to_owned),
        numeric_tolerance_rel: None,
        cited_unit_id: None,
        cited_doc_id: None,
        cited_byte_start: None,
        cited_byte_end: None,
        cited_excerpt: None,
        source_is_model_guess: guess,
    };

    // 1a. Strict token / URL / identifier / word boundaries + model-guess field-context guard
    let boundary_unit = make_unit_with_url(
        "https://vendor.example/notes",
        "doc_bnd",
        "Notes",
        "Available in production. Error code 2024001 on 2024-01-15. \
         See https://example.com/pricing-old and https://example.com/pricing.html. \
         Replaced by SKU-404-BETA. Plan tier: Pro.",
        0,
        10,
    );
    let r_pro_sub = verify_field_claim(
        &mk_claim(
            "availability",
            json!("Pro"),
            FieldFormatKind::Text,
            None,
            false,
        ),
        &[make_unit_with_url(
            "https://vendor.example/prod",
            "doc_prod",
            "Availability",
            "Available in production environment only.",
            0,
            10,
        )],
    );
    assert_eq!(r_pro_sub.status, FieldVerificationStatus::Unverified);
    assert_eq!(r_pro_sub.sanitized_value, serde_json::Value::Null);

    let r_date_sub = verify_field_claim(
        &mk_claim("year", json!("2024"), FieldFormatKind::Date, None, false),
        std::slice::from_ref(&boundary_unit),
    );
    assert_eq!(r_date_sub.status, FieldVerificationStatus::Unverified);
    assert_eq!(r_date_sub.sanitized_value, serde_json::Value::Null);

    let r_url_sub = verify_field_claim(
        &mk_claim(
            "pricing_url",
            json!("https://example.com/pricing"),
            FieldFormatKind::Url,
            None,
            false,
        ),
        std::slice::from_ref(&boundary_unit),
    );
    assert_eq!(r_url_sub.status, FieldVerificationStatus::Unverified);
    assert_eq!(r_url_sub.sanitized_value, serde_json::Value::Null);

    let r_id_sub = verify_field_claim(
        &mk_claim(
            "sku",
            json!("SKU-404"),
            FieldFormatKind::Identifier,
            None,
            false,
        ),
        std::slice::from_ref(&boundary_unit),
    );
    assert_eq!(r_id_sub.status, FieldVerificationStatus::Unverified);
    assert_eq!(r_id_sub.sanitized_value, serde_json::Value::Null);

    // Model guess without citation or field context must not verify incidental text
    let r_guess_no_ctx = verify_field_claim(
        &mk_claim(
            "environment_name",
            json!("production"),
            FieldFormatKind::Text,
            None,
            true,
        ),
        std::slice::from_ref(&boundary_unit),
    );
    assert_eq!(r_guess_no_ctx.status, FieldVerificationStatus::Unverified);
    assert_eq!(r_guess_no_ctx.sanitized_value, serde_json::Value::Null);
    assert!(
        r_guess_no_ctx
            .reasons
            .iter()
            .any(|r| r == "model_guess_missing_field_context")
    );

    // Grounded short text WITH matching field context still verifies cleanly
    let r_pro_ok = verify_field_claim(
        &mk_claim("plan", json!("Pro"), FieldFormatKind::Text, None, false),
        &[boundary_unit],
    );
    assert_eq!(r_pro_ok.status, FieldVerificationStatus::Verified);
    assert_eq!(r_pro_ok.sanitized_value, json!("Pro"));

    // 1b. Negative prefixed currency (`-$100`, `-€50`) sign fidelity
    let neg_unit = make_unit_with_url(
        "https://vendor.example/finance",
        "doc_fin",
        "Finance",
        "Net income: -$100 and regional refund -€50.",
        0,
        10,
    );
    let r_pos_vs_neg = verify_field_claim(
        &mk_claim(
            "net_income",
            json!("$100"),
            FieldFormatKind::Money,
            Some("USD"),
            false,
        ),
        std::slice::from_ref(&neg_unit),
    );
    assert_eq!(r_pos_vs_neg.status, FieldVerificationStatus::Contradicted);
    assert_eq!(r_pos_vs_neg.sanitized_value, serde_json::Value::Null);

    let r_neg_usd = verify_field_claim(
        &mk_claim(
            "net_income",
            json!("-$100"),
            FieldFormatKind::Money,
            Some("USD"),
            false,
        ),
        std::slice::from_ref(&neg_unit),
    );
    assert_eq!(r_neg_usd.status, FieldVerificationStatus::Verified);
    assert_eq!(r_neg_usd.matched_excerpt.as_deref(), Some("-$100"));

    let r_neg_eur = verify_field_claim(
        &mk_claim(
            "refund",
            json!("-€50"),
            FieldFormatKind::Money,
            Some("EUR"),
            false,
        ),
        &[neg_unit],
    );
    assert_eq!(r_neg_eur.status, FieldVerificationStatus::Verified);
    assert_eq!(r_neg_eur.matched_excerpt.as_deref(), Some("-€50"));

    // 1c. Canonical `¥` -> `CNY` alignment + explicit ISO override (`¥299 JPY`) + clause period isolation
    let zh_unit = make_unit_with_url(
        "https://vendor.example/zh",
        "doc_zh_cny",
        "定价",
        "专业版月费价格 ¥299",
        0,
        10,
    );
    let r_cny = verify_field_claim(
        &mk_claim(
            "price",
            json!("¥299"),
            FieldFormatKind::Money,
            Some("CNY"),
            false,
        ),
        std::slice::from_ref(&zh_unit),
    );
    assert_eq!(r_cny.status, FieldVerificationStatus::Verified);

    let r_jpy_mismatch = verify_field_claim(
        &mk_claim(
            "price",
            json!("¥299"),
            FieldFormatKind::Money,
            Some("JPY"),
            false,
        ),
        &[zh_unit],
    );
    assert_eq!(r_jpy_mismatch.status, FieldVerificationStatus::Contradicted);
    assert_eq!(r_jpy_mismatch.sanitized_value, serde_json::Value::Null);

    let jp_unit = make_unit_with_url(
        "https://vendor.example/jp",
        "doc_jp",
        "Pricing",
        "Japan plan costs ¥299 JPY.",
        0,
        10,
    );
    let r_jpy_explicit = verify_field_claim(
        &mk_claim(
            "price",
            json!("¥299 JPY"),
            FieldFormatKind::Money,
            Some("JPY"),
            false,
        ),
        &[jp_unit],
    );
    assert_eq!(r_jpy_explicit.status, FieldVerificationStatus::Verified);

    // Clause period isolation: `$20/mo; setup fee is $500` and `$20/mo and setup fee is $500`
    for clause_text in [
        "Starter is $20/mo; setup fee is $500.",
        "Starter is $20/mo and setup fee is $500.",
    ] {
        let clause_unit = make_unit_with_url(
            "https://vendor.example/fees",
            "doc_fees",
            "Fees",
            clause_text,
            0,
            10,
        );
        let r_setup_ok = verify_field_claim(
            &mk_claim(
                "setup_fee",
                json!("$500"),
                FieldFormatKind::Money,
                Some("USD"),
                false,
            ),
            std::slice::from_ref(&clause_unit),
        );
        assert_eq!(r_setup_ok.status, FieldVerificationStatus::Verified);

        let r_setup_bleed = verify_field_claim(
            &mk_claim(
                "setup_fee",
                json!("$500 monthly"),
                FieldFormatKind::Money,
                Some("USD/mo"),
                false,
            ),
            std::slice::from_ref(&clause_unit),
        );
        assert_eq!(r_setup_bleed.status, FieldVerificationStatus::Unverified);
        assert_eq!(r_setup_bleed.sanitized_value, serde_json::Value::Null);

        let r_starter_ok = verify_field_claim(
            &mk_claim(
                "starter",
                json!("$20 monthly"),
                FieldFormatKind::Money,
                Some("USD/mo"),
                false,
            ),
            &[clause_unit],
        );
        assert_eq!(r_starter_ok.status, FieldVerificationStatus::Verified);
    }
}
