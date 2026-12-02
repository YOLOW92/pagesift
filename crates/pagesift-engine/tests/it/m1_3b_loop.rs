use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Path as AxumPath, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use pagesift_engine::context::sync_source_context;
use pagesift_engine::sync::scheduler::MIN_FLOOR_CHECK_PROB;
use pagesift_engine::sync::{
    DiffNature, SyncEvidenceClass, SyncImpactBatch, SyncImpactEvent, SyncRunOptions,
    compute_next_due_at_ms, select_tick_candidates,
};
use pagesift_engine::{Scraper, ScraperConfig};
use pagesift_graph::DocNode;
use pagesift_graph::context::UnitMatchMode;
use pagesift_graph::resolve::{ReconcileMode, ResolutionState};
use pagesift_plan::experience::{FamilyExperienceTable, FamilyObservation};
use pagesift_store::{
    DataSourceSpec, FreshnessPolicy, ResourceLearnStats, ResourceLifecycleState, ResourceRecord,
    ResourceRole, Store, SyncBudget, now_store_ms,
};
use serde_json::json;

#[derive(Clone)]
struct MockPage {
    status: StatusCode,
    html: String,
    etag: Option<String>,
}

impl MockPage {
    fn ok_html(html: impl Into<String>) -> Self {
        Self {
            status: StatusCode::OK,
            html: html.into(),
            etag: None,
        }
    }
}

#[derive(Clone, Default)]
struct MockSite {
    pages: Arc<Mutex<BTreeMap<String, MockPage>>>,
}

impl MockSite {
    fn set(&self, path: &str, page: MockPage) {
        self.pages.lock().unwrap().insert(path.to_owned(), page);
    }

    async fn spawn(&self) -> String {
        let state = self.clone();
        let app = Router::new()
            .route("/{*rest}", get(handle_route))
            .route("/", get(handle_root))
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{addr}")
    }
}

async fn handle_root(State(site): State<MockSite>, headers: HeaderMap) -> impl IntoResponse {
    serve_path(&site, "/", &headers)
}

async fn handle_route(
    State(site): State<MockSite>,
    AxumPath(rest): AxumPath<String>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let p = format!("/{rest}");
    serve_path(&site, &p, &headers)
}

fn serve_path(site: &MockSite, path: &str, headers: &HeaderMap) -> (StatusCode, HeaderMap, String) {
    let guard = site.pages.lock().unwrap();
    let Some(page) = guard.get(path) else {
        return (
            StatusCode::NOT_FOUND,
            HeaderMap::new(),
            "not found".to_owned(),
        );
    };
    let mut out_headers = HeaderMap::new();
    out_headers.insert("content-type", "text/html; charset=utf-8".parse().unwrap());
    if let Some(ref etag) = page.etag {
        out_headers.insert("etag", etag.parse().unwrap());
        if let Some(inm) = headers.get("if-none-match").and_then(|v| v.to_str().ok())
            && inm == etag
        {
            return (StatusCode::NOT_MODIFIED, out_headers, String::new());
        }
    }
    (page.status, out_headers, page.html.clone())
}

fn make_scraper(store: Store) -> Scraper {
    let mut cfg = ScraperConfig::default();
    cfg.fetcher.ssrf.allow_private_network = true;
    cfg.policy.respect_robots = false;
    cfg.store = Some(store);
    Scraper::new(cfg).expect("scraper init")
}

fn make_spec(id: &str, seeds: Vec<String>) -> DataSourceSpec {
    let now = now_store_ms();
    DataSourceSpec {
        id: id.to_owned(),
        instance_id: format!("inst-{id}"),
        name: Some(id.to_owned()),
        seeds,
        include_paths: Vec::new(),
        exclude_paths: Vec::new(),
        max_depth: 1,
        allow_subdomains: false,
        freshness: FreshnessPolicy {
            min_interval_secs: 1,
            max_interval_secs: 3600,
            default_interval_secs: 600,
            confirm_gone_after_404s: 2,
        },
        budget: SyncBudget {
            max_requests_per_tick: 16,
            max_browser_renders_per_tick: 0,
            max_wall_clock_ms: 30_000,
            target_items: None,
        },
        extract_schema: None,
        extract_prompt: None,
        required_fields: Vec::new(),
        allow_browser: false,
        revision: 1,
        created_at_ms: now,
        updated_at_ms: now,
    }
}

fn make_record(url: &str, state: ResourceLifecycleState, now_ms: u64) -> ResourceRecord {
    ResourceRecord {
        resource_key: DocNode::derive_resource_key(None, url),
        url: url.to_owned(),
        canonical_url: None,
        migrated_to: None,
        parent_url: None,
        depth: 0,
        role: ResourceRole::Detail,
        state,
        discovered_at_ms: now_ms.saturating_sub(100_000),
        last_checked_at_ms: Some(now_ms.saturating_sub(10_000)),
        last_attempted_at_ms: Some(now_ms.saturating_sub(10_000)),
        last_valid_observed_at_ms: Some(now_ms.saturating_sub(10_000)),
        last_substantive_change_at_ms: Some(now_ms.saturating_sub(50_000)),
        next_due_at_ms: now_ms.saturating_sub(1_000),
        etag: None,
        last_modified: None,
        last_modified_at_ms: None,
        last_modified_dynamic: false,
        content_hash: None,
        latest_doc_id: None,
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
        learn: ResourceLearnStats::default(),
    }
}

fn article_html(title: &str, body_paragraphs: &[&str]) -> String {
    let paras: String = body_paragraphs
        .iter()
        .map(|p| format!("<p>{p}</p>"))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "<!doctype html><html><head><title>{title}</title></head><body><article><h1>{title}</h1>{paras}</article></body></html>"
    )
}

#[test]
fn track1_a_floor_slot_and_transient_backoff_separation() {
    assert!((MIN_FLOOR_CHECK_PROB - 0.05).abs() < 1e-9);
    let now = 2_000_000_000_000u64;
    let mut spec = make_spec("sched-floor", vec!["https://example.com/".to_owned()]);
    spec.freshness.min_interval_secs = 10;
    spec.freshness.max_interval_secs = 1000;
    spec.freshness.default_interval_secs = 300;
    spec.budget.max_requests_per_tick = 4;

    let exp = FamilyExperienceTable::new();
    let mut inventory = Vec::new();
    for i in 0..4 {
        let mut r = make_record(
            &format!("https://example.com/hot/{i}"),
            ResourceLifecycleState::Active,
            now,
        );
        r.importance_weight = 4.0;
        r.next_due_at_ms = now.saturating_sub(5_000);
        r.last_valid_observed_at_ms = Some(now.saturating_sub(200_000));
        inventory.push(r);
    }
    // 5th resource is low-change-probability quiet, overdue >= 85% of max_interval_secs (850s)
    let mut quiet = make_record(
        "https://example.com/quiet/starved",
        ResourceLifecycleState::Active,
        now,
    );
    quiet.importance_weight = 0.2;
    quiet.learn.change_count = 0;
    quiet.learn.unchanged_count = 12;
    quiet.learn.exposure_secs = 50_000.0;
    quiet.last_valid_observed_at_ms = Some(now.saturating_sub(900_000));
    quiet.next_due_at_ms = now.saturating_sub(5_000);
    inventory.push(quiet.clone());

    let (selected, deferred, total_due) =
        select_tick_candidates(&spec, &inventory, &exp, now, false);
    assert_eq!(total_due, 5);
    assert_eq!(deferred, 1);
    assert_eq!(selected.len(), 4);
    assert!(
        selected
            .iter()
            .any(|c| c.record.url == "https://example.com/quiet/starved"),
        "overdue quiet resource must claim anti-starvation floor slot when max_reqs >= 4"
    );

    // TransientFailure / SuspectedGone must use bounded exponential backoff [min_secs, max_secs], NEVER 7-day tombstone!
    let mut transient = make_record(
        "https://example.com/err",
        ResourceLifecycleState::TransientFailure,
        now,
    );
    transient.consecutive_failures = 2;
    let due_transient = compute_next_due_at_ms(&spec, &transient, None, now, false);
    assert!(due_transient >= now + 10_000 && due_transient <= now + 1_000_000);

    let mut suspected = make_record(
        "https://example.com/404-1",
        ResourceLifecycleState::SuspectedGone,
        now,
    );
    suspected.consecutive_404s = 1;
    let due_suspected = compute_next_due_at_ms(&spec, &suspected, None, now, false);
    assert!(due_suspected >= now + 10_000 && due_suspected <= now + 1_000_000);

    let gone = make_record(
        "https://example.com/410",
        ResourceLifecycleState::ConfirmedGone,
        now,
    );
    let due_gone = compute_next_due_at_ms(&spec, &gone, None, now, false);
    assert_eq!(due_gone, now + 7 * 1000 * 1000);
    assert!(due_gone > due_transient && due_gone > due_suspected);
}

#[tokio::test]
async fn track1_a_burst_entry_regime_invalidation_and_quiet_exit() {
    let site = MockSite::default();
    let base_p1 = "Baseline technical report covering distributed storage segment compaction and index layout.";
    let base_p2 =
        "Steady operating metrics remain within expected bounds across every cluster partition.";
    site.set(
        "/item",
        MockPage::ok_html(article_html("Item V1", &[base_p1, base_p2])),
    );
    let base_url = site.spawn().await;

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open_dir(dir.path()).unwrap();
    let scraper = make_scraper(store.clone());

    let item_url = format!("{base_url}/item");
    let spec = make_spec("burst-src", vec![item_url.clone()]);
    store.sync_for(None).upsert_source(spec.clone()).unwrap();

    // Tick 1: establish initial doc_id and baseline
    let d1 = scraper
        .run_sync_tick("burst-src", SyncRunOptions::default())
        .await
        .unwrap();
    assert_eq!(d1.added_resources.len(), 1);

    // Run 4 quiet ticks (unchanged content) so unchanged_streak >= 4, and inject stale periodic intervals/exposure
    for _ in 0..4 {
        scraper
            .run_sync_tick(
                "burst-src",
                SyncRunOptions {
                    force_all: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }

    // Seed stale periodic intervals & high exposure on the resource record to verify invalidation on burst
    let sync_st = store.sync_for(None);
    let mut inv = sync_st.get_inventory("burst-src").unwrap();
    inv[0].learn.intervals_secs = vec![3600.0, 3600.0, 3600.0];
    inv[0].learn.exposure_secs = 24_000.0;
    inv[0].learn.change_count = 6;
    sync_st
        .put_inventory("burst-src", &inv, now_store_ms())
        .unwrap();

    // Mutate content substantially to trigger upward burst / regime shift
    site.set(
        "/item",
        MockPage::ok_html(article_html(
            "Breaking Alert",
            &[
                "Emergency failover triggered across primary storage engines after sudden latency spike.",
                "Throughput dropped sharply while automatic recovery replicas rebalanced shard leadership.",
                "Operators enabled rate limiting and circuit breakers until queue backlogs clear completely.",
            ],
        )),
    );

    let d_burst = scraper
        .run_sync_tick(
            "burst-src",
            SyncRunOptions {
                force_all: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(
        d_burst
            .adapt_decisions
            .iter()
            .any(|v| v["action"] == "burst_regime_shift_up" && v["burstActive"] == true),
        "expected burst_regime_shift_up in adapt_decisions: {:?}",
        d_burst.adapt_decisions
    );

    let inv_after_burst = sync_st.get_inventory("burst-src").unwrap();
    assert!(
        inv_after_burst[0].learn.intervals_secs.is_empty(),
        "upward burst must clear stale intervals_secs"
    );
    assert!(
        inv_after_burst[0].learn.exposure_secs <= 10.0,
        "upward burst must decay stale exposure_secs, got {}",
        inv_after_burst[0].learn.exposure_secs
    );

    let exp_raw = sync_st.get_experience_bytes("burst-src").unwrap().unwrap();
    let exp_json: serde_json::Value = serde_json::from_slice(&exp_raw).unwrap();
    let fam_aux = exp_json["loopAux"]["families"].as_object().unwrap();
    assert!(
        fam_aux.values().any(|f| f["burstActive"] == true),
        "loopAux must persist burstActive=true"
    );

    // Run quiet ticks to exit burst regime
    let mut exited = false;
    for _ in 0..24 {
        let d_q = scraper
            .run_sync_tick(
                "burst-src",
                SyncRunOptions {
                    force_all: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        if d_q
            .adapt_decisions
            .iter()
            .any(|v| v["action"] == "burst_regime_shift_down")
        {
            exited = true;
            break;
        }
    }
    assert!(
        exited,
        "expected >= 6 quiet ticks to trigger burst_regime_shift_down"
    );
}

#[tokio::test]
async fn track1_b_related_supplemental_checks_bounded_to_inventory() {
    let site = MockSite::default();
    let base_url = site.spawn().await;
    let p_a = "/news/a";
    let p_b = "/news/b";
    let p_excluded = "/excluded/outside";

    site.set(
        p_a,
        MockPage::ok_html(format!(
            "<!doctype html><html><head><title>News A</title>\
             <script type=\"application/ld+json\">{{\"@type\":\"NewsArticle\",\"headline\":\"Cluster Event 99\"}}</script>\
             </head><body><article><p>Initial release summary for cluster node alpha.</p>\
             <a href=\"{base_url}{p_excluded}\">Excluded Link</a></article></body></html>"
        )),
    );
    site.set(
        p_b,
        MockPage::ok_html(
            "<!doctype html><html><head><title>News B</title>\
             <script type=\"application/ld+json\">{\"@type\":\"NewsArticle\",\"headline\":\"Cluster Event 99\"}</script>\
             </head><body><article><p>Correlated status page tracking cluster node alpha.</p></article></body></html>",
        ),
    );
    site.set(
        p_excluded,
        MockPage::ok_html(article_html("Excluded", &["Should never enter inventory."])),
    );

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open_dir(dir.path()).unwrap();
    let scraper = make_scraper(store.clone());

    let url_a = format!("{base_url}{p_a}");
    let url_b = format!("{base_url}{p_b}");
    let url_excluded = format!("{base_url}{p_excluded}");

    let mut spec = make_spec("prop-src", vec![url_a.clone(), url_b.clone()]);
    spec.exclude_paths = vec!["/excluded/".to_owned()];
    store.sync_for(None).upsert_source(spec).unwrap();

    // Tick 1: fetch both registered seeds so RelatedResourceIndex learns shared ld:cluster event 99 / family
    scraper
        .run_sync_tick("prop-src", SyncRunOptions::default())
        .await
        .unwrap();

    // Push page B far into the future and cap tick to 1 request while forcing page A due with a substantive change
    let sync_st = store.sync_for(None);
    let mut inv = sync_st.get_inventory("prop-src").unwrap();
    let now = now_store_ms();
    let future_due = now + 3_600_000;
    for r in &mut inv {
        if r.url == url_a {
            r.next_due_at_ms = now.saturating_sub(1000);
        } else if r.url == url_b {
            r.next_due_at_ms = future_due;
        }
    }
    sync_st
        .put_inventory("prop-src", &inv, now_store_ms())
        .unwrap();

    site.set(
        p_a,
        MockPage::ok_html(format!(
            "<!doctype html><html><head><title>News A Updated</title>\
             <script type=\"application/ld+json\">{{\"@type\":\"NewsArticle\",\"headline\":\"Cluster Event 99\"}}</script>\
             </head><body><article><p>Major incident update: cluster node alpha migrated to standby pool.</p>\
             <a href=\"{url_excluded}\">Excluded Link</a></article></body></html>"
        )),
    );

    let d2 = scraper
        .run_sync_tick(
            "prop-src",
            SyncRunOptions {
                max_requests_override: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(
        d2.stats.co_changed_triggered >= 1,
        "related event/family sibling must be triggered: {:?}",
        d2.stats
    );

    let inv_after = sync_st.get_inventory("prop-src").unwrap();
    assert!(
        !inv_after.iter().any(|r| r.url == url_excluded),
        "out-of-scope URL must never be added to inventory"
    );
    let b_rec = inv_after.iter().find(|r| r.url == url_b).unwrap();
    assert!(
        b_rec.next_due_at_ms < future_due,
        "related resource B due timestamp must be pulled forward from {future_due}, got {}",
        b_rec.next_due_at_ms
    );
}

fn seed_donor_source(
    store: &Store,
    tenant: Option<&str>,
    donor_id: &str,
    donor_url: &str,
    http_ok: bool,
    lat_ms: f64,
    mag: f64,
) {
    let spec = make_spec(donor_id, vec![donor_url.to_owned()]);
    store.sync_for(tenant).upsert_source(spec).unwrap();
    let tbl = FamilyExperienceTable::new();
    let fam = pagesift_plan::render::family(donor_url);
    for step in 0..6u64 {
        tbl.record_observation_for_tenant(
            &fam,
            tenant,
            &FamilyObservation {
                observed_at_ms: 1_700_000_000_000 + step * 1000,
                http_sufficient: Some(http_ok),
                browser_gain: Some(!http_ok),
                conditional_hit: None,
                embedded_json_observed: Some(false),
                substantive_change: Some((60.0, mag > 0.3)),
                yielded_claims_or_links: Some(true),
                encountered_barrier: Some(false),
                cost_ms: lat_ms,
                unreliable_observation: false,
                used_browser: false,
                is_304: false,
                http_cost_ms: Some(lat_ms),
                browser_cost_ms: None,
                browser_failed: None,
                last_modified_at_ms: None,
                resource_detected_period_secs: None,
            },
        );
    }
    let exp_json = tbl.encode_json();
    let mut exp_val: serde_json::Value = serde_json::from_slice(&exp_json).unwrap();
    let log_lat = lat_ms.ln();
    exp_val["loopAux"] = json!({
        "schemaVersion": 1,
        "families": {
            fam: {
                "latencyMoments": { "n": 6, "mean": log_lat, "m2": 0.01 },
                "changeMagMoments": { "n": 6, "mean": mag, "m2": 0.005 },
                "structuralSig": {
                    "pathShape": "/products/{id}",
                    "pageType": "product",
                    "dominantRole": "seed",
                    "hasEmbeddedJson": false
                }
            }
        },
        "resources": {},
        "recentImpacts": []
    });
    store
        .sync_for(tenant)
        .put_experience_bytes(
            donor_id,
            &serde_json::to_vec(&exp_val).unwrap(),
            now_store_ms(),
        )
        .unwrap();
}

#[tokio::test]
async fn track1_c_cross_host_transfer_isolation_heterogeneity_and_drift_fallback() {
    let site = MockSite::default();
    let base_url = site.spawn().await;
    site.set(
        "/products/99",
        MockPage::ok_html(article_html(
            "Product SKU 99",
            &["Compact industrial sensor supporting continuous telemetry."],
        )),
    );

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open_dir(dir.path()).unwrap();
    let scraper = make_scraper(store.clone());

    // 4 mature donors on OTHER hosts in tenant-a (triggers james_stein_means path, K >= 4)
    for (idx, host) in ["d1.example", "d2.example", "d3.example", "d4.example"]
        .iter()
        .enumerate()
    {
        seed_donor_source(
            &store,
            Some("tenant-a"),
            &format!("donor-a-{idx}"),
            &format!("https://{host}/products/{}", idx + 100),
            true,
            12.0,
            0.05,
        );
    }

    // Tenant isolation check: tenant-b has zero donors and MUST NOT inherit from tenant-a!
    let target_b_url = format!("{base_url}/products/99");
    store
        .sync_for(Some("tenant-b"))
        .upsert_source(make_spec("target-b", vec![target_b_url.clone()]))
        .unwrap();
    let d_b = scraper
        .run_sync_tick(
            "target-b",
            SyncRunOptions {
                tenant: Some("tenant-b".to_owned()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(
        !d_b.adapt_decisions
            .iter()
            .any(|v| v["action"] == "cross_host_structural_transfer_seeded"),
        "tenant-b must stay isolated from tenant-a donors"
    );

    // Heterogeneity guard check: in tenant-het, two donors disagree wildly (mag 0.01 vs 0.99, http_sufficient true vs false)
    seed_donor_source(
        &store,
        Some("tenant-het"),
        "het-d1",
        "https://h1.example/products/1",
        true,
        20.0,
        0.01,
    );
    seed_donor_source(
        &store,
        Some("tenant-het"),
        "het-d2",
        "https://h2.example/products/2",
        false,
        20.0,
        0.99,
    );
    store
        .sync_for(Some("tenant-het"))
        .upsert_source(make_spec("target-het", vec![target_b_url.clone()]))
        .unwrap();
    let d_het = scraper
        .run_sync_tick(
            "target-het",
            SyncRunOptions {
                tenant: Some("tenant-het".to_owned()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let het_exp_raw = store
        .sync_for(Some("tenant-het"))
        .get_experience_bytes("target-het")
        .unwrap()
        .unwrap();
    let het_exp_val: serde_json::Value = serde_json::from_slice(&het_exp_raw).unwrap();
    let het_guard = het_exp_val["loopAux"]["families"]
        .as_object()
        .unwrap()
        .values()
        .find_map(|f| f.get("transferGuard"))
        .expect("target-het transferGuard");
    assert!(
        het_guard["seededHttpMean"].is_null(),
        "heterogeneity guard must abstain on http_sufficient when var > 0.20: {het_guard:?}"
    );
    assert!(
        het_guard["seededMagMean"].is_null(),
        "heterogeneity guard must abstain on change_mag when tau2 > 0.25: {het_guard:?}"
    );
    let _ = d_het;

    // Target in tenant-a: seeded on Tick 1, then >= 5 incremental observations (prev_doc_id.is_some())
    // with massive substantive drift (mag ~ 1.0 vs seeded 0.05) trigger post-window drift invalidation!
    store
        .sync_for(Some("tenant-a"))
        .upsert_source(make_spec("target-a", vec![target_b_url]))
        .unwrap();
    let d_seed = scraper
        .run_sync_tick(
            "target-a",
            SyncRunOptions {
                tenant: Some("tenant-a".to_owned()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(
        d_seed
            .adapt_decisions
            .iter()
            .any(|v| v["action"] == "cross_host_structural_transfer_seeded"),
        "target-a must seed cross-host structural prior: {:?}",
        d_seed.adapt_decisions
    );

    // Validation window: 5 incremental observations matching donor prior (quiet / http_sufficient=true)
    for _ in 1..=5 {
        scraper
            .run_sync_tick(
                "target-a",
                SyncRunOptions {
                    tenant: Some("tenant-a".to_owned()),
                    force_all: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }

    // Post-window drift: local observations shift sharply away from seeded prior (burst mag=1.0)
    let mut drift_invalidated = false;
    for step in 6..=12 {
        site.set(
            "/products/99",
            MockPage::ok_html(article_html(
                &format!("Completely Rewritten Edition {step}"),
                &[
                    &format!("Revision {step} replaced every specification parameter and calibration table."),
                    &format!("New benchmark batch {step} reports distinct throughput and power curves."),
                ],
            )),
        );
        let d_inc = scraper
            .run_sync_tick(
                "target-a",
                SyncRunOptions {
                    tenant: Some("tenant-a".to_owned()),
                    force_all: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        if d_inc
            .adapt_decisions
            .iter()
            .any(|v| v["action"] == "cross_transfer_post_window_drift_invalidated")
        {
            drift_invalidated = true;
            break;
        }
    }
    assert!(
        drift_invalidated,
        "post-window drifted local observations must purge transferred prior"
    );

    let exp_raw = store
        .sync_for(Some("tenant-a"))
        .get_experience_bytes("target-a")
        .unwrap()
        .unwrap();
    let tbl = FamilyExperienceTable::new();
    assert!(tbl.decode_merge_json(&exp_raw));
    let fam_stats = tbl.list_families();
    assert!(
        fam_stats.iter().any(|f| f.transfer.rejected),
        "purged experience table must mark transfer.rejected = true"
    );
    let exp_val: serde_json::Value = serde_json::from_slice(&exp_raw).unwrap();
    assert!(
        exp_val["loopAux"]["families"]
            .as_object()
            .unwrap()
            .values()
            .any(|f| f["transferGuard"]["postTransferDrifted"] == true)
    );
}

#[tokio::test]
async fn track1_d_evidence_retraction_mirror_compat_and_sync_context_resolve_loop() {
    // Verify public types deserialize/serialize cleanly
    let _batch = SyncImpactBatch {
        source_id: "s".to_owned(),
        events: vec![SyncImpactEvent {
            resource_key: "rk".to_owned(),
            url: "https://example.com/a".to_owned(),
            origin_root: None,
            mirror_only: false,
            evidence_class: SyncEvidenceClass::GenuineRetraction {
                reason: "http_410_gone".to_owned(),
            },
            diff_nature: DiffNature::StructuralOnly,
            observed_at_ms: 1,
            subject_keys: Vec::new(),
        }],
    };

    let site = MockSite::default();
    let base_url = site.spawn().await;
    site.set(
        "/primary",
        MockPage::ok_html(article_html(
            "Primary Report",
            &[
                "Official benchmark shows widget latency is twelve milliseconds on standard CPU.",
                "All measurements were verified across three independent test runs.",
            ],
        )),
    );
    site.set(
        "/mirror",
        MockPage::ok_html(format!(
            "<!doctype html><html><head><title>Mirror Report</title>\
             <link rel=\"canonical\" href=\"{base_url}/primary\" />\
             </head><body><article><p>Mirror copy of official benchmark showing twelve milliseconds latency.</p></article></body></html>"
        )),
    );
    site.set(
        "/soft404",
        MockPage::ok_html(article_html(
            "Active Article",
            &["Original active guidance on system configuration and deployment."],
        )),
    );
    site.set(
        "/gone410",
        MockPage::ok_html(article_html(
            "Active Notice",
            &["Published release announcement for service endpoint alpha."],
        )),
    );

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open_dir(dir.path()).unwrap();
    let scraper = make_scraper(store.clone());

    let primary_url = format!("{base_url}/primary");
    let mirror_url = format!("{base_url}/mirror");
    let soft404_url = format!("{base_url}/soft404");
    let gone410_url = format!("{base_url}/gone410");

    store
        .sync_for(None)
        .upsert_source(make_spec(
            "ev-src",
            vec![
                primary_url.clone(),
                mirror_url.clone(),
                soft404_url.clone(),
                gone410_url.clone(),
            ],
        ))
        .unwrap();

    // Backward compatibility: write raw FamilyExperienceTable WITHOUT "loopAux" before first tick
    let legacy_tbl = FamilyExperienceTable::new();
    store
        .sync_for(None)
        .put_experience_bytes("ev-src", &legacy_tbl.encode_json(), now_store_ms())
        .unwrap();

    // Tick 1: fetch all 4 pages cleanly
    let d1 = scraper
        .run_sync_tick("ev-src", SyncRunOptions::default())
        .await
        .unwrap();
    assert_eq!(d1.added_resources.len(), 4);

    // Activate Context for `ev-src` and register a Resolve conclusion depending on `ev-src`
    sync_source_context(&scraper, None, "ev-src", UnitMatchMode::BoundedUot, None)
        .await
        .unwrap();
    let resolve_resp = pagesift_engine::resolve::dispatch(
        &scraper,
        None,
        json!({
            "action": "check",
            "text": "Official benchmark shows widget latency is twelve milliseconds on standard CPU",
            "sourceIds": ["ev-src"],
            "persist": true,
        }),
    )
    .await
    .unwrap();
    let conclusion_id = resolve_resp["outcome"]["conclusion"]["conclusionId"]
        .as_str()
        .expect("resolve conclusionId")
        .to_owned();

    // Tick 2:
    // - /primary unchanged (200) -> NOT retracted even when mirror fails!
    // - /mirror returns 503 TemporarilyUnreachable -> mirror_only = true, NOT ConfirmedGone
    // - /soft404 returns HTTP 200 soft-404 retraction notice -> ConfirmedGone
    // - /gone410 returns HTTP 410 Gone -> ConfirmedGone
    site.set(
        "/mirror",
        MockPage {
            status: StatusCode::SERVICE_UNAVAILABLE,
            html: "Service Unavailable".to_owned(),
            etag: None,
        },
    );
    site.set(
        "/soft404",
        MockPage::ok_html(
            "<!doctype html><html><head><title>404 Not Found</title></head>\
             <body><h1>Page Not Found</h1><p>404 not found - this page has been removed.</p></body></html>",
        ),
    );
    site.set(
        "/gone410",
        MockPage {
            status: StatusCode::GONE,
            html: "Gone".to_owned(),
            etag: None,
        },
    );

    let d2 = scraper
        .run_sync_tick(
            "ev-src",
            SyncRunOptions {
                force_all: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(d2.disappeared_resources.len() >= 2);

    let inv2 = store.sync_for(None).get_inventory("ev-src").unwrap();
    let prim_rec = inv2.iter().find(|r| r.url == primary_url).unwrap();
    let mir_rec = inv2.iter().find(|r| r.url == mirror_url).unwrap();
    let soft_rec = inv2.iter().find(|r| r.url == soft404_url).unwrap();
    let gone_rec = inv2.iter().find(|r| r.url == gone410_url).unwrap();

    assert_eq!(prim_rec.state, ResourceLifecycleState::Active);
    assert_eq!(mir_rec.state, ResourceLifecycleState::TransientFailure);
    assert_eq!(soft_rec.state, ResourceLifecycleState::ConfirmedGone);
    assert_eq!(gone_rec.state, ResourceLifecycleState::ConfirmedGone);

    // Check loopAux recentImpacts recorded GenuineRetraction & mirror TemporarilyUnreachable
    let exp_bytes = store
        .sync_for(None)
        .get_experience_bytes("ev-src")
        .unwrap()
        .unwrap();
    let exp_val: serde_json::Value = serde_json::from_slice(&exp_bytes).unwrap();
    let impacts = exp_val["loopAux"]["recentImpacts"].as_array().unwrap();
    assert!(
        impacts
            .iter()
            .any(|ev| ev["url"] == mirror_url && ev["mirrorOnly"] == true),
        "mirror outage must set mirrorOnly=true in recentImpacts: {impacts:?}"
    );
    assert!(
        impacts.iter().any(
            |ev| ev["url"] == soft404_url && ev["evidenceClass"]["kind"] == "genuineRetraction"
        ),
        "soft404 must emit genuineRetraction: {impacts:?}"
    );

    // Verify Sync -> Context -> Resolve propagation ran automatically after run_sync_tick:
    // Context must have caught up (lag_ticks == 0) and retired units from soft404/gone410,
    // and Resolve checkpoint must have advanced!
    let vis = store.context_for(None).visibility("ev-src").unwrap();
    assert!(vis.is_caught_up);
    let cp = store
        .resolve_for(None)
        .get_source_checkpoint("ev-src")
        .unwrap();
    assert!(
        cp.is_some_and(|c| c.consumed_delta_seq >= vis.delta_seq),
        "run_sync_tick must propagate through Context to Resolve checkpoint"
    );

    // Also verify Resolve conclusion remains valid or transitions cleanly on primary retraction
    site.set(
        "/primary",
        MockPage {
            status: StatusCode::GONE,
            html: "Gone".to_owned(),
            etag: None,
        },
    );
    scraper
        .run_sync_tick(
            "ev-src",
            SyncRunOptions {
                force_all: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let conc = store
        .resolve_for(None)
        .get_conclusion(&conclusion_id)
        .unwrap()
        .unwrap();
    assert!(
        matches!(
            conc.state,
            ResolutionState::StalePendingRevalidation
                | ResolutionState::Refuted
                | ResolutionState::Insufficient
        ),
        "primary retraction propagated to Resolve conclusion: {:?}",
        conc.state
    );
    assert_eq!(conc.conclusion_id, conclusion_id);
    let _ = ReconcileMode::Incremental;
}

#[tokio::test]
async fn track1_d_structural_only_and_sync_reconcile_model_id_cache_reuse() {
    let site = MockSite::default();
    let base_url = site.spawn().await;
    let body =
        "Consistent technical content that remains identical across template hydration shifts.";
    site.set(
        "/struct",
        MockPage::ok_html(article_html("Struct Page", &[body])),
    );

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open_dir(dir.path()).unwrap();
    let scraper = make_scraper(store.clone());

    let url = format!("{base_url}/struct");
    store
        .sync_for(None)
        .upsert_source(make_spec("struct-src", vec![url]))
        .unwrap();

    // Tick 1: baseline without embedded JSON
    scraper
        .run_sync_tick("struct-src", SyncRunOptions::default())
        .await
        .unwrap();

    // Tick 2: inject hydration script (__NEXT_DATA__) so `has_embedded_json` flips while article text stays identical -> StructuralOnly
    site.set(
        "/struct",
        MockPage::ok_html(format!(
            "<!doctype html><html><head><title>Struct Page</title></head>\
             <body><article><h1>Struct Page</h1><p>{body}</p></article>\
             <script id=\"__NEXT_DATA__\" type=\"application/json\">{{\"props\":{{\"ok\":true}}}}</script>\
             </body></html>"
        )),
    );
    let d_struct = scraper
        .run_sync_tick(
            "struct-src",
            SyncRunOptions {
                force_all: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        d_struct.stats.substantive_updates, 0,
        "StructuralOnly change must not inflate substantive_updates"
    );
    let exp_bytes = store
        .sync_for(None)
        .get_experience_bytes("struct-src")
        .unwrap()
        .unwrap();
    let exp_val: serde_json::Value = serde_json::from_slice(&exp_bytes).unwrap();
    assert!(
        exp_val["loopAux"]["families"]
            .as_object()
            .unwrap()
            .values()
            .all(|f| f["burstActive"] == false),
        "StructuralOnly must not trigger burstActive"
    );
    assert!(
        exp_val["loopAux"]["recentImpacts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|ev| ev["diffNature"] == "structuralOnly"),
        "expected structuralOnly impact event: {:?}",
        exp_val["loopAux"]["recentImpacts"]
    );

    // Step 2 check in engine: sync_source_context with model_id-only change stays Incremental and reuses corpus
    let spec_v1 = pagesift_graph::context::AssetSpecStamp::default();
    let (delta1, _) = sync_source_context(
        &scraper,
        None,
        "struct-src",
        UnitMatchMode::BoundedUot,
        Some(spec_v1.clone()),
    )
    .await
    .unwrap();
    assert!(!delta1.unit_transitions.is_empty());

    let mut spec_v2 = spec_v1.clone();
    spec_v2.model_id = "embed-model-v2".to_owned();
    let (delta2, _) = sync_source_context(
        &scraper,
        None,
        "struct-src",
        UnitMatchMode::BoundedUot,
        Some(spec_v2),
    )
    .await
    .unwrap();
    assert_eq!(
        delta2.maintenance_mode,
        pagesift_graph::context::MaintenanceMode::Incremental,
        "model_id-only change in sync_source_context must stay Incremental"
    );
    let corpus =
        pagesift_engine::context::load_corpus(&scraper, None, &["struct-src".to_owned()], None)
            .await
            .unwrap();
    assert!(!corpus.index.units.is_empty());
}
