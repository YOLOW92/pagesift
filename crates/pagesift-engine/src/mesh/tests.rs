use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use pagesift_api::{Config as ApiConfig, Engine, KeyLimits, router};
use pagesift_mesh::events::{MeshEvent, MeshEventKind};
use pagesift_mesh::link::{
    BundleDiffRequest, FederatedQueryRequest, MeshTransport, NodeAvailability, NodeDescriptor,
};
use pagesift_mesh::trust::TenantContext;
use pagesift_mesh::{ExecutionBudgetSnapshot, MeshConfig, MeshError, MeshProvider, MeshService};
use pagesift_net::{FetcherConfig, IpCidr, SsrfPolicy};
use pagesift_store::{Config as StoreConfig, Store};
use serde_json::json;
use tempfile::tempdir;
use tokio::net::TcpListener;

use crate::engine::{Scraper, ScraperConfig};
use crate::mesh::http_transport::{HttpMeshTransport, HttpMeshTransportConfig};

async fn spawn_node_server(
    store_dir: &std::path::Path,
    api_keys: Vec<String>,
    key_account: Option<&str>,
) -> (Arc<Scraper>, String, tokio::task::JoinHandle<()>) {
    let store = Store::open(StoreConfig::new(store_dir)).expect("open node store");
    let mut ssrf = SsrfPolicy::default();
    ssrf.allow_cidrs
        .push("127.0.0.0/8".parse::<IpCidr>().expect("loopback cidr"));
    let cfg = ScraperConfig {
        fetcher: FetcherConfig {
            ssrf,
            ..Default::default()
        },
        store: Some(store.clone()),
        ..Default::default()
    };
    let scraper = Arc::new(Scraper::new(cfg).expect("build scraper"));
    let mut key_limits = HashMap::new();
    let mut plain_keys = Vec::new();
    for k in api_keys {
        if let Some(acc) = key_account {
            key_limits.insert(
                k,
                KeyLimits {
                    account: Some(acc.to_owned()),
                    ..Default::default()
                },
            );
        } else {
            plain_keys.push(k);
        }
    }
    let api_cfg = ApiConfig {
        api_keys: plain_keys,
        key_limits,
        store: Some(store),
        ..Default::default()
    };
    let app: Router = router(Arc::clone(&scraper) as Arc<dyn Engine>, api_cfg);
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let addr = listener.local_addr().expect("local addr");
    let base_url = format!("http://127.0.0.1:{}", addr.port());
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (scraper, base_url, handle)
}

fn peer_descriptor(node_id: &str, endpoint: &str, tenant: &str, domain: &str) -> NodeDescriptor {
    NodeDescriptor {
        node_id: node_id.to_owned(),
        endpoint_url: Some(endpoint.to_owned()),
        domains: [domain.to_owned()].into_iter().collect(),
        freshness_ms: 1_000,
        acl_tenants: [tenant.to_owned()].into_iter().collect(),
        max_bundle_bytes: 4 * 1024 * 1024,
        avg_rtt_ms: 10,
        capability_version: 1,
        trust_tier: 5,
        revoked: false,
    }
}

#[tokio::test]
async fn http_mesh_transport_enforces_ssrf_before_connect() {
    let transport = HttpMeshTransport::new(HttpMeshTransportConfig::default()).expect("transport");
    let auth = TenantContext::new("tenant-sec", "alice", 5, ["*".to_owned()], true);
    let blocked_node = peer_descriptor(
        "evil-meta",
        "http://169.254.169.254",
        "tenant-sec",
        "finance",
    );
    let req = FederatedQueryRequest {
        query_id: "q-ssrf".to_owned(),
        topic: "credentials".to_owned(),
        domains: ["finance".to_owned()].into_iter().collect(),
        entities: Vec::new(),
        time_range: None,
        max_nodes: 2,
        max_freshness_ms: None,
        is_aggregate: false,
        budget: ExecutionBudgetSnapshot::default(),
    };
    let err = transport
        .query_node(&blocked_node, &req, &auth)
        .await
        .expect_err("SSRF private/metadata address must be rejected");
    assert!(
        matches!(
            err,
            MeshError::Transport {
                availability: NodeAvailability::Denied,
                ..
            }
        ),
        "expected Denied availability on SSRF block, got: {err:?}"
    );
}

#[tokio::test]
async fn dual_node_real_http_mesh_federated_query_bundle_events_and_revocation() {
    let dir_a = tempdir().expect("dir_a");
    let dir_b = tempdir().expect("dir_b");

    // Node B requires bearer token auth bound to `tenant-a` for peer HTTP calls.
    let (scraper_a, _url_a, handle_a) = spawn_node_server(dir_a.path(), Vec::new(), None).await;
    let (scraper_b, url_b, handle_b) = spawn_node_server(
        dir_b.path(),
        vec!["mesh-secret-key".to_owned()],
        Some("tenant-a"),
    )
    .await;

    // Seed Node B with a real ingested Context document under tenant matching the API key account.
    // Unauthenticated/keyed tenant resolution: resolve caller_graph_tenant for API key "mesh-secret-key".
    // Querying via HTTP with `Authorization: Bearer mesh-secret-key` maps to the default account
    // derived from the API key hash (`key_<16hex>`). Let's first discover the exact tenant on Node B
    // via an HTTP ingest call to Node B!
    let client = reqwest::Client::new();
    let ing_body = json!({
        "sourceId": "fin-q3",
        "persist": true,
        "documents": [{
            "url": "https://filings.example/aapl/2025q3",
            "title": "Apple Q3 Earnings",
            "markdown": "Apple Inc. (AAPL) reported Q3 revenue of $94.9B with strong services growth."
        }]
    })
    .to_string();
    let ing_resp = client
        .post(format!("{url_b}/v2/context/ingest"))
        .header("authorization", "Bearer mesh-secret-key")
        .header("content-type", "application/json")
        .body(ing_body)
        .send()
        .await
        .expect("ingest on node B");
    assert!(
        ing_resp.status().is_success(),
        "ingest failed: {}",
        ing_resp.text().await.unwrap_or_default()
    );

    // Build Node A's MeshService with HttpMeshTransport carrying Node B's bearer token.
    let mut ssrf = SsrfPolicy::default();
    ssrf.allow_cidrs
        .push("127.0.0.0/8".parse::<IpCidr>().expect("loopback cidr"));
    let transport_cfg = HttpMeshTransportConfig {
        local_node_id: "node-a".to_owned(),
        ssrf,
        default_timeout: Duration::from_secs(5),
        ..Default::default()
    };
    let transport = Arc::new(HttpMeshTransport::new(transport_cfg).expect("transport"));
    transport.set_peer_token("node-b", "mesh-secret-key");

    let store_a = Arc::new(scraper_a.store_ref().expect("store_a").clone());
    let mesh_a = MeshService::new(
        store_a,
        Arc::clone(&transport) as Arc<dyn MeshTransport>,
        MeshConfig::default(),
    );

    let auth_a = TenantContext::new("acct:tenant-a", "analyst-a", 5, ["*".to_owned()], true);
    let node_b = peer_descriptor("node-b", &url_b, "acct:tenant-a", "finance");
    mesh_a
        .register_node(&auth_a, node_b.clone())
        .expect("register node-b");

    // 1. Federated query over real TCP/HTTP: Node A -> Node B.
    let budget = ExecutionBudgetSnapshot {
        deadline_ms: Some(4_000),
        ..Default::default()
    };
    let qresp = mesh_a
        .federated_query(
            FederatedQueryRequest {
                query_id: "fq-1".to_owned(),
                topic: "Apple Q3 revenue".to_owned(),
                domains: ["finance".to_owned()].into_iter().collect(),
                entities: vec!["AAPL".to_owned()],
                time_range: None,
                max_nodes: 2,
                max_freshness_ms: None,
                is_aggregate: false,
                budget,
            },
            &auth_a,
        )
        .await
        .expect("federated query over HTTP");
    assert!(
        !qresp.partial,
        "expected healthy non-partial HTTP query: {qresp:?}"
    );
    assert!(
        qresp
            .node_statuses
            .contains(&("node-b".to_owned(), NodeAvailability::Available)),
        "expected node-b Available: {:?}",
        qresp.node_statuses
    );
    assert!(
        !qresp.results.is_empty(),
        "expected real hits from Node B Context corpus"
    );
    assert!(
        qresp
            .results
            .iter()
            .any(|h| h.value.to_string().contains("94.9")),
        "expected AAPL 94.9B hit: {:?}",
        qresp.results
    );

    // 2. Real HTTP Bundle fetch + import: Node A fetches zstd+BLAKE3 bundle from Node B.
    let import_report = mesh_a
        .fetch_and_import_bundle(
            &node_b,
            &BundleDiffRequest {
                bundle_id: "bnd-fin-1".to_owned(),
                known_units: BTreeMap::new(),
                max_bytes: 4 * 1024 * 1024,
            },
            &auth_a,
            &budget,
        )
        .await
        .expect("fetch_and_import_bundle over HTTP");
    assert!(import_report.integrity_verified);
    assert!(
        !import_report.content_trusted,
        "imported remote bundle must NEVER be marked content_trusted"
    );
    assert!(import_report.imported_units >= 1);

    // 3. Real HTTP Event push & poll: Node A pushes ordered events to Node B.
    let ev1 = MeshEvent {
        event_id: "ev-a-1".to_owned(),
        origin_node_id: "node-a".to_owned(),
        stream_epoch: 1,
        seq: 1,
        kind: MeshEventKind::UnitChanged {
            unit_id: "u-1".to_owned(),
            revision_id: "rev-1".to_owned(),
        },
        affected_ids: vec!["u-1".to_owned()],
        rev_epoch: 0,
        timestamp_ms: 1_000,
    };
    let ack = mesh_a
        .push_events_to_node(&node_b, &[ev1], &auth_a)
        .await
        .expect("push_events over HTTP");
    assert_eq!(ack.accepted_count, 1);
    assert_eq!(ack.high_water_seq, 1);

    let poll_resp = client
        .get(format!("{url_b}/v2/mesh/events/poll?originNodeId=node-a"))
        .header("authorization", "Bearer mesh-secret-key")
        .send()
        .await
        .expect("poll events on node B");
    assert!(poll_resp.status().is_success());
    let poll_bytes = poll_resp.bytes().await.expect("poll bytes");
    let poll_json: serde_json::Value = serde_json::from_slice(&poll_bytes).expect("poll json");
    assert_eq!(poll_json["contiguousSeq"], 1);
    assert_eq!(poll_json["events"].as_array().unwrap().len(), 1);

    // 4. ACL / Bearer failure test: wrong token -> NodeAvailability::Denied + partial = true!
    transport.set_peer_token("node-b", "wrong-secret-key");
    let denied_resp = mesh_a
        .federated_query(
            FederatedQueryRequest {
                query_id: "fq-denied".to_owned(),
                topic: "Apple Q3 revenue".to_owned(),
                domains: ["finance".to_owned()].into_iter().collect(),
                entities: Vec::new(),
                time_range: None,
                max_nodes: 2,
                max_freshness_ms: None,
                is_aggregate: false,
                budget,
            },
            &auth_a,
        )
        .await
        .expect("denied peer returns partial response, not crash");
    assert!(denied_resp.partial);
    assert!(
        denied_resp
            .node_statuses
            .contains(&("node-b".to_owned(), NodeAvailability::Denied)),
        "wrong bearer key must yield Denied: {:?}",
        denied_resp.node_statuses
    );

    // 5. Revocation test: restore valid key, revoke actor `analyst-a` on Node B via HTTP,
    // then verify Node A's subsequent federated query as `analyst-a` is immediately Denied!
    transport.set_peer_token("node-b", "mesh-secret-key");
    let rev_body = json!({
        "subjectId": "analyst-a",
        "reason": "compromised session"
    })
    .to_string();
    let rev_resp = client
        .post(format!("{url_b}/v2/mesh/trust/revoke"))
        .header("authorization", "Bearer mesh-secret-key")
        .header("content-type", "application/json")
        .body(rev_body)
        .send()
        .await
        .expect("revoke on node B");
    assert!(rev_resp.status().is_success());

    let post_rev = mesh_a
        .federated_query(
            FederatedQueryRequest {
                query_id: "fq-after-rev".to_owned(),
                topic: "Apple Q3 revenue".to_owned(),
                domains: ["finance".to_owned()].into_iter().collect(),
                entities: Vec::new(),
                time_range: None,
                max_nodes: 2,
                max_freshness_ms: None,
                is_aggregate: false,
                budget,
            },
            &auth_a,
        )
        .await
        .expect("revoked actor yields partial Denied");
    assert!(post_rev.partial);
    assert!(post_rev.results.is_empty());
    assert!(
        post_rev
            .node_statuses
            .contains(&("node-b".to_owned(), NodeAvailability::Denied)),
        "revoked actor must be Denied by Node B: {:?}",
        post_rev.node_statuses
    );

    // Verify Node B recorded the revocation audit entry.
    let audit_resp = client
        .get(format!("{url_b}/v2/mesh/trust/audit"))
        .header("authorization", "Bearer mesh-secret-key")
        .send()
        .await
        .expect("audit on node B");
    assert!(audit_resp.status().is_success());
    let audit_bytes = audit_resp.bytes().await.expect("audit bytes");
    let audit_json: serde_json::Value = serde_json::from_slice(&audit_bytes).expect("audit json");
    assert!(
        audit_json["audits"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|e| e["action"] == "revoke_subject"))
    );

    // Prevent unused warnings and cleanly shut down servers.
    let _ = scraper_b.store_ref();
    handle_a.abort();
    handle_b.abort();
    let _ = BTreeSet::<String>::new();
}

#[tokio::test]
async fn mesh_hardening_node_scheme_bounded_error_body_and_hop_increment() {
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::post;
    use std::sync::atomic::{AtomicU64, Ordering};

    let dir = tempdir().expect("dir");
    let store = Store::open(StoreConfig::new(dir.path())).expect("store");
    let mut ssrf = SsrfPolicy::default();
    ssrf.allow_cidrs
        .push("127.0.0.0/8".parse::<IpCidr>().expect("loopback cidr"));
    let scraper = Scraper::new(ScraperConfig {
        fetcher: FetcherConfig {
            ssrf: ssrf.clone(),
            ..Default::default()
        },
        store: Some(store),
        ..Default::default()
    })
    .expect("scraper");

    // 1. Passing `{"node": {"endpoint_url": "file:///etc/passwd", ...}}` MUST reject non-http(s) scheme!
    let bad_scheme_err = scraper
        .mesh(
            Some("acct:sec"),
            json!({
                "action": "link_peers",
                "node": {
                    "node_id": "bad-scheme-peer",
                    "endpoint_url": "file:///etc/passwd",
                    "domains": ["finance"],
                    "freshness_ms": 1000,
                    "acl_tenants": ["acct:sec"],
                    "max_bundle_bytes": 1048576,
                    "avg_rtt_ms": 10,
                    "capability_version": 1,
                    "trust_tier": 5,
                    "revoked": false
                }
            }),
        )
        .await
        .expect_err("non-http(s) scheme inside nested node descriptor must be rejected");
    assert_eq!(bad_scheme_err.code, pagesift_api::ErrorCode::InvalidRequest);

    // 2. Mock peer returning HTTP 500 with 256 KiB error body + recording inbound x-pagesift-mesh-hop.
    let observed_hop = Arc::new(AtomicU64::new(0));
    let hop_clone = Arc::clone(&observed_hop);
    let mock_app = Router::new().route(
        "/v2/mesh/link/query",
        post(move |headers: HeaderMap| {
            let hop_clone = Arc::clone(&hop_clone);
            async move {
                if let Some(h) = headers
                    .get(pagesift_api::mesh::MESH_HOP_HEADER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok())
                {
                    hop_clone.store(h, Ordering::SeqCst);
                }
                (StatusCode::INTERNAL_SERVER_ERROR, "X".repeat(256 * 1024))
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
    let port = listener.local_addr().expect("addr").port();
    let mock_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, mock_app).await;
    });
    let mock_url = format!("http://127.0.0.1:{port}");

    // Direct HttpMeshTransport check: 256 KiB HTTP 500 error body is truncated to <= 8 KiB.
    let transport = HttpMeshTransport::new(HttpMeshTransportConfig {
        local_node_id: "node-a".to_owned(),
        ssrf,
        default_timeout: Duration::from_secs(2),
        hop_count: 1,
        ..Default::default()
    })
    .expect("transport");
    let auth = TenantContext::new("acct:sec", "alice", 5, ["*".to_owned()], true);
    let peer = peer_descriptor("huge-err-peer", &mock_url, "acct:sec", "finance");
    let req = FederatedQueryRequest {
        query_id: "q-err".to_owned(),
        topic: "revenue".to_owned(),
        domains: ["finance".to_owned()].into_iter().collect(),
        entities: Vec::new(),
        time_range: None,
        max_nodes: 2,
        max_freshness_ms: None,
        is_aggregate: false,
        budget: ExecutionBudgetSnapshot::default(),
    };
    let err = transport
        .query_node(&peer, &req, &auth)
        .await
        .expect_err("HTTP 500 returns Transport error");
    let err_str = err.to_string();
    assert!(
        err_str.len() <= 8 * 1024 + 256,
        "non-2xx error body must be bounded to <= 8 KiB, got {} bytes",
        err_str.len()
    );

    // 3. Register peer via Engine::mesh and verify inbound meshHop=2 increments outbound hop header to 3!
    scraper
        .mesh(
            Some("acct:sec"),
            json!({
                "action": "link_peers",
                "nodeId": "hop-peer",
                "endpointUrl": mock_url,
                "domains": ["finance"],
                "aclTenants": ["acct:sec"]
            }),
        )
        .await
        .expect("register hop-peer");

    let _ = scraper
        .mesh(
            Some("acct:sec"),
            json!({
                "action": "link_query",
                "topic": "revenue",
                "domains": ["finance"],
                "meshHop": 2,
                "maxHops": 4
            }),
        )
        .await
        .expect("federated query with hop=2");
    assert_eq!(
        observed_hop.load(Ordering::SeqCst),
        3,
        "outbound x-pagesift-mesh-hop must increment inbound meshHop (2 -> 3)"
    );

    mock_handle.abort();
}
