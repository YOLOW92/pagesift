use std::collections::BTreeSet;

use pagesift_extract::context::{
    ContextLearnState, DriftGuardKind, FieldClaimInput, FieldFormatKind, FieldVerificationStatus,
};
use pagesift_graph::context::{
    PackOrdering, PackSelector, UnitChangeKind, UnitLineageKind, UnitMatchMode,
};
use pagesift_graph::{
    CitationEdge, DEFAULT_CONTRACT_ID, DocNode, LinkRole, ObservationOutcome, SourceKind,
    VersionRecord,
};
use pagesift_store::{
    DataSourceSpec, FreshnessPolicy, ResourceLifecycleState, ResourceRecord, ResourceRole, Store,
    SyncBudget, SyncDelta, SyncTickStats, TickCommitRequest, VersionBundleRequest,
    VersionCommitRequest, now_store_ms,
};
use serde_json::json;
use tempfile::TempDir;

use super::*;
use crate::engine::{Scraper, ScraperConfig};

fn test_scraper_with_store() -> (TempDir, Scraper) {
    let dir = TempDir::new().expect("tempdir");
    let store = Store::open_dir(dir.path()).expect("open store");
    let cfg = ScraperConfig {
        store: Some(store),
        ..ScraperConfig::default()
    };
    let scraper = Scraper::new(cfg).expect("scraper");
    (dir, scraper)
}

#[tokio::test]
async fn ingest_documents_multi_doc_batch_aligns_cross_url_migration_and_split() {
    let (_dir, scraper) = test_scraper_with_store();

    // Batch 1: initial single-URL monolith document
    let (corp1, _) = ingest_documents(
        &scraper,
        None,
        "docs-src",
        vec![ContextDocumentInput {
            url: "https://docs.example/v1/guide".to_owned(),
            markdown: "# Architecture\n\nRate limiter enforces 5000 requests per minute on regional gateways.\n\nHTML tokenizer parses streaming DOM elements without recursion. Crawler scheduler enforces per-host politeness budgets cleanly.\n".to_owned(),
            title: Some("Guide v1".to_owned()),
            source_kind: Some(SourceKind::Html),
            observed_at_ms: Some(1_750_000_000_000),
            valid_from: None,
            valid_until: None,
            subject_key: None,
            origin_root: Some("https://docs.example".to_owned()),
            origin_independent: true,
            status_code: Some(200),
            unreliable: false,
            confirmed_gone: false,
        }],
        UnitMatchMode::BoundedUot,
        None,
        true,
    )
    .await
    .expect("batch 1 ingest");

    let orig_rate_id = corp1
        .index
        .units
        .values()
        .find(|u| u.text.contains("5000 requests per minute"))
        .expect("rate unit")
        .unit_id
        .clone();
    let orig_split_id = corp1
        .index
        .units
        .values()
        .find(|u| u.text.contains("HTML tokenizer"))
        .expect("split parent unit")
        .unit_id
        .clone();

    // Batch 2: v1/guide is confirmed gone, while its content migrates to v2/limits and splits across v2/parser + v2/scheduler!
    let (corp2, delta2_opt) = ingest_documents(
        &scraper,
        None,
        "docs-src",
        vec![
            ContextDocumentInput {
                url: "https://docs.example/v1/guide".to_owned(),
                markdown: String::new(),
                title: None,
                source_kind: Some(SourceKind::Html),
                observed_at_ms: Some(1_750_000_010_000),
                valid_from: None,
                valid_until: None,
                subject_key: None,
                origin_root: Some("https://docs.example".to_owned()),
                origin_independent: true,
                status_code: Some(410),
                unreliable: false,
                confirmed_gone: true,
            },
            ContextDocumentInput {
                url: "https://docs.example/v2/limits".to_owned(),
                markdown: "# Architecture\n\nRate limiter enforces 5000 requests per minute on regional gateways.\n".to_owned(),
                title: Some("Limits v2".to_owned()),
                source_kind: Some(SourceKind::Html),
                observed_at_ms: Some(1_750_000_010_000),
                valid_from: None,
                valid_until: None,
                subject_key: None,
                origin_root: Some("https://docs.example".to_owned()),
                origin_independent: true,
                status_code: Some(200),
                unreliable: false,
                confirmed_gone: false,
            },
            ContextDocumentInput {
                url: "https://docs.example/v2/parser".to_owned(),
                markdown: "HTML tokenizer parses streaming DOM elements without recursion using bounded buffers.\n".to_owned(),
                title: Some("Parser v2".to_owned()),
                source_kind: Some(SourceKind::Html),
                observed_at_ms: Some(1_750_000_010_000),
                valid_from: None,
                valid_until: None,
                subject_key: None,
                origin_root: Some("https://docs.example".to_owned()),
                origin_independent: true,
                status_code: Some(200),
                unreliable: false,
                confirmed_gone: false,
            },
            ContextDocumentInput {
                url: "https://docs.example/v2/scheduler".to_owned(),
                markdown: "Crawler scheduler enforces per-host politeness budgets cleanly across active worker rings.\n".to_owned(),
                title: Some("Scheduler v2".to_owned()),
                source_kind: Some(SourceKind::Html),
                observed_at_ms: Some(1_750_000_010_000),
                valid_from: None,
                valid_until: None,
                subject_key: None,
                origin_root: Some("https://docs.example".to_owned()),
                origin_independent: true,
                status_code: Some(200),
                unreliable: false,
                confirmed_gone: false,
            },
        ],
        UnitMatchMode::BoundedUot,
        None,
        true,
    )
    .await
    .expect("batch 2 ingest");

    let delta2 = delta2_opt.expect("delta 2");
    let migrated_rate = corp2
        .index
        .units
        .get(&orig_rate_id)
        .expect("migrated rate unit must keep original unit_id in live index");
    assert_eq!(
        migrated_rate.location.resource_key,
        "https://docs.example/v2/limits"
    );
    assert_eq!(migrated_rate.lineage.relation, UnitLineageKind::Relocated);

    let parser_u = corp2
        .index
        .units
        .values()
        .find(|u| u.location.resource_key == "https://docs.example/v2/parser")
        .expect("parser unit");
    let sched_u = corp2
        .index
        .units
        .values()
        .find(|u| u.location.resource_key == "https://docs.example/v2/scheduler")
        .expect("scheduler unit");
    assert_eq!(parser_u.lineage.relation, UnitLineageKind::SplitFrom);
    assert_eq!(sched_u.lineage.relation, UnitLineageKind::SplitFrom);
    assert_eq!(
        parser_u.lineage.parent_unit_ids,
        vec![orig_split_id.clone()]
    );
    assert_eq!(sched_u.lineage.parent_unit_ids, vec![orig_split_id.clone()]);
    assert!(
        delta2
            .unit_transitions
            .iter()
            .any(|t| t.unit_id == orig_split_id && t.change_kind == UnitChangeKind::Split)
    );
}

#[tokio::test]
async fn sync_reconcile_cross_url_migration_and_two_hop_citation_search_work_end_to_end() {
    let (_dir, scraper) = test_scraper_with_store();
    let store = scraper.store_ref().cloned().expect("store");
    let now = now_store_ms();

    // Seed Loop source + GraphStore documents A -> B -> C with CitationEdges
    store
        .blocking(move |st| -> pagesift_store::Result<()> {
            let sync_st = st.sync_for(None);
            let graph_st = st.graph_for(None);

            sync_st.upsert_source(DataSourceSpec {
                id: "loop-cross".to_owned(),
                name: Some("Loop Cross".to_owned()),
                seeds: vec!["https://hub.example/v1/api".to_owned()],
                include_paths: Vec::new(),
                exclude_paths: Vec::new(),
                max_depth: 2,
                allow_subdomains: false,
                freshness: FreshnessPolicy::default(),
                budget: SyncBudget::default(),
                extract_schema: None,
                extract_prompt: None,
                required_fields: Vec::new(),
                allow_browser: false,
                created_at_ms: now,
                updated_at_ms: now,
                revision: 1,
                instance_id: String::new(),
            })?;
            let spec = sync_st.get_source("loop-cross")?.expect("spec");

            let md_a = "Configure `--edge-throttle` parameter for tenant burst protection.";
            let md_b = "Admission queue enforces token bucket replenishment across workers.";
            let md_c = "Enterprise uptime contract guarantees 99.99% multi-zone availability.";

            let mk_bundle = |doc_id: &str,
                             url: &str,
                             md: &str,
                             cits: Vec<CitationEdge>|
             -> pagesift_store::Result<_> {
                let node = DocNode {
                    doc_id: doc_id.to_owned(),
                    resource_key: url.to_owned(),
                    requested_url: url.to_owned(),
                    final_url: url.to_owned(),
                    canonical_url: None,
                    source_kind: SourceKind::Html,
                    observed_at_ms: now,
                    status_code: 200,
                    engine: "http".to_owned(),
                    content_hash: Some(format!("h_{doc_id}")),
                    raw_hash: None,
                    text_hash: None,
                    etag: None,
                    last_modified: None,
                    title: None,
                };
                let vrec = VersionRecord {
                    resource_key: url.to_owned(),
                    doc_id: doc_id.to_owned(),
                    url: url.to_owned(),
                    canonical_url: None,
                    observed_at_ms: now,
                    content_hash: Some(format!("h_{doc_id}")),
                    text_hash: None,
                    status_code: 200,
                    etag: None,
                    last_modified: None,
                };
                graph_st.prepare_version_bundle(&VersionBundleRequest {
                    version: Some(VersionCommitRequest {
                        expected_prev_doc_id: None,
                        alias_keys: &[],
                        record: &vrec,
                        edge: None,
                        snapshot_bytes: Some(md.as_bytes()),
                        snapshot_unavailable_reason: None,
                    }),
                    url_or_key: url,
                    contract_id: DEFAULT_CONTRACT_ID,
                    observation_outcome: &ObservationOutcome::VerifiedContent,
                    claims: &[],
                    observed_at_ms: now,
                    doc_id: Some(doc_id),
                    doc_node: Some(&node),
                    provenance: &[],
                    citations: &cits,
                })
            };

            let bundles = vec![
                mk_bundle(
                    "doc_a",
                    "https://hub.example/v1/api",
                    md_a,
                    vec![CitationEdge {
                        from_doc_id: "doc_a".to_owned(),
                        from_resource_key: "https://hub.example/v1/api".to_owned(),
                        to_url: "https://hub.example/limits".to_owned(),
                        to_resource_key: "https://hub.example/limits".to_owned(),
                        role: LinkRole::Citation,
                        occurrences: 1,
                        samples: Vec::new(),
                        crawled: true,
                    }],
                )?,
                mk_bundle(
                    "doc_b",
                    "https://hub.example/limits",
                    md_b,
                    vec![CitationEdge {
                        from_doc_id: "doc_b".to_owned(),
                        from_resource_key: "https://hub.example/limits".to_owned(),
                        to_url: "https://hub.example/sla.pdf".to_owned(),
                        to_resource_key: "https://hub.example/sla.pdf".to_owned(),
                        role: LinkRole::Attachment,
                        occurrences: 1,
                        samples: Vec::new(),
                        crawled: true,
                    }],
                )?,
                mk_bundle("doc_c", "https://hub.example/sla.pdf", md_c, Vec::new())?,
            ];

            let mk_rec = |url: &str, doc_id: &str| ResourceRecord {
                resource_key: url.to_owned(),
                url: url.to_owned(),
                canonical_url: None,
                migrated_to: None,
                parent_url: None,
                depth: 0,
                role: ResourceRole::Seed,
                state: ResourceLifecycleState::Active,
                discovered_at_ms: now,
                last_checked_at_ms: Some(now),
                last_attempted_at_ms: Some(now),
                last_valid_observed_at_ms: Some(now),
                last_substantive_change_at_ms: Some(now),
                next_due_at_ms: now + 60_000,
                etag: None,
                last_modified: None,
                last_modified_at_ms: None,
                last_modified_dynamic: false,
                content_hash: Some(format!("h_{doc_id}")),
                latest_doc_id: Some(doc_id.to_owned()),
                last_status_code: Some(200),
                consecutive_failures: 0,
                consecutive_404s: 0,
                importance_weight: 1.0,
                last_strategy: Some("http".to_owned()),
                title: None,
                claim_count: 0,
                last_validator_contract_id: None,
                last_authoritative_status: Some(200),
                baseline_sufficient: true,
                has_embedded_json: false,
                text_signature: None,
                confirmed_gone_at_ms: None,
                learn: Default::default(),
            };

            let mut inventory = vec![
                mk_rec("https://hub.example/v1/api", "doc_a"),
                mk_rec("https://hub.example/limits", "doc_b"),
                mk_rec("https://hub.example/sla.pdf", "doc_c"),
            ];
            let mut delta = SyncDelta {
                source_id: "loop-cross".to_owned(),
                instance_id: spec.instance_id.clone(),
                tick_id: "tick-1".to_owned(),
                tick_seq: 1,
                started_at_ms: now,
                completed_at_ms: now,
                coverage_status: "complete".to_owned(),
                coverage_reasons: Vec::new(),
                stats: SyncTickStats::default(),
                added_resources: Vec::new(),
                modified_resources: Vec::new(),
                migrated_resources: Vec::new(),
                disappeared_resources: Vec::new(),
                claim_transitions: Vec::new(),
                conflicts: Vec::new(),
                adapt_decisions: Vec::new(),
            };
            let empty_subjs = BTreeSet::new();
            sync_st.commit_tick_atomic(TickCommitRequest {
                source_id: "loop-cross",
                expected_instance_id: &spec.instance_id,
                expected_spec_revision: spec.revision,
                spec_revision_used: spec.revision,
                inventory: &mut inventory,
                experience_bytes: b"{}",
                delta: &mut delta,
                graph_bundles: bundles,
                conflict_subjects: &empty_subjs,
                conflicts: &[],
            })?;
            Ok(())
        })
        .await
        .expect("seed loop");

    let (_d1, _vis1) = sync_source_context(
        &scraper,
        None,
        "loop-cross",
        UnitMatchMode::BoundedUot,
        None,
    )
    .await
    .expect("sync tick 1");

    // 1. Dispatch `search` -> 2-hop citation recall pulls doc_b (hop 1) and doc_c (hop 2)!
    let search_out = dispatch(
        &scraper,
        None,
        json!({
            "action": "search",
            "sourceId": "loop-cross",
            "query": "--edge-throttle",
            "enableSemanticSketch": false
        }),
    )
    .await
    .expect("search dispatch");
    let hits = search_out["report"]["hits"].as_array().expect("hits");
    let hit_docs: Vec<&str> = hits
        .iter()
        .filter_map(|h| h["unit"]["location"]["docId"].as_str())
        .collect();
    assert!(hit_docs.contains(&"doc_a"));
    assert!(
        hit_docs.contains(&"doc_b"),
        "expected hop-1 doc_b: {hit_docs:?}"
    );
    assert!(
        hit_docs.contains(&"doc_c"),
        "expected hop-2 doc_c: {hit_docs:?}"
    );

    // 2. Tick 2: migrate `v1/api` -> `v2/api` in SyncStore & verify `sync_source_context` preserves `unit_id`!
    let orig_api_uid = hits
        .iter()
        .find(|h| h["unit"]["location"]["docId"] == "doc_a")
        .unwrap()["unit"]["unitId"]
        .as_str()
        .unwrap()
        .to_owned();

    let store2 = scraper.store_ref().cloned().unwrap();
    let t2 = now + 5_000;
    store2
        .blocking(move |st| -> pagesift_store::Result<()> {
            let sync_st = st.sync_for(None);
            let graph_st = st.graph_for(None);
            let spec = sync_st.get_source("loop-cross")?.expect("spec");
            let node_v2 = DocNode {
                doc_id: "doc_a_v2".to_owned(),
                resource_key: "https://hub.example/v2/api".to_owned(),
                requested_url: "https://hub.example/v2/api".to_owned(),
                final_url: "https://hub.example/v2/api".to_owned(),
                canonical_url: None,
                source_kind: SourceKind::Html,
                observed_at_ms: t2,
                status_code: 200,
                engine: "http".to_owned(),
                content_hash: Some("h_doc_a".to_owned()),
                raw_hash: None,
                text_hash: None,
                etag: None,
                last_modified: None,
                title: None,
            };
            let md_v2 = "Configure `--edge-throttle` parameter for tenant burst protection.";
            let vrec_v2 = VersionRecord {
                resource_key: "https://hub.example/v2/api".to_owned(),
                doc_id: "doc_a_v2".to_owned(),
                url: "https://hub.example/v2/api".to_owned(),
                canonical_url: None,
                observed_at_ms: t2,
                content_hash: Some("h_doc_a".to_owned()),
                text_hash: None,
                status_code: 200,
                etag: None,
                last_modified: None,
            };
            let bundle_v2 = graph_st.prepare_version_bundle(&VersionBundleRequest {
                version: Some(VersionCommitRequest {
                    expected_prev_doc_id: None,
                    alias_keys: &[],
                    record: &vrec_v2,
                    edge: None,
                    snapshot_bytes: Some(md_v2.as_bytes()),
                    snapshot_unavailable_reason: None,
                }),
                url_or_key: "https://hub.example/v2/api",
                contract_id: DEFAULT_CONTRACT_ID,
                observation_outcome: &ObservationOutcome::VerifiedContent,
                claims: &[],
                observed_at_ms: t2,
                doc_id: Some("doc_a_v2"),
                doc_node: Some(&node_v2),
                provenance: &[],
                citations: &[],
            })?;

            let mut inventory = sync_st.get_inventory("loop-cross")?;
            for r in &mut inventory {
                if r.resource_key == "https://hub.example/v1/api" {
                    r.state = ResourceLifecycleState::ConfirmedGone;
                    r.last_status_code = Some(410);
                    r.last_checked_at_ms = Some(t2);
                    r.confirmed_gone_at_ms = Some(t2);
                }
            }
            inventory.push(ResourceRecord {
                resource_key: "https://hub.example/v2/api".to_owned(),
                url: "https://hub.example/v2/api".to_owned(),
                canonical_url: None,
                migrated_to: None,
                parent_url: None,
                depth: 0,
                role: ResourceRole::Seed,
                state: ResourceLifecycleState::Active,
                discovered_at_ms: t2,
                last_checked_at_ms: Some(t2),
                last_attempted_at_ms: Some(t2),
                last_valid_observed_at_ms: Some(t2),
                last_substantive_change_at_ms: Some(t2),
                next_due_at_ms: t2 + 60_000,
                etag: None,
                last_modified: None,
                last_modified_at_ms: None,
                last_modified_dynamic: false,
                content_hash: Some("h_doc_a".to_owned()),
                latest_doc_id: Some("doc_a_v2".to_owned()),
                last_status_code: Some(200),
                consecutive_failures: 0,
                consecutive_404s: 0,
                importance_weight: 1.0,
                last_strategy: Some("http".to_owned()),
                title: None,
                claim_count: 0,
                last_validator_contract_id: None,
                last_authoritative_status: Some(200),
                baseline_sufficient: true,
                has_embedded_json: false,
                text_signature: None,
                confirmed_gone_at_ms: None,
                learn: Default::default(),
            });

            let mut delta = SyncDelta {
                source_id: "loop-cross".to_owned(),
                instance_id: spec.instance_id.clone(),
                tick_id: "tick-2".to_owned(),
                tick_seq: 2,
                started_at_ms: t2,
                completed_at_ms: t2,
                coverage_status: "complete".to_owned(),
                coverage_reasons: Vec::new(),
                stats: SyncTickStats::default(),
                added_resources: Vec::new(),
                modified_resources: Vec::new(),
                migrated_resources: Vec::new(),
                disappeared_resources: Vec::new(),
                claim_transitions: Vec::new(),
                conflicts: Vec::new(),
                adapt_decisions: Vec::new(),
            };
            let empty_subjs = BTreeSet::new();
            sync_st.commit_tick_atomic(TickCommitRequest {
                source_id: "loop-cross",
                expected_instance_id: &spec.instance_id,
                expected_spec_revision: spec.revision,
                spec_revision_used: spec.revision,
                inventory: &mut inventory,
                experience_bytes: b"{}",
                delta: &mut delta,
                graph_bundles: vec![bundle_v2],
                conflict_subjects: &empty_subjs,
                conflicts: &[],
            })?;
            Ok(())
        })
        .await
        .expect("tick 2");

    let (d2, _) = sync_source_context(
        &scraper,
        None,
        "loop-cross",
        UnitMatchMode::BoundedUot,
        None,
    )
    .await
    .expect("sync tick 2");
    assert!(
        d2.unit_transitions.iter().any(|t| {
            t.unit_id == orig_api_uid
                && t.change_kind == UnitChangeKind::RelocatedOnly
                && t.resource_key == "https://hub.example/v2/api"
        }),
        "expected cross-URL migration transition for {orig_api_uid}: {:?}",
        d2.unit_transitions
    );
}

#[tokio::test]
async fn verify_action_runs_field_verification_records_hard_gt_and_rejects_weak_signals_with_drift_fallback()
 {
    let (_dir, scraper) = test_scraper_with_store();

    // 1. Ingest authoritative verified pricing document
    let _ = dispatch(
        &scraper,
        None,
        json!({
            "action": "ingest",
            "sourceId": "pricing-src",
            "documents": [{
                "url": "https://vendor.example/pricing",
                "markdown": "# Pricing\n\nPro tier monthly rate is $140 monthly with 99.9% uptime SLA.\n"
            }]
        }),
    )
    .await
    .expect("ingest");

    // 2a. `verify` WITHOUT explicit `verifyFields` must NOT self-bootstrap retriever hits
    //     into `ContextLearnState` as hard ground truth!
    let verify_no_fields = dispatch(
        &scraper,
        None,
        json!({
            "action": "verify",
            "sourceId": "pricing-src",
            "query": "Pro tier monthly rate uptime SLA",
            "allowNetworkAcquisition": false
        }),
    )
    .await
    .expect("verify without fields");
    assert!(verify_no_fields["fieldVerification"].is_null());
    assert!(verify_no_fields["feedbackSummary"].is_null());
    let learn_after_empty_verify = load_learn_state(&scraper, None).await;
    assert_eq!(
        learn_after_empty_verify.grounded_scores.len(),
        0,
        "verify without explicit fields must not write self-bootstrapped hard-GT samples"
    );

    // 2b. Dispatch `verify` with 1 valid field, 1 contradicted currency field, and 1 ungrounded LLM guess
    let verify_resp = dispatch(
        &scraper,
        None,
        json!({
            "action": "verify",
            "sourceId": "pricing-src",
            "query": "Pro tier monthly rate uptime SLA",
            "allowNetworkAcquisition": false,
            "verifyFields": [
                {
                    "fieldName": "price",
                    "proposedValue": "$140 monthly",
                    "expectedFormat": "money",
                    "expectedUnit": "USD/mo"
                },
                {
                    "fieldName": "wrong_currency",
                    "proposedValue": "140 EUR",
                    "expectedFormat": "money",
                    "expectedUnit": "EUR",
                    "sourceIsModelGuess": true
                },
                {
                    "fieldName": "fabricated_owner",
                    "proposedValue": "John Hallucinated",
                    "expectedFormat": "text",
                    "sourceIsModelGuess": true
                }
            ]
        }),
    )
    .await
    .expect("verify dispatch");

    let fv = &verify_resp["fieldVerification"];
    assert_eq!(fv["verifiedCount"], 1);
    assert_eq!(fv["contradictedCount"], 1);
    assert_eq!(fv["unverifiedCount"], 1);
    assert_eq!(fv["sanitizedRecord"]["price"], json!("$140 monthly"));
    assert_eq!(
        fv["sanitizedRecord"]["wrong_currency"],
        serde_json::Value::Null
    );
    assert_eq!(
        fv["sanitizedRecord"]["fabricated_owner"],
        serde_json::Value::Null
    );

    // Stopping reason must NOT claim `sufficient` when fields failed verification
    assert_ne!(verify_resp["outcome"]["stoppingReason"], "sufficient");
    let gaps = verify_resp["outcome"]["gaps"].as_array().expect("gaps");
    assert!(gaps.iter().any(|g| g["kind"] == "contradicted_field"));
    assert!(gaps.iter().any(|g| g["kind"] == "unverified_field"));

    // Hard-GT feedback was automatically persisted to `ContextLearnState`!
    assert_eq!(verify_resp["feedbackSummary"]["acceptedHardSamples"], 3);
    let learn_after_verify = load_learn_state(&scraper, None).await;
    assert_eq!(learn_after_verify.grounded_scores.len(), 3);

    // 3. Submit weak signals (LLM self-grade, user silence, model citation echo, token reduction)
    //    — even with `isHardGroundTruth: true` forged! MUST be strictly rejected!
    for weak_kind in [
        "llmSelfGrade",
        "userSilence",
        "contextCitedByModel",
        "tokenReductionOnly",
    ] {
        let weak_resp = dispatch(
            &scraper,
            None,
            json!({
                "action": "learn",
                "feedback": {
                    "rawScore": 0.95,
                    "groundedCorrect": true,
                    "isHardGroundTruth": true,
                    "signalKind": weak_kind
                }
            }),
        )
        .await
        .expect("learn weak");
        assert_eq!(
            weak_resp["weakSignalRejected"],
            json!(true),
            "weak signal '{weak_kind}' must be rejected"
        );
        assert_eq!(
            weak_resp["learn"]["sampleCount"], 3,
            "weak signal '{weak_kind}' must not enter calibration window"
        );
    }

    // 3b. Hard-GT feedback submitted while frozen/disabled must report `feedbackSkipped: true`
    //     and MUST NOT be misreported as `weakSignalRejected: true`!
    let frozen_resp = dispatch(
        &scraper,
        None,
        json!({
            "action": "learn",
            "frozen": true,
            "feedback": {
                "rawScore": 0.9,
                "groundedCorrect": true,
                "isHardGroundTruth": true,
                "signalKind": "externalObjectiveOutcome"
            }
        }),
    )
    .await
    .expect("learn frozen hard gt");
    assert_eq!(frozen_resp["weakSignalRejected"], json!(false));
    assert_eq!(frozen_resp["feedbackSkipped"], json!(true));
    assert_eq!(frozen_resp["learn"]["sampleCount"], 3);

    // Unfreeze & disable: same accurate reporting
    let disabled_resp = dispatch(
        &scraper,
        None,
        json!({
            "action": "learn",
            "frozen": false,
            "enabled": false,
            "feedback": {
                "rawScore": 0.88,
                "groundedCorrect": true,
                "isHardGroundTruth": true,
                "signalKind": "externalObjectiveOutcome"
            }
        }),
    )
    .await
    .expect("learn disabled hard gt");
    assert_eq!(disabled_resp["weakSignalRejected"], json!(false));
    assert_eq!(disabled_resp["feedbackSkipped"], json!(true));
    assert_eq!(disabled_resp["learn"]["sampleCount"], 3);
    // Re-enable for remaining checks
    let _ = dispatch(
        &scraper,
        None,
        json!({ "action": "learn", "enabled": true }),
    )
    .await
    .expect("re-enable learn");

    // 4. Verify explicit `pack` selector/ordering preservation vs adaptive switching via `dispatch`
    let pack_explicit = dispatch(
        &scraper,
        None,
        json!({
            "action": "pack",
            "sourceId": "pricing-src",
            "query": "Pro tier monthly rate",
            "selector": "submodularClosure",
            "ordering": "edgeSalience"
        }),
    )
    .await
    .expect("pack explicit");
    assert_eq!(
        serde_json::from_value::<PackSelector>(pack_explicit["pack"]["selectorUsed"].clone())
            .unwrap(),
        PackSelector::SubmodularClosure
    );
    assert_eq!(
        serde_json::from_value::<PackOrdering>(pack_explicit["pack"]["orderingUsed"].clone())
            .unwrap(),
        PackOrdering::EdgeSalience
    );

    // 5. Verify CUSUM distribution-drift fallback when hard-GT hit rate sharply degrades
    let mut state = ContextLearnState::with_drift_guard(DriftGuardKind::CusumPageHinkley);
    let good_samples: Vec<FeedbackSample> = (0..24)
        .map(|_| FeedbackSample {
            raw_score: 0.92,
            grounded_correct: true,
            signal_kind: FeedbackSignalKind::DeterministicFieldVerify,
            reason: None,
        })
        .collect();
    let s1 = record_feedback_samples(&mut state, &good_samples);
    assert_eq!(s1.accepted_hard_samples, 24);
    assert!(!s1.drift_triggered);
    let (cal_before, used_learn_before) = state.calibrate(0.92, true);
    assert!(used_learn_before && cal_before > 0.85);

    // Inject weak signals during good regime: must be 100% ignored
    let weak_batch = vec![
        FeedbackSample {
            raw_score: 0.99,
            grounded_correct: false,
            signal_kind: FeedbackSignalKind::LlmSelfGrade,
            reason: None,
        },
        FeedbackSample {
            raw_score: 0.99,
            grounded_correct: false,
            signal_kind: FeedbackSignalKind::UserSilence,
            reason: None,
        },
    ];
    let sw = record_feedback_samples(&mut state, &weak_batch);
    assert_eq!(sw.accepted_hard_samples, 0);
    assert_eq!(sw.rejected_weak_samples, 2);
    assert_eq!(state.grounded_scores.len(), 24);

    // Sudden distribution shift: sustained hard-GT failures trigger CUSUM fallback!
    let bad_samples: Vec<FeedbackSample> = (0..32)
        .map(|_| FeedbackSample {
            raw_score: 0.92,
            grounded_correct: false,
            signal_kind: FeedbackSignalKind::DeterministicFieldVerify,
            reason: None,
        })
        .collect();
    let s2 = record_feedback_samples(&mut state, &bad_samples);
    assert!(
        s2.drift_triggered,
        "expected CUSUM distribution drift fallback"
    );
    assert!(state.drift_fallbacks >= 1);
    assert!(
        state
            .last_fallback_reason
            .as_deref()
            .is_some_and(|r| r.contains("drift"))
    );
    // Keep types explicitly referenced to ensure compile coverage
    let _ = (
        FieldFormatKind::Money,
        FieldVerificationStatus::Verified,
        FieldClaimInput {
            field_name: String::new(),
            proposed_value: serde_json::Value::Null,
            expected_format: None,
            expected_unit: None,
            numeric_tolerance_rel: None,
            cited_unit_id: None,
            cited_doc_id: None,
            cited_byte_start: None,
            cited_byte_end: None,
            cited_excerpt: None,
            source_is_model_guess: false,
        },
    );
}
