use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use pagesift_flow::ExecutionBudget;
use pagesift_graph::context::{KnowledgeUnit, UnitKind, UnitLineage, UnitLocation, UnitStatus};
use pagesift_graph::corroborate::ClaimRecord;
use pagesift_graph::evidence::{EvidenceAlignment, EvidenceSpan, ExtractionMethod, RawFieldTrace};
use pagesift_graph::model::{DocNode, SourceKind};
use pagesift_graph::provenance::ProvenanceEdge;
use pagesift_graph::resolve::{EpistemicKind, EvidencePolarity, EvidenceRef};
use pagesift_store::{Config, Store};
use serde_json::json;

use crate::bundle::{
    BundleExportSpec, ConclusionDepEdge, KnowledgeBundle, ManifestDigest, RebuildableDerivedAsset,
};
use crate::events::{EventDisposition, MeshEvent, MeshEventKind, RevocationPayload};
use crate::learn::NodeCapabilityScore;
use crate::link::{
    FederatedQueryRequest, InMemoryMeshTransport, MatchedKnowledgeHit, NodeAvailability,
    NodeDescriptor, NodeHitBatch, SimulatedNodeBehavior,
};
use crate::match_align::{MatchCandidate, MatchRelation};
use crate::memory::{MemoryEntry, MemoryKind, MemoryVerificationStatus};
use crate::team::{OpenGap, SynthesisConflict, WorkPackage, WorkPackageStatus};
use crate::trust::{
    AclPolicy, ForwardedProvenance, LeakageAggregateItem, LeakageCheckInput, MIN_AGG_GROUP_SIZE,
    TenantContext,
};
use crate::{ExecutionBudgetSnapshot, MeshConfig, MeshError, MeshProvider, MeshService};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TestDir {
    path: PathBuf,
}

impl TestDir {
    fn new(prefix: &str) -> Self {
        let base = std::env::var_os("CARGO_TARGET_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("pagesift-mesh-tests");
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = base.join(format!("{prefix}-{}-{id}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create test dir");
        Self { path }
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn open_store(dir: &TestDir) -> Arc<Store> {
    Arc::new(Store::open(Config::new(&dir.path)).expect("open store"))
}

fn tenant_ctx(tenant: &str, actor: &str, clearance: u8, allow_derived: bool) -> TenantContext {
    TenantContext::new(tenant, actor, clearance, ["*".to_owned()], allow_derived)
}

fn make_node(node_id: &str, tenant: &str, domains: &[&str], rtt: u32) -> NodeDescriptor {
    NodeDescriptor {
        node_id: node_id.to_owned(),
        endpoint_url: None,
        domains: domains.iter().map(|s| (*s).to_owned()).collect(),
        freshness_ms: 1000,
        acl_tenants: [tenant.to_owned()].into_iter().collect(),
        max_bundle_bytes: 8 * 1024 * 1024,
        avg_rtt_ms: rtt,
        capability_version: 1,
        trust_tier: 8,
        revoked: false,
    }
}

fn make_unit(unit_id: &str, rev_num: u64, url: &str, text: &str) -> KnowledgeUnit {
    let content_hash = blake3::hash(text.as_bytes()).to_hex().to_string();
    KnowledgeUnit {
        unit_id: unit_id.to_owned(),
        revision_id: format!("urev_{rev_num}"),
        content_hash,
        kind: UnitKind::ClaimFact,
        text: text.to_owned(),
        tokens: text.split_whitespace().count().max(1),
        subject_key: None,
        entity_anchors: vec!["SKU-100".to_owned()],
        has_negation_or_qualifier: false,
        has_units_or_currency: true,
        location: UnitLocation {
            doc_id: format!("doc_{unit_id}"),
            resource_key: url.to_owned(),
            source_url: url.to_owned(),
            source_kind: SourceKind::Html,
            block_ids: vec![format!("blk_{unit_id}")],
            byte_start: 0,
            byte_end: text.len(),
            page_number: None,
            heading_path: vec!["Pricing".to_owned()],
            code_language: None,
            table_meta: None,
        },
        lineage: UnitLineage::created(),
        status: UnitStatus::Active,
        temporal: None,
        origin_root: url.to_owned(),
        origin_independent: true,
        claim_ids: vec![format!("clm_{unit_id}")],
        evidence_spans: Vec::new(),
        observed_at_ms: 1_700_000_000_000,
    }
}

fn make_claim_record(unit_id: &str, url: &str, val: &str) -> ClaimRecord {
    let trace = RawFieldTrace {
        field_path: "/price".into(),
        field_name: "price".into(),
        value: json!(val),
        raw_quote: val.into(),
        attr_name: None,
        method: ExtractionMethod::CssSelector {
            selector: ".price".into(),
            relocated_from: None,
            step: None,
        },
        source_url: None,
        visible_in_dom: true,
    };
    let span = EvidenceSpan {
        doc_id: format!("doc_{unit_id}"),
        url: url.into(),
        block_id: Some(format!("blk_{unit_id}")),
        chunk_idx: None,
        start: Some(0),
        end: Some(val.len()),
        excerpt: val.into(),
        confidence: 1.0,
        alignment: EvidenceAlignment::ExactBlock,
        verified: true,
        field_path: "/price".into(),
        method: trace.method.clone(),
    };
    ClaimRecord::from_trace(
        "sku:SKU-100",
        url,
        &format!("doc_{unit_id}"),
        url,
        SourceKind::Html,
        "http",
        1_700_000_000_000,
        None,
        &trace,
        span,
    )
}

fn make_evidence_ref(unit_id: &str, rev: u64, url: &str) -> EvidenceRef {
    EvidenceRef {
        evidence_id: EvidenceRef::compute_id(
            unit_id,
            &format!("urev_{rev}"),
            EvidencePolarity::Supports,
        ),
        epistemic_kind: EpistemicKind::Evidence,
        polarity: EvidencePolarity::Supports,
        unit_id: unit_id.to_owned(),
        revision_id: format!("urev_{rev}"),
        content_hash: "h".into(),
        doc_id: format!("doc_{unit_id}"),
        resource_key: url.to_owned(),
        source_url: url.to_owned(),
        origin_root: url.to_owned(),
        origin_independent: true,
        byte_start: 0,
        byte_end: 12,
        page_number: None,
        heading_path: vec!["Pricing".into()],
        observed_at_ms: 1_700_000_000_000,
        valid_from: None,
        valid_until: None,
        unit_status: UnitStatus::Active,
        excerpt: "$49/mo".into(),
        explicitly_cited: true,
        match_reason: "exact".into(),
    }
}

#[tokio::test]
async fn link_partial_unavailable_distinct_from_absent() {
    let dir = TestDir::new("link-partial");
    let store = open_store(&dir);
    let transport = Arc::new(InMemoryMeshTransport::new());
    let svc = MeshService::new(store, transport.clone(), MeshConfig::default());
    let auth = tenant_ctx("t-alpha", "agent-1", 5, true);

    svc.register_node(&auth, make_node("node-a", "t-alpha", &["pricing"], 10))
        .unwrap();
    svc.register_node(&auth, make_node("node-b", "t-alpha", &["pricing"], 15))
        .unwrap();
    svc.register_node(&auth, make_node("node-c", "t-alpha", &["pricing"], 20))
        .unwrap();

    transport.set_node_behavior(
        "node-a",
        SimulatedNodeBehavior::Respond(NodeHitBatch {
            node_id: "node-a".into(),
            rtt_ms: 12,
            hits: vec![MatchedKnowledgeHit {
                hit_id: "hit-a1".into(),
                entity_id: "SKU-100".into(),
                field_name: "price".into(),
                value: json!("$49/mo"),
                context_currency: Some("USD".into()),
                source_url: "https://vendor.example.com/pricing".into(),
                origin_root: Some("https://vendor.example.com/pricing".into()),
                provenance: ForwardedProvenance {
                    origin_node: "node-a".into(),
                    forwarder_node: None,
                    origin_trust_tier: 8,
                    forwarder_trust_tier: 8,
                },
                acl: AclPolicy::open_for_tenant("t-alpha"),
                epistemic_kind: EpistemicKind::SourceClaim,
                observed_at_ms: 1_700_000_000_000,
                valid_window_ms: None,
                relevance_score: 0.95,
            }],
        }),
    );
    transport.set_node_behavior("node-b", SimulatedNodeBehavior::TimedOut { delay_ms: 30 });
    transport.set_node_behavior(
        "node-c",
        SimulatedNodeBehavior::Denied("peer acl denied".into()),
    );

    let budget = ExecutionBudget::cpu_only(4, 32 * 1024 * 1024, Some(10));
    let req = FederatedQueryRequest {
        query_id: "q1".into(),
        topic: "sku-100 price".into(),
        domains: ["pricing".to_owned()].into_iter().collect(),
        entities: vec!["SKU-100".into()],
        time_range: None,
        max_nodes: 3,
        max_freshness_ms: Some(10_000),
        is_aggregate: false,
        budget: ExecutionBudgetSnapshot::from_flow_budget(budget),
    };

    let resp = svc.federated_query(req, &auth).await.unwrap();
    assert!(
        resp.partial,
        "unavailable/timedout/denied must set partial=true"
    );
    assert_eq!(resp.results.len(), 1);
    let statuses: BTreeMap<String, NodeAvailability> = resp.node_statuses.into_iter().collect();
    assert_eq!(statuses.get("node-a"), Some(&NodeAvailability::Available));
    assert_eq!(statuses.get("node-b"), Some(&NodeAvailability::TimedOut));
    assert_eq!(statuses.get("node-c"), Some(&NodeAvailability::Denied));
}

#[test]
fn match_origin_root_collapses_cross_node_mirrors() {
    let dir = TestDir::new("match-origin");
    let store = open_store(&dir);
    let transport = Arc::new(InMemoryMeshTransport::new());
    let svc = MeshService::new(store.clone(), transport, MeshConfig::default());
    let auth = tenant_ctx("t-alpha", "agent-1", 5, true);

    let provenance = vec![ProvenanceEdge::DuplicateOf {
        source_url: "https://mirror.news.org/announce-100".into(),
        canonical_url: "https://official.example.com/announce-100".into(),
        reason: "mirror".into(),
    }];
    let make_doc = |doc_id: &str, url: &str| DocNode {
        doc_id: doc_id.to_owned(),
        resource_key: url.to_owned(),
        requested_url: url.to_owned(),
        final_url: url.to_owned(),
        canonical_url: None,
        source_kind: SourceKind::Html,
        observed_at_ms: 100,
        status_code: 200,
        engine: "http".into(),
        content_hash: Some("h1".into()),
        raw_hash: None,
        text_hash: None,
        etag: None,
        last_modified: None,
        title: None,
    };
    let nodes = vec![
        make_doc("d1", "https://official.example.com/announce-100"),
        make_doc("d2", "https://mirror.news.org/announce-100"),
    ];
    let candidates = vec![
        MatchCandidate {
            candidate_id: "c1".into(),
            node_id: "node-a".into(),
            entity_id: "SKU-100".into(),
            field_name: "price".into(),
            value: json!("$49/mo"),
            context_currency: Some("USD".into()),
            source_url: "https://official.example.com/announce-100".into(),
            origin_root: None,
            valid_window_ms: Some((100, 200)),
            aliases: Vec::new(),
        },
        MatchCandidate {
            candidate_id: "c2".into(),
            node_id: "node-b".into(),
            entity_id: "sku_100".into(),
            field_name: "价格".into(),
            value: json!("USD 49.00 per month"),
            context_currency: None,
            source_url: "https://mirror.news.org/announce-100".into(),
            origin_root: None,
            valid_window_ms: Some((150, 250)),
            aliases: Vec::new(),
        },
        MatchCandidate {
            candidate_id: "c3".into(),
            node_id: "node-c".into(),
            entity_id: "SKU-100".into(),
            field_name: "price".into(),
            value: json!("€49/mo"),
            context_currency: Some("EUR".into()),
            source_url: "https://eu-dist.example.net/sku-100".into(),
            origin_root: None,
            valid_window_ms: Some((100, 200)),
            aliases: Vec::new(),
        },
    ];

    let outcome = svc
        .match_entities_with_lineage(&candidates, &nodes, &provenance, &auth)
        .unwrap();
    assert_eq!(outcome.collapsed_origin_roots, 1);
    // official + mirror collapse to 1 root, eu-dist is 2nd root => 2 independent roots total
    assert_eq!(outcome.independent_origin_roots.len(), 2);
    // c1 vs c2 is EquivalentAlias; c1 vs c3 and c2 vs c3 are Conflicts (USD vs EUR never force-merged!)
    assert_eq!(outcome.conflict_count, 2);
    assert!(outcome.links.iter().any(|l| l.left_candidate_id == "c1"
        && l.right_candidate_id == "c2"
        && l.relation == MatchRelation::EquivalentAlias));
    assert!(
        outcome
            .links
            .iter()
            .any(|l| l.right_candidate_id == "c3" && l.relation == MatchRelation::Conflict)
    );

    // Reversible unlink persists
    let first_id = outcome.links[0].match_id.clone();
    let unlinked = svc.unlink_match(&auth, &first_id).unwrap();
    assert!(!unlinked.active);
    let m = store.mesh_for(Some("t-alpha"));
    let persisted: crate::match_align::EntityMatchLink =
        serde_json::from_slice(&m.get_raw("mmtc", &[&first_id]).unwrap().unwrap()).unwrap();
    assert!(!persisted.active);
}

#[test]
fn bundle_set_diff_yolowzstd_and_blake3_integrity() {
    let dir = TestDir::new("bundle-zstd");
    let store = open_store(&dir);
    let transport = Arc::new(InMemoryMeshTransport::new());
    let svc = MeshService::new(store, transport, MeshConfig::default());
    let auth = tenant_ctx("t-alpha", "agent-1", 5, true);

    let units: Vec<KnowledgeUnit> = (1..=6)
        .map(|i| {
            make_unit(
                &format!("u{i}"),
                1,
                &format!("https://docs.example.com/p{i}"),
                &format!("Detailed specification unit {i} with repeated telemetry metrics and standard clauses for compression benchmark"),
            )
        })
        .collect();
    let claims: Vec<ClaimRecord> = (1..=6)
        .map(|i| {
            make_claim_record(
                &format!("u{i}"),
                &format!("https://docs.example.com/p{i}"),
                "$49/mo",
            )
        })
        .collect();
    let evs: Vec<EvidenceRef> = (1..=6)
        .map(|i| {
            make_evidence_ref(
                &format!("u{i}"),
                1,
                &format!("https://docs.example.com/p{i}"),
            )
        })
        .collect();

    let mut full_bundle = KnowledgeBundle {
        format_version: 1,
        bundle_id: "bnd-1".into(),
        source_node: "node-a".into(),
        created_at_ms: 1000,
        incremental: false,
        docs: vec![],
        units: units.clone(),
        claims,
        evidence_refs: evs,
        conclusion_deps: vec![ConclusionDepEdge {
            conclusion_id: "con-1".into(),
            depends_on_unit_ids: vec!["u6".into()],
            depends_on_conclusion_ids: vec![],
        }],
        origin_roots: BTreeMap::new(),
        derived_assets: vec![RebuildableDerivedAsset {
            asset_id: "emb-idx".into(),
            kind: "sketch".into(),
            rebuildable: true,
            source_unit_ids: vec!["u6".into()],
            hint_payload: json!({"dims": 64}),
        }],
    };

    let budget = ExecutionBudgetSnapshot::from_flow_budget(ExecutionBudget::cpu_only(
        2,
        8 * 1024 * 1024,
        Some(2000),
    ));

    let full_encoded = svc
        .export_bundle(
            BundleExportSpec {
                bundle_id: "bnd-1".into(),
                source_node: "node-a".into(),
                bundle: full_bundle.clone(),
                since_manifest: None,
                compress_level: None,
                budget,
            },
            &auth,
        )
        .unwrap();
    assert_eq!(full_encoded.exported_unit_count, 6);
    assert!(!full_encoded.incremental);

    // Remote already has u1..=u5; u6 gets revised to rev 2
    let remote_manifest = ManifestDigest::from_units(&units[..5]);
    full_bundle.units[5].revision_id = "urev_2".into();
    full_bundle.units[5].content_hash = blake3::hash(b"updated u6").to_hex().to_string();

    let inc_encoded = svc
        .export_bundle(
            BundleExportSpec {
                bundle_id: "bnd-1-inc".into(),
                source_node: "node-a".into(),
                bundle: full_bundle,
                since_manifest: Some(remote_manifest),
                compress_level: None,
                budget,
            },
            &auth,
        )
        .unwrap();
    assert!(inc_encoded.incremental);
    assert_eq!(inc_encoded.exported_unit_count, 1);
    assert!(inc_encoded.compressed_len < full_encoded.compressed_len);

    // Tamper test -> must return IntegrityMismatch
    let mut tampered_frame: crate::bundle::BundleWireFrame =
        serde_json::from_slice(&inc_encoded.wire_bytes).unwrap();
    tampered_frame.payload_blake3 = "0".repeat(64);
    let tampered_bytes = serde_json::to_vec(&tampered_frame).unwrap();
    assert!(matches!(
        svc.import_bundle(&tampered_bytes, &auth, &budget),
        Err(MeshError::IntegrityMismatch { .. })
    ));

    // Valid import -> integrity_verified == true, content_trusted == false, units Unverified, evidence SourceClaim
    let report = svc
        .import_bundle(&inc_encoded.wire_bytes, &auth, &budget)
        .unwrap();
    assert!(report.integrity_verified);
    assert!(!report.content_trusted);
    assert_eq!(report.imported_units, 1);
    assert!(matches!(
        report.downgraded_bundle.units[0].status,
        UnitStatus::Unverified { .. }
    ));
    assert_eq!(
        report.downgraded_bundle.evidence_refs[0].epistemic_kind,
        EpistemicKind::SourceClaim
    );
}

#[test]
fn memory_value_eviction_preserves_evidence_and_requires_local_verify() {
    let dir = TestDir::new("memory-evict");
    let store = open_store(&dir);
    let transport = Arc::new(InMemoryMeshTransport::new());
    let cfg = MeshConfig {
        memory_capacity_bytes: 900,
        ..MeshConfig::default()
    };
    let svc = MeshService::new(store, transport, cfg);
    let auth = tenant_ctx("t-alpha", "agent-1", 5, true);

    // 1. Pinned historical evidence (lowest retain score if evaluated, but MUST NEVER be evicted!)
    svc.put_memory(
        &auth,
        MemoryEntry {
            memory_id: "mem-evid".into(),
            kind: MemoryKind::SemanticFact,
            origin_node: "node-a".into(),
            version: 1,
            valid_until_ms: None,
            acl: AclPolicy::open_for_tenant("t-alpha"),
            entity_scope: vec!["SKU-100".into()],
            verification_status: MemoryVerificationStatus::UnverifiedExternal,
            epistemic_kind: EpistemicKind::Evidence,
            reuse_gain_ms: 1.0,
            ewma_hit_rate: 0.01,
            reverify_cost: 10.0,
            bytes: 350,
            pinned_evidence: true,
            payload: json!({"fact": "historical evidence"}),
            created_at_ms: 100,
        },
    )
    .unwrap();

    // 2. Low-value procedural cache entry (candidate for eviction)
    svc.put_memory(
        &auth,
        MemoryEntry {
            memory_id: "mem-low".into(),
            kind: MemoryKind::ProceduralPattern,
            origin_node: "node-a".into(),
            version: 1,
            valid_until_ms: None,
            acl: AclPolicy::open_for_tenant("t-alpha"),
            entity_scope: vec!["SKU-100".into()],
            verification_status: MemoryVerificationStatus::UnverifiedExternal,
            epistemic_kind: EpistemicKind::Inference,
            reuse_gain_ms: 2.0,
            ewma_hit_rate: 0.05,
            reverify_cost: 5.0,
            bytes: 400,
            pinned_evidence: false,
            payload: json!({"hint": "low value"}),
            created_at_ms: 101,
        },
    )
    .unwrap();

    // 3. High-value procedural entry pushing total > 900 bytes -> must evict mem-low, preserve mem-evid!
    let evict = svc
        .put_memory(
            &auth,
            MemoryEntry {
                memory_id: "mem-high".into(),
                kind: MemoryKind::ResearchOutcome,
                origin_node: "node-b".into(),
                version: 1,
                valid_until_ms: Some(5_000),
                acl: AclPolicy::open_for_tenant("t-alpha"),
                entity_scope: vec!["SKU-100".into()],
                verification_status: MemoryVerificationStatus::LocallyVerified,
                epistemic_kind: EpistemicKind::Conclusion,
                reuse_gain_ms: 500.0,
                ewma_hit_rate: 0.9,
                reverify_cost: 0.1,
                bytes: 400,
                pinned_evidence: false,
                payload: json!({"summary": "high value"}),
                created_at_ms: 102,
            },
        )
        .unwrap();

    assert_eq!(evict.evicted_ids, vec!["mem-low".to_string()]);
    assert_eq!(evict.preserved_evidence_count, 1);

    let reads = svc.read_memory(&auth, Some("SKU-100"), 1_000).unwrap();
    let by_id: BTreeMap<String, _> = reads
        .into_iter()
        .map(|r| (r.entry.memory_id.clone(), r))
        .collect();
    assert!(by_id.contains_key("mem-evid"));
    assert!(!by_id.contains_key("mem-low"));
    // UnverifiedExternal Evidence must be downgraded to SourceClaim with requires_local_verification=true!
    let evid_read = &by_id["mem-evid"];
    assert_eq!(
        evid_read.effective_epistemic_kind,
        EpistemicKind::SourceClaim
    );
    assert!(evid_read.requires_local_verification);
    // LocallyVerified remains Conclusion
    assert_eq!(
        by_id["mem-high"].effective_epistemic_kind,
        EpistemicKind::Conclusion
    );
    assert!(!by_id["mem-high"].requires_local_verification);

    // Applicability horizon check (now_ms = 6_000 > valid_until_ms = 5_000 excludes mem-high)
    let after_expiry = svc.read_memory(&auth, Some("SKU-100"), 6_000).unwrap();
    assert!(!after_expiry.iter().any(|r| r.entry.memory_id == "mem-high"));

    // Cross-tenant unauthorized read returns empty
    let other_auth = tenant_ctx("t-beta", "agent-2", 5, true);
    assert!(
        svc.read_memory(&other_auth, Some("SKU-100"), 1_000)
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn events_idempotent_out_of_order_and_revocation_stop() {
    let dir = TestDir::new("events-ooo-rev");
    let store = open_store(&dir);
    let transport = Arc::new(InMemoryMeshTransport::new());
    let svc = MeshService::new(store, transport, MeshConfig::default());
    let auth = tenant_ctx("t-alpha", "agent-1", 5, true);
    svc.register_node(&auth, make_node("node-src", "t-alpha", &["tech"], 10))
        .unwrap();

    let mk_evt = |seq: u64, kind: MeshEventKind| MeshEvent {
        event_id: format!("evt-{seq}"),
        origin_node_id: "node-src".into(),
        stream_epoch: 1,
        seq,
        kind,
        affected_ids: vec!["u1".into()],
        rev_epoch: 0,
        timestamp_ms: 1000 + seq,
    };

    // Out of order: 3, 1, 2, 2(dup)
    let r = svc
        .consume_events(
            "node-src",
            vec![
                mk_evt(
                    3,
                    MeshEventKind::UnitChanged {
                        unit_id: "u3".into(),
                        revision_id: "r1".into(),
                    },
                ),
                mk_evt(
                    1,
                    MeshEventKind::UnitChanged {
                        unit_id: "u1".into(),
                        revision_id: "r1".into(),
                    },
                ),
                mk_evt(
                    2,
                    MeshEventKind::UnitChanged {
                        unit_id: "u2".into(),
                        revision_id: "r1".into(),
                    },
                ),
                mk_evt(
                    2,
                    MeshEventKind::UnitChanged {
                        unit_id: "u2".into(),
                        revision_id: "r1".into(),
                    },
                ),
            ],
            &auth,
        )
        .unwrap();

    assert_eq!(r.contiguous_seq, 3);
    assert_eq!(
        r.applied_events.iter().map(|e| e.seq).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert_eq!(
        r.dispositions,
        vec![
            EventDisposition::BufferedOutOfOrder(3),
            EventDisposition::Applied(1),
            EventDisposition::Applied(2),
            EventDisposition::Applied(3),
            EventDisposition::DuplicateIgnored(2),
        ]
    );

    // Out-of-window gap triggers SequenceGap resync signal
    assert!(matches!(
        svc.consume_events(
            "node-src",
            vec![mk_evt(
                100,
                MeshEventKind::BundleAvailable {
                    bundle_id: "b99".into()
                }
            )],
            &auth
        ),
        Err(MeshError::SequenceGap {
            expected: 4,
            actual: 100,
            ..
        })
    ));

    // Revocation event immediately halts batch and blocks subsequent operations
    let rev_report = svc
        .consume_events(
            "node-src",
            vec![
                mk_evt(
                    4,
                    MeshEventKind::Revocation(RevocationPayload {
                        subject_id: "node-src".into(),
                        reason: "compromised credential".into(),
                    }),
                ),
                mk_evt(
                    5,
                    MeshEventKind::BundleAvailable {
                        bundle_id: "should-not-process".into(),
                    },
                ),
            ],
            &auth,
        )
        .unwrap();
    assert!(rev_report.revocation_triggered);
    assert!(rev_report.applied_events.is_empty());

    // Subsequent publish/consume from node-src is immediately blocked
    assert!(matches!(
        svc.publish_event(
            mk_evt(
                6,
                MeshEventKind::BundleAvailable {
                    bundle_id: "b100".into()
                }
            ),
            &auth
        ),
        Err(MeshError::Revoked(_, _))
    ));
}

#[test]
fn trust_anti_derived_leakage_blocks_unauthorized_aggregate() {
    let dir = TestDir::new("trust-leakage");
    let store = open_store(&dir);
    let transport = Arc::new(InMemoryMeshTransport::new());
    let svc = MeshService::new(store, transport, MeshConfig::default());

    let restricted_caller = tenant_ctx("t-guest", "guest-1", 1, true);
    let no_derived_caller = tenant_ctx("t-alpha", "agent-1", 10, false);

    // Pool has 2 private items from t-alpha + 1 public item => guest cannot aggregate/probe private set
    let items = vec![
        LeakageAggregateItem {
            item_id: "priv-1".into(),
            acl: AclPolicy::private_for("t-alpha", 5, ["finance".into()]),
            provenance: ForwardedProvenance {
                origin_node: "node-c".into(),
                forwarder_node: Some("node-b".into()),
                origin_trust_tier: 3,
                forwarder_trust_tier: 9,
            },
            payload_digest: "d1".into(),
        },
        LeakageAggregateItem {
            item_id: "priv-2".into(),
            acl: AclPolicy::private_for("t-alpha", 5, ["finance".into()]),
            provenance: ForwardedProvenance {
                origin_node: "node-c".into(),
                forwarder_node: Some("node-b".into()),
                origin_trust_tier: 3,
                forwarder_trust_tier: 9,
            },
            payload_digest: "d2".into(),
        },
        LeakageAggregateItem {
            item_id: "pub-1".into(),
            acl: AclPolicy::open_for_tenant("t-guest"),
            provenance: ForwardedProvenance {
                origin_node: "node-a".into(),
                forwarder_node: None,
                origin_trust_tier: 7,
                forwarder_trust_tier: 7,
            },
            payload_digest: "d3".into(),
        },
    ];

    let probe_req = LeakageCheckInput {
        action: "team_summary_probe".into(),
        target_node_id: None,
        is_aggregate_or_derived: true,
        items: items.clone(),
    };
    assert!(matches!(
        svc.authorize_and_check_leakage(&restricted_caller, &probe_req),
        Err(MeshError::DerivedLeakageBlocked(_))
    ));

    // Caller with allow_derived_export=false also blocked
    assert!(matches!(
        svc.authorize_and_check_leakage(&no_derived_caller, &probe_req),
        Err(MeshError::DerivedLeakageBlocked(_))
    ));

    // Non-transitive trust: forwarding node (tier 9) cannot boost origin node (tier 3)
    assert_eq!(items[0].provenance.true_origin(), "node-c");
    assert_eq!(items[0].provenance.effective_trust_tier(), 3);

    // Group >= MIN_AGG_GROUP_SIZE with authorized open items succeeds and logs audit
    let ok_items: Vec<LeakageAggregateItem> = (0..MIN_AGG_GROUP_SIZE)
        .map(|i| LeakageAggregateItem {
            item_id: format!("open-{i}"),
            acl: AclPolicy::open_for_tenant("t-guest"),
            provenance: ForwardedProvenance {
                origin_node: "node-a".into(),
                forwarder_node: None,
                origin_trust_tier: 6,
                forwarder_trust_tier: 6,
            },
            payload_digest: format!("dg-{i}"),
        })
        .collect();
    let ok_out = svc
        .authorize_and_check_leakage(
            &restricted_caller,
            &LeakageCheckInput {
                action: "open_aggregate".into(),
                target_node_id: None,
                is_aggregate_or_derived: true,
                items: ok_items,
            },
        )
        .unwrap();
    assert_eq!(ok_out.permitted_item_ids.len(), MIN_AGG_GROUP_SIZE);
    assert!(!svc.list_audits(&restricted_caller).unwrap().is_empty());
}

#[test]
fn team_jaccard_dedup_and_synthesis_dag_preserves_conflicts_and_gaps() {
    let dir = TestDir::new("team-dag");
    let store = open_store(&dir);
    let transport = Arc::new(InMemoryMeshTransport::new());
    let svc = MeshService::new(store, transport, MeshConfig::default());
    let auth = tenant_ctx("t-alpha", "lead-agent", 5, true);

    let mk_pkg = |id: &str, domain: &str, toks: &[&str], deps: Vec<&str>, cid: &str, root: &str| {
        WorkPackage {
            package_id: id.into(),
            domain: domain.into(),
            subject_keys: ["SKU-100".to_owned()].into_iter().collect(),
            topic_tokens: toks.iter().map(|s| (*s).to_owned()).collect(),
            time_window_ms: Some((1000, 2000)),
            assigned_node: format!("node-{id}"),
            depends_on: deps.into_iter().map(str::to_owned).collect(),
            status: WorkPackageStatus::Completed,
            merged_from_packages: Vec::new(),
            conclusion_id: Some(cid.into()),
            origin_roots: [root.to_owned()].into_iter().collect(),
            open_gaps: if id == "pkg-tech" {
                vec![OpenGap {
                    gap_id: "gap-1".into(),
                    package_id: id.into(),
                    description: "missing Q4 latency benchmark".into(),
                }]
            } else {
                Vec::new()
            },
            conflicts: if id == "pkg-synth" {
                vec![SynthesisConflict {
                    conflict_id: "conf-1".into(),
                    left_package_id: "pkg-fin".into(),
                    right_package_id: "pkg-tech".into(),
                    detail: "pricing tier vs hardware SKU mismatch".into(),
                }]
            } else {
                Vec::new()
            },
            acl: AclPolicy::open_for_tenant("t-alpha"),
            provenance: ForwardedProvenance {
                origin_node: format!("node-{id}"),
                forwarder_node: None,
                origin_trust_tier: 7,
                forwarder_trust_tier: 7,
            },
        }
    };

    let packages = vec![
        mk_pkg(
            "pkg-fin",
            "finance",
            &["revenue", "pricing", "q4"],
            vec![],
            "con-fin",
            "https://sec.gov/10k",
        ),
        // Overlaps >= 0.5 with pkg-fin (same SKU-100 + revenue + pricing + q4) -> merged!
        mk_pkg(
            "pkg-fin-dup",
            "finance",
            &["revenue", "pricing", "q4"],
            vec![],
            "con-dup",
            "https://mirror.example/10k",
        ),
        mk_pkg(
            "pkg-tech",
            "tech",
            &["throughput", "latency"],
            vec!["pkg-fin-dup"],
            "con-tech",
            "https://docs.vendor.io/bench",
        ),
        mk_pkg(
            "pkg-synth",
            "synthesis",
            &["decision"],
            vec!["pkg-fin", "pkg-tech"],
            "con-final",
            "https://internal.report/1",
        ),
    ];

    let plan = svc
        .create_team_plan(&auth, "team-1", "Evaluate SKU-100 viability", packages)
        .unwrap();
    assert_eq!(plan.merged_duplicates, 1);
    assert_eq!(
        plan.packages[1].status,
        WorkPackageStatus::MergedIntoPrimary
    );
    // pkg-tech dependency on pkg-fin-dup was remapped to pkg-fin
    assert_eq!(plan.packages[2].depends_on, vec!["pkg-fin".to_string()]);

    let syn = svc.synthesize_team_plan(&auth, "team-1").unwrap();
    assert_eq!(
        syn.topological_order,
        vec!["pkg-fin", "pkg-tech", "pkg-synth"]
    );
    assert_eq!(syn.preserved_conflicts.len(), 1);
    assert_eq!(syn.open_gaps.len(), 1);
    assert_eq!(syn.conclusion_ids, vec!["con-fin", "con-tech", "con-final"]);
}

#[test]
fn learn_bocpd_changepoint_reset_and_store_reopen_persistence() {
    let dir = TestDir::new("learn-persist");
    let auth = tenant_ctx("t-alpha", "agent-1", 5, true);

    {
        let store = open_store(&dir);
        let transport = Arc::new(InMemoryMeshTransport::new());
        let svc = MeshService::new(store.clone(), transport, MeshConfig::default());
        svc.register_node(&auth, make_node("node-x", "t-alpha", &["finance"], 25))
            .unwrap();

        let m = store.mesh_for(Some("t-alpha"));
        let mut score = NodeCapabilityScore::load_or_new(&m, "node-x").unwrap();
        for i in 0..25u64 {
            score.observe(true, 20.0, 1000 + i);
        }
        assert!(score.posterior_mean() > 0.85);
        let mut resets = 0u64;
        for i in 0..10u64 {
            if score.observe(false, 250.0, 2000 + i) {
                resets += 1;
            }
        }
        assert!(resets >= 1, "BOCPD must reset on sudden regime degradation");
        assert!(score.posterior_mean() < 0.5);
        score.save(&m).unwrap();
    }

    // Reopen Store from disk and verify node & capability score persisted
    let reopened = open_store(&dir);
    let transport2 = Arc::new(InMemoryMeshTransport::new());
    let svc2 = MeshService::new(reopened, transport2, MeshConfig::default());
    let nodes = svc2.discover_nodes(&auth).unwrap();
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].node_id, "node-x");
    let persisted_score = svc2.node_capability_score(&auth, "node-x").unwrap();
    assert!(persisted_score.changepoint_resets >= 1);
    assert!(persisted_score.posterior_mean() < 0.5);
}

#[test]
fn team_cycle_rejected_and_bundle_memory_cap_enforced() {
    let dir = TestDir::new("cycle-budget");
    let store = open_store(&dir);
    let transport = Arc::new(InMemoryMeshTransport::new());
    let svc = MeshService::new(store, transport, MeshConfig::default());
    let auth = tenant_ctx("t-alpha", "agent-1", 5, true);

    let mk_pkg = |id: &str, dep: &str, tok: &str| WorkPackage {
        package_id: id.into(),
        domain: id.into(),
        subject_keys: [id.to_owned()].into_iter().collect(),
        topic_tokens: [tok.to_owned()].into_iter().collect(),
        time_window_ms: None,
        assigned_node: "node-a".into(),
        depends_on: vec![dep.to_owned()],
        status: WorkPackageStatus::Completed,
        merged_from_packages: Vec::new(),
        conclusion_id: Some(format!("con-{id}")),
        origin_roots: [format!("https://ex.com/{id}")].into_iter().collect(),
        open_gaps: Vec::new(),
        conflicts: Vec::new(),
        acl: AclPolicy::open_for_tenant("t-alpha"),
        provenance: ForwardedProvenance {
            origin_node: "node-a".into(),
            forwarder_node: None,
            origin_trust_tier: 7,
            forwarder_trust_tier: 7,
        },
    };
    svc.create_team_plan(
        &auth,
        "cyclic-team",
        "test cycle",
        vec![
            mk_pkg("a", "b", "alpha"),
            mk_pkg("b", "c", "beta"),
            mk_pkg("c", "a", "gamma"),
        ],
    )
    .unwrap();
    assert!(matches!(
        svc.synthesize_team_plan(&auth, "cyclic-team"),
        Err(MeshError::InvalidInput(_))
    ));

    // Bundle import exceeding ExecutionBudget memory_cap_bytes is rejected with BudgetExhausted
    let bundle = KnowledgeBundle {
        format_version: 1,
        bundle_id: "bnd-big".into(),
        source_node: "node-a".into(),
        created_at_ms: 1000,
        incremental: false,
        docs: vec![],
        units: vec![make_unit(
            "u-big",
            1,
            "https://ex.com/big",
            &"telemetry ".repeat(120),
        )],
        claims: vec![],
        evidence_refs: vec![],
        conclusion_deps: vec![],
        origin_roots: BTreeMap::new(),
        derived_assets: vec![],
    };
    let big_budget = ExecutionBudgetSnapshot::from_flow_budget(ExecutionBudget::cpu_only(
        1,
        1024 * 1024,
        Some(1000),
    ));
    let encoded = svc
        .export_bundle(
            BundleExportSpec {
                bundle_id: "bnd-big".into(),
                source_node: "node-a".into(),
                bundle,
                since_manifest: None,
                compress_level: None,
                budget: big_budget,
            },
            &auth,
        )
        .unwrap();
    let tiny_budget =
        ExecutionBudgetSnapshot::from_flow_budget(ExecutionBudget::cpu_only(1, 64, Some(1000)));
    assert!(matches!(
        svc.import_bundle(&encoded.wire_bytes, &auth, &tiny_budget),
        Err(MeshError::BudgetExhausted(_))
    ));
}

#[test]
fn events_revoked_origin_forwarded_via_unrevoked_node_is_blocked() {
    let dir = TestDir::new("events-revoked-origin");
    let store = open_store(&dir);
    let transport = Arc::new(InMemoryMeshTransport::new());
    let svc = MeshService::new(store.clone(), transport, MeshConfig::default());
    let auth = tenant_ctx("t-alpha", "agent-1", 5, true);

    svc.register_node(&auth, make_node("trusted-B", "t-alpha", &["tech"], 10))
        .unwrap();
    svc.register_node(&auth, make_node("untrusted-C", "t-alpha", &["tech"], 10))
        .unwrap();

    svc.revoke_subject(&auth, "untrusted-C", "compromised origin")
        .unwrap();

    let laundered = MeshEvent {
        event_id: "ev-launder-1".into(),
        origin_node_id: "untrusted-C".into(),
        stream_epoch: 1,
        seq: 1,
        kind: MeshEventKind::UnitChanged {
            unit_id: "u-bad".into(),
            revision_id: "r1".into(),
        },
        affected_ids: vec!["u-bad".into()],
        rev_epoch: 0,
        timestamp_ms: 2000,
    };
    let trailing_trusted = MeshEvent {
        event_id: "ev-ok-2".into(),
        origin_node_id: "trusted-B".into(),
        stream_epoch: 1,
        seq: 2,
        kind: MeshEventKind::BundleAvailable {
            bundle_id: "b-trailing".into(),
        },
        affected_ids: vec![],
        rev_epoch: 0,
        timestamp_ms: 2001,
    };

    let report = svc
        .consume_events("trusted-B", vec![laundered, trailing_trusted], &auth)
        .unwrap();
    assert!(report.revocation_triggered);
    assert!(report.applied_events.is_empty());
    assert!(matches!(
        report.dispositions.as_slice(),
        [EventDisposition::RevocationBarrierTriggered { subject_id, .. }] if subject_id == "untrusted-C"
    ));

    let m = store.mesh_for(Some("t-alpha"));
    assert!(
        crate::events::list_events_for_origin(&m, "untrusted-C")
            .unwrap()
            .is_empty()
    );
    assert!(
        crate::events::list_events_for_origin(&m, "trusted-B")
            .unwrap()
            .is_empty()
    );
}

#[test]
fn events_mevt_keys_isolated_across_origin_nodes() {
    let dir = TestDir::new("events-mevt-isolation");
    let store = open_store(&dir);
    let transport = Arc::new(InMemoryMeshTransport::new());
    let svc = MeshService::new(store.clone(), transport, MeshConfig::default());
    let auth = tenant_ctx("t-alpha", "agent-1", 5, true);

    let ev1 = MeshEvent {
        event_id: "ev-n1-1".into(),
        origin_node_id: "node-ev1".into(),
        stream_epoch: 1,
        seq: 1,
        kind: MeshEventKind::UnitChanged {
            unit_id: "u-n1".into(),
            revision_id: "r1".into(),
        },
        affected_ids: vec!["u-n1".into()],
        rev_epoch: 0,
        timestamp_ms: 1001,
    };
    let ev2 = MeshEvent {
        event_id: "ev-n2-1".into(),
        origin_node_id: "node-ev2".into(),
        stream_epoch: 1,
        seq: 1,
        kind: MeshEventKind::UnitChanged {
            unit_id: "u-n2".into(),
            revision_id: "r1".into(),
        },
        affected_ids: vec!["u-n2".into()],
        rev_epoch: 0,
        timestamp_ms: 1002,
    };

    svc.consume_events("node-ev1", vec![ev1.clone()], &auth)
        .unwrap();
    svc.consume_events("node-ev2", vec![ev2.clone()], &auth)
        .unwrap();

    let m = store.mesh_for(Some("t-alpha"));
    let n1_events = crate::events::list_events_for_origin(&m, "node-ev1").unwrap();
    let n2_events = crate::events::list_events_for_origin(&m, "node-ev2").unwrap();
    assert_eq!(n1_events, vec![ev1]);
    assert_eq!(n2_events, vec![ev2]);
    assert_eq!(m.list_parts("mevt", &[]).unwrap().len(), 2);
}

#[tokio::test]
async fn empty_and_whitespace_tenant_or_actor_rejected_across_entrypoints() {
    let dir = TestDir::new("empty-tenant-reject");
    let store = open_store(&dir);
    let transport = Arc::new(InMemoryMeshTransport::new());
    let svc = MeshService::new(store.clone(), transport, MeshConfig::default());

    let empty_tenant = tenant_ctx("", "actor-x", 10, true);
    let blank_tenant = tenant_ctx("   ", "actor-x", 10, true);
    let empty_actor = tenant_ctx("t-alpha", "", 10, true);
    let blank_actor = tenant_ctx("t-alpha", "\t ", 10, true);

    for bad_auth in [&empty_tenant, &blank_tenant, &empty_actor, &blank_actor] {
        assert!(matches!(
            svc.discover_nodes(bad_auth),
            Err(MeshError::Unauthorized(_))
        ));
        assert!(matches!(
            svc.register_node(bad_auth, make_node("node-x", "t-alpha", &["tech"], 10)),
            Err(MeshError::Unauthorized(_))
        ));
        let budget = ExecutionBudgetSnapshot::from_flow_budget(ExecutionBudget::cpu_only(
            2,
            1024 * 1024,
            Some(1000),
        ));
        let req = FederatedQueryRequest {
            query_id: "q-bad".into(),
            topic: "pricing".into(),
            domains: ["tech".to_owned()].into_iter().collect(),
            entities: vec![],
            time_range: None,
            max_nodes: 1,
            max_freshness_ms: None,
            is_aggregate: false,
            budget,
        };
        assert!(matches!(
            svc.federated_query(req, bad_auth).await,
            Err(MeshError::Unauthorized(_))
        ));
        assert!(matches!(
            svc.match_entities(&[], bad_auth),
            Err(MeshError::Unauthorized(_))
        ));
        assert!(matches!(
            svc.import_bundle(b"{}", bad_auth, &budget),
            Err(MeshError::Unauthorized(_))
        ));
        assert!(matches!(
            svc.consume_events("node-a", Vec::new(), bad_auth),
            Err(MeshError::Unauthorized(_))
        ));
        assert!(matches!(
            svc.authorize_and_check_leakage(
                bad_auth,
                &LeakageCheckInput {
                    action: "probe".into(),
                    target_node_id: None,
                    is_aggregate_or_derived: false,
                    items: vec![],
                }
            ),
            Err(MeshError::Unauthorized(_))
        ));
    }

    // Global unscoped namespace must remain completely untouched.
    assert!(store.mesh().list_parts("mnod", &[]).unwrap().is_empty());
}

#[test]
fn node_descriptor_endpoint_url_serde_compat_and_persistence() {
    let legacy_json = serde_json::json!({
        "nodeId": "legacy-node",
        "domains": ["finance"],
        "freshnessMs": 500,
        "aclTenants": ["tenant-a"],
        "maxBundleBytes": 1024,
        "avgRttMs": 20,
        "capabilityVersion": 1,
        "trustTier": 5,
        "revoked": false
    });
    let decoded: NodeDescriptor = serde_json::from_value(legacy_json).expect("decode legacy");
    assert_eq!(decoded.endpoint_url, None);

    let dir = TestDir::new("endpoint_url");
    let store = open_store(&dir);
    let transport = Arc::new(InMemoryMeshTransport::new());
    let svc = MeshService::new(store, transport, MeshConfig::default());
    let auth = tenant_ctx("tenant-a", "alice", 5, true);

    let node = make_node("http-node-1", "tenant-a", &["finance"], 15)
        .with_endpoint_url("http://127.0.0.1:4101");
    svc.register_node(&auth, node).expect("register");
    let nodes = svc.discover_nodes(&auth).expect("discover");
    assert_eq!(nodes.len(), 1);
    assert_eq!(
        nodes[0].endpoint_url.as_deref(),
        Some("http://127.0.0.1:4101")
    );
}
