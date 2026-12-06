//! End-to-end integration tests for 1.8 Mesh, 1.9 Compute, and 2.0 Runtime surfaces:
//! 1. HTTP `/v2/mesh/*`, `/v2/compute/*`, and `/v2/runtime/*` via `pagesift::api::router`
//!    (including tenant isolation, read-only GET guards, and budget-aware routes).
//! 2. CLI `pagesift mesh|compute|runtime` subprocess round-trips (shortcuts, `--file`, stdin `-`,
//!    `--data-dir`, `--tenant`, bundle export/verify/import, and error rejection).
//! 3. MCP `pagesift_mesh`, `pagesift_compute`, `pagesift_runtime` over full JSON-RPC `McpServer`.
//! 4. `ClusterEngine` gateway passthrough for HTTP `/v2/{mesh,compute,runtime}/*` and MCP tools.

use std::io::Write as _;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::response::Html;
use axum::routing::get;
use http_body_util::BodyExt;
use pagesift::api::KeyLimits;
use pagesift::cluster::{ClusterEngine, Dispatch};
use pagesift::{Scraper, ScraperConfig};
use pagesift_cluster::{GatewayConfig, Ledger, LedgerConfig, MonoClock, TokenStore};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tower::ServiceExt;

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

fn open_test_scraper(dir: &std::path::Path) -> (Arc<Scraper>, pagesift_store::Store) {
    let mut sc_cfg = pagesift_store::Config::new(dir);
    sc_cfg.background = false;
    let store = pagesift_store::Store::open(sc_cfg).unwrap();

    let mut cfg = ScraperConfig::default();
    cfg.fetcher.env_proxy = false;
    cfg.fetcher.ssrf.allow_private_network = true;
    cfg.policy.rate.default_interval = Duration::from_millis(1);
    cfg.policy.rate.per_host_concurrency = 4;
    cfg.store = Some(store.clone());

    (Arc::new(Scraper::new(cfg).unwrap()), store)
}

async fn send_json(
    app: &Router,
    method: &str,
    uri: &str,
    bearer: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(key) = bearer {
        builder = builder.header("authorization", format!("Bearer {key}"));
    }
    let req = if let Some(b) = body {
        builder
            .header("content-type", "application/json")
            .body(Body::from(b.to_string()))
            .unwrap()
    } else {
        builder.body(Body::empty()).unwrap()
    };
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let val = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({ "raw": String::from_utf8_lossy(&bytes) }));
    (status, val)
}

async fn start_mock_origin() -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = hits.clone();
    let app = Router::new().route(
        "/alpha",
        get(move || {
            let h = hits_clone.clone();
            async move {
                h.fetch_add(1, Ordering::SeqCst);
                Html("<html><body><h1>Alpha Q3</h1><p>Alpha revenue was $135M in 2025Q3.</p></body></html>")
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), hits, handle)
}

#[test]
fn http_v2_mesh_compute_runtime_round_trip_and_tenant_isolation() {
    let rt = runtime();
    let dir = tempfile::tempdir().unwrap();

    rt.block_on(async {
        let (scraper, store) = open_test_scraper(dir.path());
        let mut key_limits = std::collections::HashMap::new();
        key_limits.insert(
            "alpha-key".to_owned(),
            KeyLimits {
                pages_per_day: Some(50),
                ..Default::default()
            },
        );
        let app = pagesift::api::router(
            scraper.clone(),
            pagesift::api::Config {
                api_keys: vec!["alpha-key".to_owned(), "beta-key".to_owned()],
                key_limits,
                store: Some(store),
                ..Default::default()
            },
        );

        // --- 1.8 Mesh HTTP ---
        let (st, peer_resp) = send_json(
            &app,
            "POST",
            "/v2/mesh/link/peers",
            Some("alpha-key"),
            Some(json!({
                "nodeId": "peer-fin",
                "endpoint": "http://127.0.0.1:18080",
                "domains": ["finance"]
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{peer_resp}");
        assert_eq!(peer_resp["success"], true);

        let (st, disc_alpha) = send_json(
            &app,
            "GET",
            "/v2/mesh/link/discover",
            Some("alpha-key"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{disc_alpha}");
        assert!(disc_alpha["peers"].to_string().contains("peer-fin"));

        let (st, disc_beta) = send_json(
            &app,
            "GET",
            "/v2/mesh/link/discover",
            Some("beta-key"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{disc_beta}");
        assert!(
            !disc_beta["peers"].to_string().contains("peer-fin"),
            "tenant isolation leaked alpha peer to beta: {disc_beta}"
        );

        let (st, mem_put) = send_json(
            &app,
            "POST",
            "/v2/mesh/memory/put",
            Some("alpha-key"),
            Some(json!({
                "memoryId": "m-alpha-1",
                "payload": { "metric": "capex", "value": 135.0 },
                "entityScope": ["ALPHA"]
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{mem_put}");

        let (st, mem_stats) = send_json(
            &app,
            "GET",
            "/v2/mesh/memory/stats",
            Some("alpha-key"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{mem_stats}");
        assert_eq!(mem_stats["entryCount"], 1);

        let (st, tok_bad_get) = send_json(
            &app,
            "GET",
            "/v2/mesh/trust/tokens?tokenId=mut-attempt",
            Some("alpha-key"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{tok_bad_get}");

        // --- 1.9 Compute HTTP ---
        let (st, calc) = send_json(
            &app,
            "POST",
            "/v2/compute/calc",
            Some("alpha-key"),
            Some(json!({
                "op": "growth_rate",
                "base": 100.0,
                "curr": 135.0,
                "unit": "ratio"
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{calc}");
        assert!((calc["value"].as_f64().unwrap() - 0.35).abs() < 1e-12);

        let (st, runs) = send_json(&app, "GET", "/v2/compute/runs", Some("alpha-key"), None).await;
        assert_eq!(st, StatusCode::OK, "{runs}");
        assert!(!runs["runs"].as_array().unwrap().is_empty());

        let (st, bad_scen) = send_json(
            &app,
            "POST",
            "/v2/compute/scenario",
            Some("alpha-key"),
            Some(json!({ "evidenceKind": "fact", "scenarioId": "s-bad" })),
        )
        .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{bad_scen}");

        let (st, bad_learn_get) = send_json(
            &app,
            "GET",
            "/v2/compute/learn?reset=true",
            Some("alpha-key"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{bad_learn_get}");

        // --- 2.0 Runtime HTTP ---
        let (origin_base, hits, server_task) = start_mock_origin().await;

        let (st, compiled) = send_json(
            &app,
            "POST",
            "/v2/runtime/compile",
            Some("alpha-key"),
            Some(json!({
                "taskId": "rt-compile-1",
                "goal": "Compile Alpha Q3 plan",
                "targetUrls": [format!("{origin_base}/alpha")]
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{compiled}");
        assert!(
            compiled["plan"]["steps"]
                .as_array()
                .is_some_and(|s| !s.is_empty())
        );
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        let (st, blocked) = send_json(
            &app,
            "POST",
            "/v2/runtime/tasks",
            Some("alpha-key"),
            Some(json!({
                "taskId": "rt-blocked-1",
                "goal": "Fetch disallowed host",
                "allowedHosts": ["allowed.invalid"],
                "targetUrls": [format!("{origin_base}/alpha")]
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{blocked}");
        assert_eq!(blocked["status"], "Blocked");
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        let (st, submitted) = send_json(
            &app,
            "POST",
            "/v2/runtime/tasks",
            Some("alpha-key"),
            Some(json!({
                "taskId": "rt-ok-1",
                "goal": "Fetch Alpha Q3",
                "targetUrls": [format!("{origin_base}/alpha")]
            })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{submitted}");
        assert_eq!(submitted["taskId"], "rt-ok-1");

        let (st, fetched) = send_json(
            &app,
            "GET",
            "/v2/runtime/tasks/rt-ok-1",
            Some("alpha-key"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{fetched}");
        assert_eq!(fetched["taskId"], "rt-ok-1");

        // Cross-tenant GET must return 404 NOT_FOUND
        let (st, cross) = send_json(
            &app,
            "GET",
            "/v2/runtime/tasks/rt-ok-1",
            Some("beta-key"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{cross}");

        let (st, hist) = send_json(
            &app,
            "GET",
            "/v2/runtime/tasks/rt-ok-1/history",
            Some("alpha-key"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{hist}");

        let (st, cancel) = send_json(
            &app,
            "POST",
            "/v2/runtime/tasks/rt-ok-1/cancel",
            Some("alpha-key"),
            Some(json!({})),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{cancel}");
        assert_eq!(cancel["status"], "Cancelled");

        scraper.shutdown().await;
        server_task.abort();
    });
}

#[test]
fn cli_mesh_compute_runtime_subprocesses_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let store_a = dir.path().join("store-a");
    let store_b = dir.path().join("store-b");
    let data_dir = dir.path().join("data-root");
    let bin = env!("CARGO_BIN_EXE_pagesift");

    let run_cmd = |args: &[&str]| {
        Command::new(bin)
            .env("PAGESIFT_CONFIG", "")
            .env("CUDA_VISIBLE_DEVICES", "")
            .env("PAGESIFT_GPU", "off")
            .args(args)
            .output()
            .unwrap()
    };

    // Verify help text exposes new commands without any excluded 2.0+ terminology
    for help_args in [
        &["--help"][..],
        &["mesh", "--help"][..],
        &["mesh", "link", "--help"][..],
        &["compute", "--help"][..],
        &["compute", "recipes", "--help"][..],
        &["runtime", "--help"][..],
        &["runtime", "submit", "--help"][..],
    ] {
        let out = run_cmd(help_args);
        assert!(
            out.status.success(),
            "{help_args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8_lossy(&out.stdout);
        for forbidden in ["Forge", "Probe", "Sense", "World", "world model"] {
            assert!(
                !text.contains(forbidden),
                "{help_args:?} leaked forbidden term {forbidden}: {text}"
            );
        }
    }

    // --- CLI Mesh: peers, discover, query, bundle export -> verify -> import, stdin raw ---
    let out = run_cmd(&[
        "mesh",
        "link",
        "peers",
        "--store",
        store_a.to_str().unwrap(),
        "--node-id",
        "peer-cli",
        "--endpoint",
        "http://127.0.0.1:19999",
        "--domain",
        "finance",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["success"], true);

    let out = run_cmd(&[
        "mesh",
        "link",
        "discover",
        "--store",
        store_a.to_str().unwrap(),
        "--json",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let disc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(disc["peers"].to_string().contains("peer-cli"));

    // Standalone zero-peer store query
    let out = run_cmd(&[
        "mesh",
        "link",
        "query",
        "--store",
        store_b.to_str().unwrap(),
        "Apple revenue",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let qv: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(qv["queriedRemoteNodes"], 0);

    // Offline bundle export -> verify -> import across two stores
    let bundle_path = dir.path().join("export.ysb");
    let out = run_cmd(&[
        "mesh",
        "bundle",
        "export",
        "--store",
        store_a.to_str().unwrap(),
        "--bundle-id",
        "bnd-cli-1",
        "--out",
        bundle_path.to_str().unwrap(),
        "--json",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(bundle_path.is_file() && std::fs::metadata(&bundle_path).unwrap().len() > 0);

    let out = run_cmd(&[
        "mesh",
        "bundle",
        "verify",
        "--store",
        store_b.to_str().unwrap(),
        "--in",
        bundle_path.to_str().unwrap(),
        "--json",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ver: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(ver["integrityVerified"], true);
    assert_eq!(ver["contentTrusted"], false);

    let out = run_cmd(&[
        "mesh",
        "bundle",
        "import",
        "--store",
        store_b.to_str().unwrap(),
        "--in",
        bundle_path.to_str().unwrap(),
        "--json",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let imp: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(imp["integrityVerified"], true);

    // Oversized `--in` bundle input must be rejected by bounded reader before OOM
    let oversized_bundle = dir.path().join("oversized.ysb");
    std::fs::write(&oversized_bundle, vec![0u8; 80 * 1024]).unwrap();
    let over_out = run_cmd(&[
        "mesh",
        "bundle",
        "verify",
        "--store",
        store_b.to_str().unwrap(),
        "--in",
        oversized_bundle.to_str().unwrap(),
        "--max-bytes",
        "1024",
        "--json",
    ]);
    assert!(
        !over_out.status.success(),
        "oversized --in bundle must be rejected"
    );
    let over_err = String::from_utf8_lossy(&over_out.stderr).to_ascii_lowercase();
    assert!(
        over_err.contains("exceeds maximum allowed size"),
        "{over_err}"
    );

    // `mesh learn feedback` rejects NaN, Infinity, and negative --rtt-ms, accepts valid finite >= 0
    for bad_rtt in ["NaN", "inf", "-5.0"] {
        let bad_fb = run_cmd(&[
            "mesh",
            "learn",
            "feedback",
            "--store",
            store_a.to_str().unwrap(),
            "--node-id",
            "peer-cli",
            "--rtt-ms",
            bad_rtt,
            "--json",
        ]);
        assert!(
            !bad_fb.status.success(),
            "--rtt-ms {bad_rtt} must be rejected, got stdout={}",
            String::from_utf8_lossy(&bad_fb.stdout)
        );
    }
    let ok_fb = run_cmd(&[
        "mesh",
        "learn",
        "feedback",
        "--store",
        store_a.to_str().unwrap(),
        "--node-id",
        "peer-cli",
        "--rtt-ms",
        "12.5",
        "--json",
    ]);
    assert!(
        ok_fb.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_fb.stderr)
    );

    // Stdin raw JSON via `--file -` with `--data-dir` and `--tenant`
    let mut child = Command::new(bin)
        .env("PAGESIFT_CONFIG", "")
        .env("CUDA_VISIBLE_DEVICES", "")
        .env("PAGESIFT_GPU", "off")
        .args([
            "mesh",
            "--data-dir",
            data_dir.to_str().unwrap(),
            "--tenant",
            "tenant-stdin",
            "--file",
            "-",
            "--json",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"action":"memory_stats"}"#)
        .unwrap();
    let stdin_out = child.wait_with_output().unwrap();
    assert!(
        stdin_out.status.success(),
        "stdin mesh failed: {}",
        String::from_utf8_lossy(&stdin_out.stderr)
    );
    let stats: Value = serde_json::from_slice(&stdin_out.stdout).unwrap();
    assert_eq!(stats["success"], true);
    assert_eq!(stats["entryCount"], 0);

    // --- CLI Compute: calc, NaN rejection, zero-denominator rejection, file input, runs ---
    let out = run_cmd(&[
        "compute",
        "calc",
        "--op",
        "growth_rate",
        "--base",
        "100.0",
        "--curr",
        "135.0",
        "--store",
        store_a.to_str().unwrap(),
        "--json",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let calc_json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!((calc_json["value"].as_f64().unwrap() - 0.35).abs() < 1e-12);

    let nan_out = run_cmd(&[
        "compute",
        "calc",
        "--op",
        "growth_rate",
        "--base",
        "10",
        "--curr",
        "NaN",
        "--store",
        store_a.to_str().unwrap(),
        "--json",
    ]);
    assert!(!nan_out.status.success(), "NaN input must fail");
    let nan_err = String::from_utf8_lossy(&nan_out.stderr).to_ascii_lowercase();
    assert!(
        nan_err.contains("nan") || nan_err.contains("non-finite"),
        "{nan_err}"
    );

    let div0_out = run_cmd(&[
        "compute",
        "calc",
        "--op",
        "growth_rate",
        "--base",
        "0",
        "--curr",
        "100",
        "--store",
        store_a.to_str().unwrap(),
        "--json",
    ]);
    assert!(!div0_out.status.success(), "zero base must fail");

    let calc_file = dir.path().join("calc_req.json");
    std::fs::write(
        &calc_file,
        r#"{"action":"calc","op":"growth_rate","base":200.0,"curr":250.0}"#,
    )
    .unwrap();
    let out = run_cmd(&[
        "compute",
        "--store",
        store_a.to_str().unwrap(),
        "--file",
        calc_file.to_str().unwrap(),
        "--json",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let f_json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!((f_json["value"].as_f64().unwrap() - 0.25).abs() < 1e-12);

    let out = run_cmd(&[
        "compute",
        "runs",
        "--store",
        store_a.to_str().unwrap(),
        "--json",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let runs: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(runs["runs"].as_array().unwrap().len() >= 2);

    // --- CLI Runtime: compile --file --dry-run --explain, submit, inspect, tasks, cancel, raw ---
    let contract_file = dir.path().join("rt_contract.json");
    std::fs::write(
        &contract_file,
        r#"{"taskId":"cli-compile-1","goal":"Verify quarterly figures","routeMode":"Native"}"#,
    )
    .unwrap();
    let out = run_cmd(&[
        "runtime",
        "compile",
        "--store",
        store_a.to_str().unwrap(),
        "--file",
        contract_file.to_str().unwrap(),
        "--dry-run",
        "--explain",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let comp: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(comp["plan"]["steps"].is_array());

    let out = run_cmd(&[
        "runtime",
        "submit",
        "--store",
        store_a.to_str().unwrap(),
        "--task-id",
        "cli-rt-1",
        "--goal",
        "Summarize local evidence",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let sub: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(sub["taskId"], "cli-rt-1");

    let out = run_cmd(&[
        "runtime",
        "inspect",
        "--store",
        store_a.to_str().unwrap(),
        "cli-rt-1",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let insp: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(insp["taskId"], "cli-rt-1");

    let out = run_cmd(&[
        "runtime",
        "tasks",
        "--store",
        store_a.to_str().unwrap(),
        "--json",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("cli-rt-1"));

    let out = run_cmd(&[
        "runtime",
        "cancel",
        "--store",
        store_a.to_str().unwrap(),
        "cli-rt-1",
        "--json",
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let canc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(canc["status"], "Cancelled");

    let out = run_cmd(&[
        "runtime",
        "raw",
        "--store",
        store_a.to_str().unwrap(),
        r#"{"action":"templates"}"#,
    ]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let tmpl: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(tmpl["success"], true);
}

#[test]
fn mcp_pagesift_mesh_compute_runtime_jsonrpc_round_trip() {
    let rt = runtime();
    let dir = tempfile::tempdir().unwrap();

    rt.block_on(async {
        let (scraper, _store) = open_test_scraper(dir.path());
        let (origin_base, _hits, server_task) = start_mock_origin().await;

        let server = pagesift_mcp::McpServer::builder("pagesift", "test")
            .tools(pagesift::mcp::tools(scraper.clone()))
            .build()
            .unwrap();

        let (mut w, sr) = tokio::io::duplex(1 << 18);
        let (sw, r) = tokio::io::duplex(1 << 18);
        let srv_task = tokio::spawn(pagesift_mcp::serve_stream(server, sr, sw));
        let mut lines = tokio::io::BufReader::new(r).lines();

        async fn rpc_call(
            w: &mut tokio::io::DuplexStream,
            lines: &mut tokio::io::Lines<tokio::io::BufReader<tokio::io::DuplexStream>>,
            id: u64,
            method: &str,
            params: Value,
        ) -> Value {
            let msg = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
            w.write_all(format!("{msg}\n").as_bytes()).await.unwrap();
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap()
        }

        // 1. Initialize + tools/list
        let _init = rpc_call(
            &mut w,
            &mut lines,
            1,
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "mcr-it-client", "version": "1.0" }
            }),
        )
        .await;

        let listed = rpc_call(&mut w, &mut lines, 2, "tools/list", json!({})).await;
        let tool_list = listed["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tool_list
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        for expected in [
            pagesift_mcp::tools::MESH,
            pagesift_mcp::tools::COMPUTE,
            pagesift_mcp::tools::RUNTIME,
        ] {
            assert!(names.contains(&expected), "missing {expected} in {names:?}");
            let tool_json = tool_list
                .iter()
                .find(|t| t["name"] == expected)
                .unwrap()
                .to_string()
                .replace("openWorldHint", "");
            for forbidden in ["Forge", "Probe", "Sense", "World", "world model"] {
                assert!(
                    !tool_json.contains(forbidden),
                    "MCP tool {expected} leaked excluded term {forbidden}"
                );
            }
        }

        // 2. pagesift_mesh: memory_put -> memory_query + invalid action rejection
        let r3 = rpc_call(
            &mut w,
            &mut lines,
            3,
            "tools/call",
            json!({
                "name": pagesift_mcp::tools::MESH,
                "arguments": {
                    "action": "memory_put",
                    "memoryId": "mcp-mem-1",
                    "payload": { "note": "Alpha Q3 verified" },
                    "entityScope": ["ALPHA"]
                }
            }),
        )
        .await;
        assert_eq!(r3["result"]["isError"], false, "{r3}");
        assert_eq!(r3["result"]["structuredContent"]["success"], true);

        let r4 = rpc_call(
            &mut w,
            &mut lines,
            4,
            "tools/call",
            json!({
                "name": pagesift_mcp::tools::MESH,
                "arguments": { "action": "memory_query", "query": "Alpha" }
            }),
        )
        .await;
        assert_eq!(r4["result"]["isError"], false, "{r4}");
        assert!(
            r4["result"]["structuredContent"]["entries"]
                .to_string()
                .contains("mcp-mem-1")
        );

        let r40 = rpc_call(
            &mut w,
            &mut lines,
            40,
            "tools/call",
            json!({
                "name": pagesift_mcp::tools::MESH,
                "arguments": { "action": "bogus_op" }
            }),
        )
        .await;
        assert_eq!(r40["result"]["isError"], true, "{r40}");

        // 3. pagesift_compute: calc + zero-denominator error
        let r5 = rpc_call(
            &mut w,
            &mut lines,
            5,
            "tools/call",
            json!({
                "name": pagesift_mcp::tools::COMPUTE,
                "arguments": { "action": "calc", "op": "growth_rate", "base": 100.0, "curr": 135.0 }
            }),
        )
        .await;
        assert_eq!(r5["result"]["isError"], false, "{r5}");
        let val = r5["result"]["structuredContent"]["value"].as_f64().unwrap();
        assert!((val - 0.35).abs() < 1e-12);

        let r6 = rpc_call(
            &mut w,
            &mut lines,
            6,
            "tools/call",
            json!({
                "name": pagesift_mcp::tools::COMPUTE,
                "arguments": { "action": "calc", "op": "growth_rate", "base": 0.0, "curr": 135.0 }
            }),
        )
        .await;
        assert_eq!(r6["result"]["isError"], true, "{r6}");

        // 4. pagesift_runtime: submit + get
        let r7 = rpc_call(
            &mut w,
            &mut lines,
            7,
            "tools/call",
            json!({
                "name": pagesift_mcp::tools::RUNTIME,
                "arguments": {
                    "action": "submit",
                    "taskId": "mcp-rt-1",
                    "goal": "Fetch Alpha report via MCP",
                    "targetUrls": [format!("{origin_base}/alpha")]
                }
            }),
        )
        .await;
        assert_eq!(r7["result"]["isError"], false, "{r7}");
        assert_eq!(r7["result"]["structuredContent"]["taskId"], "mcp-rt-1");

        let r8 = rpc_call(
            &mut w,
            &mut lines,
            8,
            "tools/call",
            json!({
                "name": pagesift_mcp::tools::RUNTIME,
                "arguments": { "action": "get", "taskId": "mcp-rt-1" }
            }),
        )
        .await;
        assert_eq!(r8["result"]["isError"], false, "{r8}");
        assert_eq!(r8["result"]["structuredContent"]["taskId"], "mcp-rt-1");

        drop(w);
        let _ = srv_task.await;
        scraper.shutdown().await;
        server_task.abort();
    });
}

#[test]
fn cluster_engine_gateway_routes_mesh_compute_and_runtime() {
    let rt = runtime();
    let dir = tempfile::tempdir().unwrap();

    rt.block_on(async {
        let (scraper, store) = open_test_scraper(dir.path());
        let ledger = Arc::new(Ledger::open(LedgerConfig::new(MonoClock::new(), false)).unwrap());
        let dispatch = Dispatch::new(
            ledger,
            TokenStore::new(),
            GatewayConfig::default(),
            Duration::from_secs(30),
        );
        let engine: Arc<dyn pagesift::api::Engine> =
            Arc::new(ClusterEngine::new(scraper.clone(), dispatch));

        let mut key_limits = std::collections::HashMap::new();
        key_limits.insert(
            "gw-key".to_owned(),
            KeyLimits {
                pages_per_day: Some(25),
                ..Default::default()
            },
        );
        let app = pagesift::api::router(
            engine.clone(),
            pagesift::api::Config {
                api_keys: vec!["gw-key".to_owned()],
                key_limits,
                store: Some(store),
                ..Default::default()
            },
        );

        // Mesh through ClusterEngine (budgeted path via pages_per_day)
        let (st, m_put) = send_json(
            &app,
            "POST",
            "/v2/mesh/memory/put",
            Some("gw-key"),
            Some(json!({ "memoryId": "gw-mem-1", "payload": { "ok": true } })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{m_put}");

        let (st, m_stats) =
            send_json(&app, "GET", "/v2/mesh/memory/stats", Some("gw-key"), None).await;
        assert_eq!(st, StatusCode::OK, "{m_stats}");
        assert_eq!(m_stats["entryCount"], 1);

        // Compute through ClusterEngine
        let (st, c_res) = send_json(
            &app,
            "POST",
            "/v2/compute/calc",
            Some("gw-key"),
            Some(json!({ "op": "growth_rate", "base": 50.0, "curr": 75.0 })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{c_res}");
        assert!((c_res["value"].as_f64().unwrap() - 0.5).abs() < 1e-12);

        // Runtime through ClusterEngine (budgeted path via pages_per_day)
        let (st, r_comp) = send_json(
            &app,
            "POST",
            "/v2/runtime/compile",
            Some("gw-key"),
            Some(json!({ "taskId": "gw-rt-1", "goal": "Compile via ClusterEngine" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{r_comp}");
        assert_eq!(r_comp["taskId"], "gw-rt-1");

        // MCP engine_tools over ClusterEngine
        let mcp_tools = pagesift::mcp::engine_tools(engine, None);
        let compute_tool = mcp_tools
            .iter()
            .find(|t| t.definition().name == pagesift_mcp::tools::COMPUTE)
            .expect("pagesift_compute registered on ClusterEngine MCP");
        let mcp_out = compute_tool
            .call(
                json!({ "action": "calc", "op": "growth_rate", "base": 100.0, "curr": 120.0 })
                    .as_object()
                    .unwrap()
                    .clone(),
                pagesift_mcp::ToolContext::default(),
            )
            .await
            .unwrap();
        let val = mcp_out.structured_content.unwrap()["value"]
            .as_f64()
            .unwrap();
        assert!((val - 0.2).abs() < 1e-12);

        scraper.shutdown().await;
    });
}
