use std::sync::Arc;

use pagesift_api::Engine;
use pagesift_compute::ComputeEngine;
use pagesift_compute::run_learn::{ExecutionBudgetSnapshot, RunComputeRequest};
use pagesift_compute::types::{CalcOp, CalcRequest, MissingPolicy, PrecisionSpec};
use pagesift_graph::resolve::EpistemicKind;
use pagesift_mesh::link::InMemoryMeshTransport;
use pagesift_mesh::memory::{MemoryEntry, MemoryKind, MemoryVerificationStatus};
use pagesift_mesh::trust::{AclPolicy, TenantContext};
use pagesift_mesh::{MeshConfig, MeshService};
use pagesift_store::{Config as StoreConfig, Store};
use serde_json::json;
use tempfile::tempdir;

use crate::compute::build_compute_service;
use crate::engine::{Scraper, ScraperConfig};

#[tokio::test]
async fn compute_service_multi_tenant_and_mesh_facts_fetcher_bridge() {
    let dir = tempdir().expect("dir");
    let store = Store::open(StoreConfig::new(dir.path())).expect("open store");
    let scraper = Scraper::new(ScraperConfig {
        store: Some(store.clone()),
        ..Default::default()
    })
    .expect("scraper");

    // 1. Seed Mesh shared memory for tenant-alpha with two revenue observations.
    let mesh = MeshService::new(
        Arc::new(store.clone()),
        Arc::new(InMemoryMeshTransport::new()),
        MeshConfig::default(),
    );
    let auth = TenantContext::new("tenant-alpha", "alice", 5, ["*".to_owned()], true);
    for (idx, (period, val, ts)) in [("2025Q2", 100.0, 1_000u64), ("2025Q3", 135.0, 2_000u64)]
        .into_iter()
        .enumerate()
    {
        mesh.put_memory(
            &auth,
            MemoryEntry {
                memory_id: format!("mem-capex-{idx}"),
                kind: MemoryKind::SemanticFact,
                origin_node: "node-fin".to_owned(),
                version: (idx + 1) as u64,
                valid_until_ms: None,
                acl: AclPolicy::open_for_tenant("tenant-alpha"),
                entity_scope: vec!["alpha_capex".to_owned()],
                verification_status: MemoryVerificationStatus::LocallyVerified,
                epistemic_kind: EpistemicKind::Evidence,
                reuse_gain_ms: 50.0,
                ewma_hit_rate: 0.9,
                reverify_cost: 0.5,
                bytes: 0,
                pinned_evidence: false,
                payload: json!({
                    "seriesId": "alpha_capex",
                    "entityId": "ALPHA",
                    "metricKey": "capex",
                    "period": period,
                    "value": val,
                    "sourceUrl": format!("https://filings.example/alpha/{period}")
                }),
                created_at_ms: ts,
            },
        )
        .expect("put memory");
    }

    // 2. Run delegated Compute using remote_series_keys -> bridged via EngineMeshFactsFetcher!
    let svc_alpha = build_compute_service(&scraper, Some("tenant-alpha"), true).expect("svc alpha");
    let run_req = RunComputeRequest {
        request_id: "run-bridge-1".to_owned(),
        calc_request: Some(CalcRequest {
            calc_id: "clc-bridge-1".to_owned(),
            formula_id: "capex_growth".to_owned(),
            op: CalcOp::GrowthRate,
            inputs: Vec::new(),
            weights: Vec::new(),
            matrix_lhs: None,
            matrix_rhs: None,
            precision: PrecisionSpec::default(),
            missing_policy: MissingPolicy::Reject,
            correlation: 0.0,
            skip_align_check: false,
        }),
        recipe_id: None,
        recipe_version: None,
        recipe_bindings: Default::default(),
        remote_series_keys: vec!["alpha_capex".to_owned()],
        budget: ExecutionBudgetSnapshot::from(&pagesift_flow::ExecutionBudget::default()),
        precision: PrecisionSpec::default(),
        decision_threshold: None,
    };
    let art = svc_alpha
        .run_delegated(&run_req)
        .expect("delegated run with MeshFactsFetcher bridge");
    assert!((art.values[0] - 0.35).abs() < 1e-9, "got {:?}", art.values);

    // 3. Tenant isolation: tenant-beta MUST NOT see tenant-alpha's bridged series or artifacts.
    let svc_beta = build_compute_service(&scraper, Some("tenant-beta"), true).expect("svc beta");
    assert!(svc_beta.get_calc("clc-bridge-1").unwrap().is_none());
    assert!(svc_beta.run_delegated(&run_req).is_err());

    // 4. Shorthand Engine::compute JSON dispatch + scenario isolation rejection.
    let calc_out = scraper
        .compute(
            Some("tenant-alpha"),
            json!({
                "action": "calc",
                "op": "growth_rate",
                "metric": "capex",
                "basePeriod": "2025Q2",
                "currPeriod": "2025Q3",
                "base": 100.0,
                "curr": 135.0,
                "unit": "ratio"
            }),
        )
        .await
        .expect("shorthand calc");
    assert!((calc_out["value"].as_f64().unwrap() - 0.35).abs() < 1e-9);

    let iso_err = scraper
        .compute(
            Some("tenant-alpha"),
            json!({
                "action": "scenario",
                "scenarioId": "scen-try-fact",
                "evidenceKind": "evidence"
            }),
        )
        .await
        .expect_err("must reject elevating scenario to evidence");
    assert_eq!(iso_err.code, pagesift_api::ErrorCode::AssertionFailed);
}
