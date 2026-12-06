//! Engine-level integration tests for all 6 `1.7 Resolve` deep capability extensions:
//! 1. Scope/range/category/set/coverage predicate invalidation via Context -> Live reconcile
//! 2. Multi-step numeric chain & calibration via `resolve::dispatch`
//! 3. Adaptive counter-evidence depth, discriminating queries & coverage/unresearched reporting
//! 4. Howard-VOI Incremental vs Full revalidation scheduler, priority ordering & full consistency
//! 5. Scanned-PDF `BudgetedOcr` reverification with `active_budget()`, R4 GPU guard & `ocr_reverified`
//! 6. Normalized `originRoot` lineage & MCS vulnerability export in `handle_get` / `handle_graph`

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::http::header;
use axum::routing::get;
use pagesift_graph::resolve::{
    ConclusionRecord, EvidenceBelnap, ProofStandard, ResolutionState, RevalidateMode,
    ScopeDependency, ScopeDomainKind,
};
use pagesift_net::resources::{ExecutionBudget, clear_execution_budget, set_execution_budget};
use pagesift_pdf::{OcrInfo, OcrLine, OcrOutput, PageOcr};
use pagesift_stat::decide::{Resource, ShadowPrices};
use serde_json::json;

use crate::context;
use crate::engine::{Scraper, ScraperConfig};
use crate::resolve::{
    dispatch, plan_revalidation, reverify_pdf_bytes_with_budgeted_ocr,
    reverify_scanned_image_with_budgeted_ocr, verify_incremental_full_consistency,
};

static RESOLVE_BUDGET_LOCK: Mutex<()> = Mutex::new(());

struct BudgetGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl BudgetGuard {
    fn set(budget: ExecutionBudget) -> Self {
        let g = RESOLVE_BUDGET_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        set_execution_budget(budget);
        Self { _lock: g }
    }
}

impl Drop for BudgetGuard {
    fn drop(&mut self) {
        clear_execution_budget();
    }
}

#[derive(Debug)]
struct FakeOcr {
    device: &'static str,
    text: String,
    calls: AtomicUsize,
}

impl FakeOcr {
    fn new(device: &'static str, text: &str) -> Self {
        Self {
            device,
            text: text.to_owned(),
            calls: AtomicUsize::new(0),
        }
    }
}

impl PageOcr for FakeOcr {
    fn recognize(
        &self,
        width: u32,
        height: u32,
        _gray: &[u8],
        _deadline: Option<Instant>,
    ) -> Result<OcrOutput, String> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        Ok(OcrOutput {
            lines: vec![OcrLine {
                x0: 0.0,
                y0: 0.0,
                x1: width as f32,
                y1: height as f32,
                text: self.text.clone(),
                score: 0.98,
                formula: false,
            }],
            device: Some(self.device.to_owned()),
            fallback: None,
            partial_error: None,
        })
    }

    fn info(&self) -> OcrInfo {
        OcrInfo {
            engine: "fake-resolve".to_owned(),
            model: "fake-cpu-v1".to_owned(),
            device: self.device.to_owned(),
            fallback: None,
            error: None,
        }
    }
}

fn minimal_scanned_pdf() -> Vec<u8> {
    let content = "q 612 0 0 792 0 0 cm BI /W 2 /H 2 /CS /G /BPC 8 ID \x7f\x7f\x7f\x7f EI Q";
    let objs = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
        "<< /Type /Pages /Count 1 /Kids [3 0 R] >>".to_owned(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R >>".to_owned(),
        format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ),
    ];
    let mut out = b"%PDF-1.7\n".to_vec();
    let mut offsets = Vec::new();
    for (i, o) in objs.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{o}\nendobj\n", i + 1).as_bytes());
    }
    let xref = out.len();
    out.extend_from_slice(b"xref\n0 5\n0000000000 65535 f \n");
    for off in offsets {
        out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!("trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").as_bytes(),
    );
    out
}

fn minimal_png_1x1() -> Vec<u8> {
    vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x00, 0x00, 0x00, 0x00, 0x3A,
        0x7E, 0x9B, 0x55, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x60,
        0x00, 0x00, 0x00, 0x02, 0x00, 0x01, 0xE2, 0x21, 0xBC, 0x33, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ]
}

fn make_test_scraper(dir: &std::path::Path, ocr: Option<Arc<dyn PageOcr>>) -> Scraper {
    let mut sc_cfg = pagesift_store::Config::new(dir);
    sc_cfg.background = false;
    let store = pagesift_store::Store::open(sc_cfg).expect("open store");
    let mut cfg = ScraperConfig::default();
    cfg.fetcher.env_proxy = false;
    cfg.fetcher.ssrf.allow_private_network = true;
    cfg.policy.rate.default_interval = Duration::from_millis(1);
    cfg.policy.rate.per_host_concurrency = 4;
    cfg.store = Some(store);
    cfg.ocr = ocr;
    Scraper::new(cfg).expect("scraper")
}

fn synthetic_conclusion(
    id: &str,
    parents: &[&str],
    state: ResolutionState,
    standard: ProofStandard,
    scope_dep: bool,
    stale_reason: Option<&str>,
) -> ConclusionRecord {
    ConclusionRecord {
        schema_version: 1,
        conclusion_id: id.to_owned(),
        version: 1,
        content_digest: format!("rcdg_{id}"),
        epistemic_kind: pagesift_graph::resolve::EpistemicKind::Conclusion,
        domain: Some("pricing".to_owned()),
        query: None,
        answer_text: format!("claim {id}"),
        belnap: EvidenceBelnap::SUPPORTED,
        state,
        proof_standard: standard,
        claims: Vec::new(),
        scope: ScopeDependency {
            domain_kind: ScopeDomainKind::OpenWorld,
            has_negative_or_universal_dependency: scope_dep,
            ..ScopeDependency::default()
        },
        assumptions: Vec::new(),
        exceptions: Vec::new(),
        parent_conclusion_ids: parents.iter().map(|s| (*s).to_owned()).collect(),
        dependent_unit_ids: Vec::new(),
        dependent_resource_keys: Vec::new(),
        origin_roots: Vec::new(),
        independent_support_roots: Vec::new(),
        independent_refute_roots: Vec::new(),
        provenance: None,
        cut_set_analysis: None,
        unresolved_gaps: Vec::new(),
        counter_audit: None,
        corrections: Vec::new(),
        stale_reason: stale_reason.map(str::to_owned),
        verifier_version: "resolve-det-v1".to_owned(),
        model_id: None,
        created_at_ms: 1,
        updated_at_ms: 1,
        checked_at_ms: 1,
    }
}

#[test]
fn voi_scheduler_decides_incremental_vs_full_and_prioritizes_fanout_and_risk_topologically() {
    let low_prices = ShadowPrices::default()
        .with(Resource::Cpu, 0.05)
        .with(Resource::Memory, 0.05);
    let high_prices = ShadowPrices::default()
        .with(Resource::Cpu, 500.0)
        .with(Resource::Memory, 500.0);

    // 5 conclusions: p_high (fanout 2, ClearAndConvincing) -> c_mid -> c_leaf; p_low (fanout 0, Scintilla); s_clean
    let p_high = synthetic_conclusion(
        "p_high",
        &[],
        ResolutionState::StalePendingRevalidation,
        ProofStandard::ClearAndConvincing,
        true,
        Some("scope_expanded_new_record:s"),
    );
    let c_mid = synthetic_conclusion(
        "c_mid",
        &["p_high"],
        ResolutionState::StalePendingRevalidation,
        ProofStandard::Preponderance,
        false,
        Some("upstream_evidence_changed:s"),
    );
    let c_leaf = synthetic_conclusion(
        "c_leaf",
        &["c_mid"],
        ResolutionState::Supported,
        ProofStandard::Preponderance,
        false,
        None,
    );
    let p_low = synthetic_conclusion(
        "p_low",
        &[],
        ResolutionState::StalePendingRevalidation,
        ProofStandard::Scintilla,
        false,
        Some("observation_lost_pending_confirmation"),
    );
    let s_clean_low = synthetic_conclusion(
        "s_clean_low",
        &[],
        ResolutionState::Supported,
        ProofStandard::Scintilla,
        false,
        None,
    );

    // Case 1: Only 1 of 5 stale (20% affected) -> stays Incremental
    let all_1 = vec![
        p_high.clone(),
        c_mid.clone(),
        c_leaf.clone(),
        p_low.clone(),
        s_clean_low.clone(),
    ];
    let stale_1 = vec![p_low.clone()];
    let plan_inc = plan_revalidation(
        RevalidateMode::Incremental,
        false,
        all_1.clone(),
        stale_1,
        low_prices,
        false,
    );
    assert_eq!(plan_inc.effective_mode, RevalidateMode::Incremental);
    assert!(!plan_inc.escalated_to_full);
    assert_eq!(plan_inc.ordered_records.len(), 1);

    // Case 2: Topological + VOI ordering puts p_high before p_low AND p_high before c_mid
    let stale_ord = vec![c_mid.clone(), p_low.clone(), p_high.clone()];
    let plan_ord = plan_revalidation(
        RevalidateMode::Incremental,
        false,
        all_1,
        stale_ord,
        low_prices,
        false,
    );
    let ids: Vec<&str> = plan_ord
        .ordered_records
        .iter()
        .map(|r| r.conclusion_id.as_str())
        .collect();
    let pos_high = ids.iter().position(|&x| x == "p_high").unwrap();
    let pos_low = ids.iter().position(|&x| x == "p_low").unwrap();
    let pos_mid = ids.iter().position(|&x| x == "c_mid").unwrap();
    assert!(
        pos_high < pos_low,
        "high-fanout ClearAndConvincing root must precede low-risk Scintilla root: {ids:?}"
    );
    assert!(
        pos_high < pos_mid,
        "parent must strictly precede child in topological order: {ids:?}"
    );

    // Case 3: >= 70% stale (4 of 5) under normal shadow prices -> auto-escalates to Full!
    let c_leaf_stale = synthetic_conclusion(
        "c_leaf",
        &["c_mid"],
        ResolutionState::StalePendingRevalidation,
        ProofStandard::StrictUniversal,
        true,
        Some("scope_expanded_new_record:s"),
    );
    let s_clean_high = synthetic_conclusion(
        "s_clean_high",
        &[],
        ResolutionState::Supported,
        ProofStandard::StrictUniversal,
        true,
        None,
    );
    let all_heavy = vec![
        p_high.clone(),
        c_mid.clone(),
        c_leaf_stale.clone(),
        p_low.clone(),
        s_clean_high,
    ];
    let stale_heavy = vec![p_high, c_mid, c_leaf_stale, p_low];
    let plan_esc = plan_revalidation(
        RevalidateMode::Incremental,
        false,
        all_heavy.clone(),
        stale_heavy.clone(),
        low_prices,
        false,
    );
    assert_eq!(plan_esc.effective_mode, RevalidateMode::Full);
    assert!(plan_esc.escalated_to_full);
    assert_eq!(plan_esc.ordered_records.len(), 5);

    // Case 4: Under extreme shadow prices, avoid wasteful escalation when marginal cost >> utility
    let plan_congested = plan_revalidation(
        RevalidateMode::Incremental,
        false,
        all_heavy,
        stale_heavy,
        high_prices,
        false,
    );
    assert_eq!(
        plan_congested.effective_mode,
        RevalidateMode::Incremental,
        "high shadow prices must throttle escalation: {}",
        plan_congested.rationale
    );
}

#[test]
fn budgeted_ocr_direct_reverification_enforces_r4_gpu_guard_and_active_budget() {
    let pdf_bytes = minimal_scanned_pdf();
    let png_bytes = minimal_png_1x1();

    // Under explicit CPU-only execution budget (R4 GPU cap = 0), CUDA OCR MUST be rejected!
    {
        let _guard = BudgetGuard::set(ExecutionBudget::cpu_only(2, 32 << 20, Some(5_000)));
        let gpu_ocr = Arc::new(FakeOcr::new("cuda:0", "Invoice total is $420/yr"));
        let err = reverify_pdf_bytes_with_budgeted_ocr(&pdf_bytes, gpu_ocr.clone(), 4, None)
            .expect_err("R4 budget must forbid cuda:0 OCR");
        assert!(
            err.message.to_ascii_lowercase().contains("gpu")
                || err.message.to_ascii_lowercase().contains("cuda"),
            "unexpected error: {err}"
        );
        assert_eq!(gpu_ocr.calls.load(Ordering::Relaxed), 0);

        // CPU OCR succeeds cleanly under the same R4 budget and sets ocr_reverified = true!
        let cpu_ocr = Arc::new(FakeOcr::new("cpu", "Invoice total is $420/yr"));
        let ok_pdf = reverify_pdf_bytes_with_budgeted_ocr(&pdf_bytes, cpu_ocr.clone(), 4, None)
            .expect("CPU BudgetedOcr must succeed");
        assert!(ok_pdf.ocr_reverified);
        assert!(ok_pdf.gpu_forbidden);
        assert!(ok_pdf.markdown.contains("$420/yr"));
        assert_eq!(cpu_ocr.calls.load(Ordering::Relaxed), 1);

        // Image BudgetedOcr also passes on CPU and blocks CUDA
        let ok_img = reverify_scanned_image_with_budgeted_ocr(&png_bytes, cpu_ocr, None)
            .expect("CPU image OCR must succeed");
        assert!(ok_img.ocr_reverified);
        assert!(ok_img.markdown.contains("$420/yr"));
    }

    // Zero deadline budget MUST fail fast with Timeout
    {
        let _guard = BudgetGuard::set(ExecutionBudget::cpu_only(1, 32 << 20, Some(0)));
        let cpu_ocr = Arc::new(FakeOcr::new("cpu", "Invoice total is $420/yr"));
        let err = reverify_pdf_bytes_with_budgeted_ocr(&pdf_bytes, cpu_ocr, 4, None)
            .expect_err("0 ms deadline must fail");
        assert_eq!(err.code, pagesift_api::ErrorCode::Timeout);
    }
}

#[tokio::test]
async fn engine_pipeline_ocr_reverification_and_origin_root_export_and_live_voi_consistency() {
    // 1. Spawn local HTTP server serving a scanned PDF (no text layer)
    let pdf_payload = minimal_scanned_pdf();
    let app = Router::new().route(
        "/scanned-invoice.pdf",
        get({
            let bytes = pdf_payload.clone();
            move || {
                let b = bytes.clone();
                async move { ([(header::CONTENT_TYPE, "application/pdf")], b) }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let pdf_url = format!("http://{addr}/scanned-invoice.pdf");

    let dir = tempfile::tempdir().unwrap();
    let cpu_ocr = Arc::new(FakeOcr::new(
        "cpu",
        "Official Vendor Invoice: Plan Enterprise costs $420/yr for annual licensing.",
    ));
    let scraper = make_test_scraper(dir.path(), Some(cpu_ocr.clone()));

    // Ensure CPU-only active budget for R4 compliance during OCR reverification
    {
        let _guard = BudgetGuard::set(ExecutionBudget::cpu_only(2, 64 << 20, Some(10_000)));
        let ocr_resp = dispatch(
            &scraper,
            None,
            json!({
                "action": "check",
                "answer": "Plan Enterprise costs $420/yr.",
                "documents": [{
                    "url": pdf_url,
                    "sourceKind": { "kind": "pdf" },
                    "originRoot": "invoice-vendor.example",
                    "markdown": "scanned_pages_without_ocr: 1 of 1 pages are scanned images"
                }],
                "allowNetworkAcquisition": true,
                "enableGapResolution": false,
                "maxAcquisitionRequests": 2
            }),
        )
        .await
        .expect("check with scanned PDF OCR reverification");

        assert_eq!(
            ocr_resp["outcome"]["conclusion"]["state"], "supported",
            "{ocr_resp}"
        );
        assert_eq!(
            ocr_resp["verificationMetadata"]["ocr_reverified"], true,
            "verification metadata must flag ocr_reverified: {ocr_resp}"
        );
        let reasons = ocr_resp["outcome"]["conclusion"]["claims"][0]["reasons"]
            .as_array()
            .unwrap();
        assert!(
            reasons.iter().any(|r| r == "ocr_reverified"),
            "claim reasons must contain ocr_reverified: {reasons:?}"
        );
        assert!(cpu_ocr.calls.load(Ordering::Relaxed) >= 1);
    }
    server.abort();

    // 2. Live end-to-end: Scope range/category/set expansion + Incremental vs Full consistency + originRoot export!
    let _ = context::dispatch(
        &scraper,
        None,
        json!({
            "action": "ingest",
            "sourceId": "deep-mkt",
            "documents": [
                {
                    "url": "https://vendor-a.example/pricing",
                    "originRoot": "vendor-a.example",
                    "originIndependent": true,
                    "markdown": "# Pricing\n\nPlan Pro costs $99/yr for developer teams in 2025.\n"
                },
                {
                    "url": "https://mirror-blog.example/vendor-a-copy",
                    "originRoot": "vendor-a.example",
                    "originIndependent": false,
                    "markdown": "Reprint: Plan Pro costs $99/yr for developer teams in 2025.\n"
                }
            ]
        }),
    )
    .await
    .unwrap();

    // Persist 3 conclusions: c_exact (plain fact), c_child (downstream of c_exact), c_range_superlative (scope-sensitive)
    let _ = dispatch(
        &scraper,
        None,
        json!({
            "action": "check",
            "sourceId": "deep-mkt",
            "conclusionId": "c_exact",
            "answer": "Plan Pro costs $99/yr.",
            "persist": true
        }),
    )
    .await
    .unwrap();
    let _ = dispatch(
        &scraper,
        None,
        json!({
            "action": "check",
            "sourceId": "deep-mkt",
            "conclusionId": "c_child",
            "parentConclusionIds": ["c_exact"],
            "answer": "Plan Pro costs $99/yr.",
            "persist": true
        }),
    )
    .await
    .unwrap();
    let c_sup = dispatch(
        &scraper,
        None,
        json!({
            "action": "check",
            "sourceId": "deep-mkt",
            "conclusionId": "c_cheapest_2025",
            "domain": "pricing",
            "domainKind": "closed_observed_set",
            "proofStandard": "clear_and_convincing",
            "minIndependentSources": 1,
            "answer": "In 2025, Plan Pro is the cheapest plan at $99/yr.",
            "persist": true
        }),
    )
    .await
    .unwrap();
    // Adaptive counter audit coverage statement must report explicit coverage + unresearched portions
    let cov = c_sup["outcome"]["conclusion"]["counterAudit"]["coverageStatement"]
        .as_str()
        .unwrap_or("");
    assert!(
        cov.contains("coverage[local="),
        "missing coverage block: {cov}"
    );
    assert!(
        cov.contains("unresearched=["),
        "missing unresearched block: {cov}"
    );

    // Verify `handle_get` & `handle_graph` export normalized `originRootSummary` & `originRootOverview`
    let get_resp = dispatch(
        &scraper,
        None,
        json!({ "action": "get", "conclusionId": "c_exact" }),
    )
    .await
    .unwrap();
    let sum = &get_resp["originRootSummary"];
    assert_eq!(sum["independentOriginRoots"], json!(["vendor-a.example"]));
    assert!(sum["collapsedOriginRoots"].as_u64().unwrap() >= 1, "{sum}");
    assert_eq!(sum["spofOriginRoots"], json!(["vendor-a.example"]));
    assert_eq!(
        sum["rootVulnerabilities"][0]["vulnerabilityTier"],
        "critical_spof"
    );
    assert!(sum["reprintFoldingMap"]["vendor-a.example"].is_array());

    let graph_single = dispatch(
        &scraper,
        None,
        json!({ "action": "graph", "conclusionId": "c_exact" }),
    )
    .await
    .unwrap();
    assert_eq!(
        graph_single["originRootSummary"]["independentOriginRoots"],
        json!(["vendor-a.example"])
    );

    let graph_all = dispatch(&scraper, None, json!({ "action": "graph" }))
        .await
        .unwrap();
    assert!(
        graph_all["originRootOverview"]["sharedSpofRoots"]["vendor-a.example"]
            .as_array()
            .is_some_and(|a| !a.is_empty()),
        "{graph_all}"
    );

    // Initialize checkpoint, then add a new cheaper competitor in 2025 (scope_category + scope_range + scope_set)
    let _ = dispatch(
        &scraper,
        None,
        json!({ "action": "reconcile", "sourceIds": ["deep-mkt"] }),
    )
    .await
    .unwrap();
    let _ = context::dispatch(
        &scraper,
        None,
        json!({
            "action": "ingest",
            "sourceId": "deep-mkt",
            "documents": [{
                "url": "https://vendor-z.example/pricing",
                "originRoot": "vendor-z.example",
                "originIndependent": true,
                "markdown": "# Pricing 2025\n\nPlan Spark is a new vendor plan priced at $25/yr in 2025.\n"
            }]
        }),
    )
    .await
    .unwrap();

    // Incremental revalidation flips c_cheapest_2025 to Refuted while keeping c_exact / c_child Supported!
    let inc_out = dispatch(
        &scraper,
        None,
        json!({
            "action": "revalidate",
            "sourceIds": ["deep-mkt"],
            "mode": "incremental"
        }),
    )
    .await
    .unwrap();
    assert_eq!(inc_out["outcome"]["mode"], "incremental", "{inc_out}");
    assert_eq!(inc_out["outcome"]["checkedCount"], 1, "{inc_out}");

    let snapshot_after_inc: Vec<ConclusionRecord> = scraper
        .store_ref()
        .unwrap()
        .resolve_for(None)
        .list_conclusions(None, Some("deep-mkt"), usize::MAX)
        .unwrap()
        .1;

    // Run Full revalidation immediately after and assert 100% state + digest consistency!
    let full_out = dispatch(
        &scraper,
        None,
        json!({
            "action": "revalidate",
            "sourceIds": ["deep-mkt"],
            "mode": "full"
        }),
    )
    .await
    .unwrap();
    assert_eq!(full_out["outcome"]["mode"], "full");
    assert_eq!(full_out["outcome"]["checkedCount"], 3);

    let snapshot_after_full: Vec<ConclusionRecord> = scraper
        .store_ref()
        .unwrap()
        .resolve_for(None)
        .list_conclusions(None, Some("deep-mkt"), usize::MAX)
        .unwrap()
        .1;

    let consistency =
        verify_incremental_full_consistency(&snapshot_after_inc, &snapshot_after_full);
    assert!(
        consistency.consistent,
        "Incremental and Full revalidation MUST agree 100%: {consistency:?}"
    );
    let c_sup_final = snapshot_after_full
        .iter()
        .find(|c| c.conclusion_id == "c_cheapest_2025")
        .unwrap();
    assert_eq!(c_sup_final.state, ResolutionState::Refuted);
}

#[tokio::test]
async fn dispatch_numeric_chain_verifies_grounded_derivation_and_refutes_zero_base() {
    let dir = tempfile::tempdir().unwrap();
    let scraper = make_test_scraper(dir.path(), None);

    let resp_ok = dispatch(
        &scraper,
        None,
        json!({
            "action": "check",
            "answer": "Acme revenue grew 25% YoY.",
            "documents": [{
                "url": "https://ir.acme.example/annual",
                "originRoot": "ir.acme.example",
                "markdown": "Acme FY2024 revenue was $80M and FY2025 revenue was $100M."
            }]
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        resp_ok["outcome"]["conclusion"]["state"], "supported",
        "{resp_ok}"
    );

    let resp_zero = dispatch(
        &scraper,
        None,
        json!({
            "action": "check",
            "answer": "Acme division grew 100% YoY from $0 to $5M.",
            "documents": [{
                "url": "https://ir.acme.example/div",
                "originRoot": "ir.acme.example",
                "markdown": "Acme division had $0 revenue in 2024 and $5M in 2025."
            }]
        }),
    )
    .await
    .unwrap();
    assert_eq!(
        resp_zero["outcome"]["conclusion"]["state"], "refuted",
        "{resp_zero}"
    );
}

#[derive(Debug)]
struct ExhaustedPageBudget;

impl pagesift_api::PageBudget for ExhaustedPageBudget {
    fn acquire(&self) -> pagesift_api::BoxFuture<'_, Result<(), pagesift_api::ApiError>> {
        Box::pin(async {
            Err(pagesift_api::ApiError::new(
                pagesift_api::ErrorCode::RateLimited,
                "daily_page_quota_exhausted",
            ))
        })
    }

    fn remaining(&self) -> Option<u64> {
        Some(0)
    }
}

#[tokio::test]
async fn ocr_reverify_enforces_page_budget_redirect_allowlist_persist_flag_asof_and_claim_precision()
 {
    use axum::response::Redirect;
    use pagesift_extract::resolve::{
        ResolveLearnState, compute_adaptive_counter_depth, finalize_counter_audit_coverage,
        plan_counter_probes, verify_answer_deterministic,
    };
    use pagesift_graph::resolve::ResolveCheckRequest;

    let pdf_payload = minimal_scanned_pdf();
    let app = Router::new()
        .route(
            "/invoice.pdf",
            get({
                let bytes = pdf_payload.clone();
                move || {
                    let b = bytes.clone();
                    async move { ([(header::CONTENT_TYPE, "application/pdf")], b) }
                }
            }),
        )
        .route(
            "/redir.pdf",
            get(|| async { Redirect::temporary("http://disallowed-target.invalid/secret.pdf") }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let pdf_url = format!("http://{addr}/invoice.pdf");
    let redir_url = format!("http://{addr}/redir.pdf");

    let dir = tempfile::tempdir().unwrap();
    let cpu_ocr = Arc::new(FakeOcr::new(
        "cpu",
        "Official Vendor Invoice: Plan Enterprise costs $420/yr for annual licensing.",
    ));
    let scraper = make_test_scraper(dir.path(), Some(cpu_ocr.clone()));

    {
        let _guard = BudgetGuard::set(ExecutionBudget::cpu_only(2, 64 << 20, Some(10_000)));

        // Finding 1a: Exhausted caller PageBudget MUST prevent OCR scrape (0 OCR calls!)
        let exhausted = crate::resolve::dispatch_with_budget(
            &scraper,
            Some("tenant-a"),
            json!({
                "action": "check",
                "answer": "Plan Enterprise costs $420/yr.",
                "documents": [{
                    "url": pdf_url,
                    "sourceKind": { "kind": "pdf" },
                    "markdown": "scanned_pages_without_ocr"
                }],
                "allowNetworkAcquisition": true,
                "enableGapResolution": false,
                "maxAcquisitionRequests": 2
            }),
            Some(Arc::new(ExhaustedPageBudget)),
        )
        .await
        .unwrap();
        assert_eq!(cpu_ocr.calls.load(Ordering::Relaxed), 0);
        let warns = exhausted["outcome"]["warnings"].as_array().unwrap();
        assert!(
            warns.iter().any(|w| w
                .as_str()
                .unwrap_or("")
                .contains("ocr_reverify_budget_exhausted")),
            "expected budget exhaustion warning: {warns:?}"
        );

        // Finding 1b: HTTP 302 redirect to host outside allowedHosts MUST be blocked by ACTION_ALLOWED_HOSTS
        let redir_resp = dispatch(
            &scraper,
            Some("tenant-a"),
            json!({
                "action": "check",
                "answer": "Plan Enterprise costs $420/yr.",
                "documents": [{
                    "url": redir_url,
                    "sourceKind": { "kind": "pdf" },
                    "markdown": "scanned_pages_without_ocr"
                }],
                "allowedHosts": ["127.0.0.1"],
                "allowNetworkAcquisition": true,
                "enableGapResolution": false,
                "maxAcquisitionRequests": 2
            }),
        )
        .await
        .unwrap();
        assert_eq!(cpu_ocr.calls.load(Ordering::Relaxed), 0);
        assert_eq!(redir_resp["outcome"]["conclusion"]["state"], "insufficient");

        // Finding 3 + Finding 4: Store-backed corpus with persist=false & historical asOfMs MUST NOT mutate store,
        // MUST keep historical OCR visible in memory, AND MUST only tag OCR-touched claim (not HTML-only claim)!
        let hist_ts: u64 = 1_750_000_000_000;
        let _ = context::dispatch(
            &scraper,
            Some("tenant-a"),
            json!({
                "action": "ingest",
                "sourceId": "hist-src",
                "documents": [
                    {
                        "url": "https://html.example/starter",
                        "originRoot": "html.example",
                        "observedAtMs": hist_ts,
                        "markdown": "Plan Starter costs $19/yr for individual developers."
                    },
                    {
                        "url": pdf_url,
                        "sourceKind": { "kind": "pdf" },
                        "originRoot": "invoice.example",
                        "observedAtMs": hist_ts,
                        "markdown": "scanned_pages_without_ocr"
                    }
                ]
            }),
        )
        .await
        .unwrap();

        let delta_seq_before = scraper
            .store_ref()
            .unwrap()
            .context_for(Some("tenant-a"))
            .get_meta("hist-src")
            .unwrap()
            .unwrap()
            .latest_delta_seq;

        let mixed_resp = dispatch(
            &scraper,
            Some("tenant-a"),
            json!({
                "action": "check",
                "sourceIds": ["hist-src"],
                "asOfMs": hist_ts,
                "persist": false,
                "claims": [
                    "Plan Starter costs $19/yr.",
                    "Plan Enterprise costs $420/yr."
                ],
                "allowNetworkAcquisition": true,
                "enableGapResolution": false,
                "maxAcquisitionRequests": 2
            }),
        )
        .await
        .unwrap();

        // Store MUST remain completely unmodified (persist=false & historical asOfMs)!
        let ctx_st = scraper.store_ref().unwrap().context_for(Some("tenant-a"));
        assert_eq!(
            ctx_st
                .get_meta("hist-src")
                .unwrap()
                .unwrap()
                .latest_delta_seq,
            delta_seq_before,
            "persist=false OCR check must NEVER mutate persistent ContextStore"
        );
        assert!(
            ctx_st.get_meta("resolve_ocr").unwrap().is_none(),
            "persist=false OCR check must NEVER create dirty resolve_ocr source"
        );

        // Both claims supported; ONLY Claim 1 (PDF) tagged ocr_reverified, Claim 0 (HTML) clean!
        assert_eq!(
            mixed_resp["outcome"]["conclusion"]["state"], "supported",
            "{mixed_resp}"
        );
        let claims = mixed_resp["outcome"]["conclusion"]["claims"]
            .as_array()
            .unwrap();
        let c0_reasons = claims[0]
            .get("reasons")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let c1_reasons = claims[1]["reasons"].as_array().unwrap();
        assert!(
            !c0_reasons.iter().any(|r| r == "ocr_reverified"),
            "HTML-only claim must NOT be tagged ocr_reverified: {c0_reasons:?}"
        );
        assert!(
            c1_reasons.iter().any(|r| r == "ocr_reverified"),
            "PDF-grounded claim MUST be tagged ocr_reverified: {c1_reasons:?}"
        );
        assert_eq!(mixed_resp["verificationMetadata"]["ocr_reverified"], true);
    }
    server.abort();

    // Finding 5: `run_bounded_local_counter_probes` preserves probes_planned & skipped_by_adaptive_local_depth
    let idx = pagesift_extract::context::ContextIndex::default();
    let mut learn = ResolveLearnState::default();
    let mut conc = verify_answer_deterministic(
        &ResolveCheckRequest {
            answer: "Plan Pro is the cheapest plan at $99/yr.".into(),
            proof_standard: ProofStandard::StrictUniversal,
            ..ResolveCheckRequest::default()
        },
        &idx,
        &[],
        &mut learn,
        1_770_000_000_000,
    );
    let plans = plan_counter_probes(&conc, &learn);
    assert!(plans.len() >= 3);
    let mut bounded = crate::resolve::pipeline::run_bounded_local_counter_probes(
        &mut conc, &plans, 2, &idx, None, false,
    );
    assert_eq!(bounded.probes_planned, plans.len());
    assert_eq!(bounded.probes_executed, 2);
    assert!(
        bounded
            .probe_results
            .iter()
            .any(|r| !r.executed && r.note == "skipped_by_adaptive_local_depth")
    );
    let depth = compute_adaptive_counter_depth(&conc, &learn, 0, false, false);
    finalize_counter_audit_coverage(&mut bounded, &depth, 0);
    assert!(
        bounded
            .coverage_statement
            .contains(&format!("local=2/{}", plans.len())),
        "{}",
        bounded.coverage_statement
    );
    assert!(
        bounded
            .coverage_statement
            .contains("unexecuted_local_probes:")
    );
}
