//! Real HTTP [`MeshTransport`] implementation with SSRF guarding, DNS pinning,
//! `ExecutionBudget` deadline enforcement, bounded response reads, and peer authentication.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use pagesift_api::mesh::MESH_HOP_HEADER;
use pagesift_mesh::bundle::DEFAULT_MAX_BUNDLE_BYTES;
use pagesift_mesh::events::MeshEvent;
use pagesift_mesh::link::{
    BundleDiffRequest, DEFAULT_NODE_TIMEOUT_MS, EventAck, FederatedQueryRequest,
    MatchedKnowledgeHit, MeshTransport, NodeAvailability, NodeDescriptor, NodeHitBatch,
};
use pagesift_mesh::trust::TenantContext;
use pagesift_mesh::{BoxFuture, MeshError};
use pagesift_net::{DnsLookup, SsrfPolicy, SystemLookup};
use reqwest::StatusCode;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use serde_json::{Value, json};

use crate::engine::Scraper;

/// [策略] 单次联邦查询响应体硬上限 16 MiB（防止恶意对端耗尽调用方内存）。
const MAX_QUERY_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// [策略] Base64 编码后知识包 HTTP 响应体上限 24 MiB（对应 16 MiB 二进制载荷 + JSON 包装）。
const MAX_BUNDLE_RESPONSE_BYTES: usize = 24 * 1024 * 1024;
/// [策略] 事件 ACK 响应体上限 1 MiB。
const MAX_EVENT_ACK_BYTES: usize = 1024 * 1024;
/// [策略] 非 2xx 错误诊断响应体上限 8 KiB（防止恶意对端返回超大错误体触发 OOM）。
const MAX_ERROR_BODY_BYTES: usize = 8 * 1024;
/// [策略] HTTP Peer 连接建立默认超时上限 3 秒。
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// Error wrapper inserted in the reqwest error chain when DNS resolution violates [`SsrfPolicy`].
#[derive(Debug)]
struct SsrfDnsBlocked(String);

impl std::fmt::Display for SsrfDnsBlocked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "mesh peer blocked by SSRF policy: {}", self.0)
    }
}

impl std::error::Error for SsrfDnsBlocked {}

struct GuardedMeshDns {
    dns: Arc<dyn DnsLookup>,
    policy: SsrfPolicy,
}

impl reqwest::dns::Resolve for GuardedMeshDns {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let (dns, policy) = (Arc::clone(&self.dns), self.policy.clone());
        Box::pin(async move {
            let host = name.as_str().to_owned();
            let ips = dns.lookup(&host).await?;
            let blocked = |why: String| -> Box<dyn std::error::Error + Send + Sync> {
                Box::new(SsrfDnsBlocked(why))
            };
            if ips.is_empty() {
                return Err(blocked(format!("no DNS address for peer '{host}'")));
            }
            for ip in &ips {
                policy.check_ip(*ip).map_err(|e| blocked(e.to_string()))?;
            }
            let addrs: reqwest::dns::Addrs =
                Box::new(ips.into_iter().map(|ip| SocketAddr::new(ip, 0)));
            Ok(addrs)
        })
    }
}

fn is_ssrf_blocked_error(err: &reqwest::Error) -> bool {
    let mut src: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(s) = src {
        if s.is::<SsrfDnsBlocked>() {
            return true;
        }
        src = s.source();
    }
    false
}

/// Configuration for [`HttpMeshTransport`].
#[derive(Clone)]
pub struct HttpMeshTransportConfig {
    pub local_node_id: String,
    pub ssrf: SsrfPolicy,
    pub dns: Arc<dyn DnsLookup>,
    pub default_bearer_token: Option<String>,
    pub peer_tokens: BTreeMap<String, String>,
    pub default_timeout: Duration,
    pub hop_count: u64,
}

impl Default for HttpMeshTransportConfig {
    fn default() -> Self {
        Self {
            local_node_id: "local-node".to_owned(),
            ssrf: SsrfPolicy::default(),
            dns: Arc::new(SystemLookup),
            default_bearer_token: None,
            peer_tokens: BTreeMap::new(),
            default_timeout: Duration::from_millis(DEFAULT_NODE_TIMEOUT_MS),
            hop_count: 1,
        }
    }
}

/// SSRF-guarded, budget-bounded HTTP peer-to-peer implementation of [`MeshTransport`].
pub struct HttpMeshTransport {
    client: reqwest::Client,
    local_node_id: String,
    ssrf: SsrfPolicy,
    default_bearer_token: Option<String>,
    peer_tokens: RwLock<BTreeMap<String, String>>,
    default_timeout: Duration,
    hop_count: u64,
}

impl HttpMeshTransport {
    pub fn new(cfg: HttpMeshTransportConfig) -> Result<Self, MeshError> {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(
                DEFAULT_CONNECT_TIMEOUT.min(cfg.default_timeout.max(Duration::from_millis(100))),
            )
            .dns_resolver(Arc::new(GuardedMeshDns {
                dns: cfg.dns,
                policy: cfg.ssrf.clone(),
            }))
            .user_agent(pagesift_net::DEFAULT_USER_AGENT)
            .build()
            .map_err(|e| MeshError::Transport {
                availability: NodeAvailability::Unavailable,
                detail: format!("build HTTP mesh client: {e}"),
            })?;
        Ok(Self {
            client,
            local_node_id: cfg.local_node_id,
            ssrf: cfg.ssrf,
            default_bearer_token: cfg.default_bearer_token,
            peer_tokens: RwLock::new(cfg.peer_tokens),
            default_timeout: cfg.default_timeout,
            hop_count: cfg.hop_count.max(1),
        })
    }

    /// Construct an [`HttpMeshTransport`] inheriting the [`SsrfPolicy`] and DNS resolver from `scraper`.
    pub fn from_scraper(
        scraper: &Scraper,
        local_node_id: impl Into<String>,
    ) -> Result<Self, MeshError> {
        Self::from_scraper_with_hop(scraper, local_node_id, 1)
    }

    /// Construct an [`HttpMeshTransport`] with an explicit outbound mesh hop count for loop prevention.
    pub fn from_scraper_with_hop(
        scraper: &Scraper,
        local_node_id: impl Into<String>,
        hop_count: u64,
    ) -> Result<Self, MeshError> {
        let fcfg = scraper.policy().fetcher().config();
        let cfg = HttpMeshTransportConfig {
            local_node_id: local_node_id.into(),
            ssrf: fcfg.ssrf.clone(),
            dns: Arc::clone(&fcfg.dns),
            hop_count: hop_count.max(1),
            ..Default::default()
        };
        Self::new(cfg)
    }

    pub fn set_peer_token(&self, node_id: impl Into<String>, token: impl Into<String>) {
        if let Ok(mut guard) = self.peer_tokens.write() {
            guard.insert(node_id.into(), token.into());
        }
    }

    fn bearer_for(&self, node_id: &str) -> Option<String> {
        if let Ok(guard) = self.peer_tokens.read()
            && let Some(tok) = guard.get(node_id)
        {
            return Some(tok.clone());
        }
        self.default_bearer_token.clone()
    }

    fn resolve_peer_url(&self, node: &NodeDescriptor, subpath: &str) -> Result<String, MeshError> {
        let raw_base = node
            .endpoint_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MeshError::Transport {
                availability: NodeAvailability::Unavailable,
                detail: format!("peer '{}' has no configured endpoint_url", node.node_id),
            })?;

        let base = raw_base.trim_end_matches('/');
        let target = format!("{base}{subpath}");
        self.ssrf
            .check_url(&target)
            .map_err(|blocked| MeshError::Transport {
                availability: NodeAvailability::Denied,
                detail: format!(
                    "peer '{}' URL blocked by SSRF policy: {blocked}",
                    node.node_id
                ),
            })?;
        Ok(target)
    }

    fn map_reqwest_error(node_id: &str, err: reqwest::Error) -> MeshError {
        if is_ssrf_blocked_error(&err) {
            return MeshError::Transport {
                availability: NodeAvailability::Denied,
                detail: format!("peer '{node_id}' blocked by SSRF policy: {err}"),
            };
        }
        if err.is_timeout() {
            return MeshError::Transport {
                availability: NodeAvailability::TimedOut,
                detail: format!("peer '{node_id}' request timed out: {err}"),
            };
        }
        MeshError::Transport {
            availability: NodeAvailability::Unavailable,
            detail: format!("peer '{node_id}' network error: {err}"),
        }
    }

    async fn read_body_bounded(
        mut resp: reqwest::Response,
        node_id: &str,
        deadline: Instant,
        max_bytes: usize,
        truncate_on_cap: bool,
    ) -> Result<Vec<u8>, MeshError> {
        if !truncate_on_cap
            && let Some(cl) = resp.content_length()
            && cl as usize > max_bytes
        {
            return Err(MeshError::BudgetExhausted(format!(
                "peer '{node_id}' response {cl} bytes exceeds limit {max_bytes}"
            )));
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(MeshError::Transport {
                availability: NodeAvailability::TimedOut,
                detail: format!(
                    "peer '{node_id}' exceeded total request deadline before body read"
                ),
            });
        }

        let mut buf = Vec::new();
        let read_fut = async {
            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|e| Self::map_reqwest_error(node_id, e))?
            {
                if buf.len().saturating_add(chunk.len()) > max_bytes {
                    if truncate_on_cap {
                        let room = max_bytes.saturating_sub(buf.len());
                        buf.extend_from_slice(&chunk[..room]);
                        break;
                    }
                    return Err(MeshError::BudgetExhausted(format!(
                        "peer '{node_id}' streamed response exceeded limit {max_bytes} bytes"
                    )));
                }
                buf.extend_from_slice(&chunk);
            }
            Ok(buf)
        };

        tokio::time::timeout(remaining, read_fut)
            .await
            .map_err(|_| MeshError::Transport {
                availability: NodeAvailability::TimedOut,
                detail: format!("peer '{node_id}' body read exceeded shared deadline"),
            })?
    }

    async fn send_json_bounded(
        &self,
        node: &NodeDescriptor,
        url: &str,
        body: &Value,
        auth: &TenantContext,
        timeout: Duration,
        max_bytes: usize,
    ) -> Result<Vec<u8>, MeshError> {
        let deadline = Instant::now() + timeout;
        let mut req = self
            .client
            .post(url)
            .timeout(timeout)
            .header(CONTENT_TYPE, "application/json")
            .header(MESH_HOP_HEADER, self.hop_count.to_string())
            .header("x-pagesift-mesh-node", &self.local_node_id)
            .header("x-pagesift-mesh-tenant", &auth.tenant_id)
            .header("x-pagesift-mesh-actor", &auth.actor_id)
            .body(body.to_string());

        if let Some(tok) = self.bearer_for(&node.node_id) {
            req = req.header(AUTHORIZATION, format!("Bearer {tok}"));
        }

        let send_remaining = deadline.saturating_duration_since(Instant::now());
        let resp = tokio::time::timeout(send_remaining, req.send())
            .await
            .map_err(|_| MeshError::Transport {
                availability: NodeAvailability::TimedOut,
                detail: format!("peer '{}' exceeded deadline {:?}", node.node_id, timeout),
            })?
            .map_err(|e| Self::map_reqwest_error(&node.node_id, e))?;

        let status = resp.status();
        if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
            let raw =
                Self::read_body_bounded(resp, &node.node_id, deadline, MAX_ERROR_BODY_BYTES, true)
                    .await
                    .unwrap_or_default();
            let msg = String::from_utf8_lossy(&raw);
            return Err(MeshError::Transport {
                availability: NodeAvailability::Denied,
                detail: format!("peer '{}' denied request ({status}): {msg}", node.node_id),
            });
        }
        if status == StatusCode::REQUEST_TIMEOUT || status == StatusCode::GATEWAY_TIMEOUT {
            return Err(MeshError::Transport {
                availability: NodeAvailability::TimedOut,
                detail: format!("peer '{}' returned HTTP {status}", node.node_id),
            });
        }
        if !status.is_success() {
            let raw =
                Self::read_body_bounded(resp, &node.node_id, deadline, MAX_ERROR_BODY_BYTES, true)
                    .await
                    .unwrap_or_default();
            let msg = String::from_utf8_lossy(&raw);
            return Err(MeshError::Transport {
                availability: NodeAvailability::Unavailable,
                detail: format!("peer '{}' returned HTTP {status}: {msg}", node.node_id),
            });
        }

        Self::read_body_bounded(resp, &node.node_id, deadline, max_bytes, false).await
    }
}

impl MeshTransport for HttpMeshTransport {
    fn query_node<'a>(
        &'a self,
        node: &'a NodeDescriptor,
        req: &'a FederatedQueryRequest,
        auth: &'a TenantContext,
    ) -> BoxFuture<'a, Result<NodeHitBatch, MeshError>> {
        Box::pin(async move {
            let url = self.resolve_peer_url(node, "/v2/mesh/link/query")?;
            let timeout = req
                .budget
                .deadline_ms
                .map(Duration::from_millis)
                .unwrap_or(self.default_timeout)
                .max(Duration::from_millis(50));
            let cap = req
                .budget
                .memory_cap_bytes
                .clamp(64 * 1024, MAX_QUERY_RESPONSE_BYTES);

            let payload = json!({
                "wireMode": "mesh_transport",
                "meshHop": self.hop_count,
                "queryId": req.query_id,
                "topic": req.topic,
                "query": req.topic,
                "domains": req.domains,
                "entities": req.entities,
                "timeRange": req.time_range,
                "maxNodes": 1,
                "maxFreshnessMs": req.max_freshness_ms,
                "isAggregate": req.is_aggregate,
                "budget": req.budget,
                "auth": auth,
            });

            let started = Instant::now();
            let raw = self
                .send_json_bounded(node, &url, &payload, auth, timeout, cap)
                .await?;
            let rtt_ms = started.elapsed().as_millis().min(u32::MAX as u128) as u32;

            let val: Value = serde_json::from_slice(&raw).map_err(|e| MeshError::Transport {
                availability: NodeAvailability::Unavailable,
                detail: format!("peer '{}' returned invalid JSON: {e}", node.node_id),
            })?;

            if let Ok(mut batch) = serde_json::from_value::<NodeHitBatch>(val.clone()) {
                if batch.node_id.is_empty() {
                    batch.node_id = node.node_id.clone();
                }
                if batch.rtt_ms == 0 {
                    batch.rtt_ms = rtt_ms;
                }
                return Ok(batch);
            }

            // Fallback: accept standard `/v2/mesh/link/query` envelope `{ results: [...] }`
            if let Some(arr) = val.get("results").and_then(Value::as_array) {
                let mut hits = Vec::with_capacity(arr.len());
                for item in arr {
                    if let Ok(hit) = serde_json::from_value::<MatchedKnowledgeHit>(item.clone()) {
                        hits.push(hit);
                    }
                }
                return Ok(NodeHitBatch {
                    node_id: node.node_id.clone(),
                    hits,
                    rtt_ms,
                });
            }

            Err(MeshError::Transport {
                availability: NodeAvailability::Unavailable,
                detail: format!(
                    "peer '{}' query response missing 'hits' or 'results'",
                    node.node_id
                ),
            })
        })
    }

    fn fetch_bundle<'a>(
        &'a self,
        node: &'a NodeDescriptor,
        diff: &'a BundleDiffRequest,
        auth: &'a TenantContext,
    ) -> BoxFuture<'a, Result<Vec<u8>, MeshError>> {
        Box::pin(async move {
            let url = self.resolve_peer_url(node, "/v2/mesh/bundle/export")?;
            let max_wire = diff
                .max_bytes
                .min(node.max_bundle_bytes.max(1024))
                .min(DEFAULT_MAX_BUNDLE_BYTES);
            let max_http = max_wire
                .saturating_mul(2)
                .clamp(64 * 1024, MAX_BUNDLE_RESPONSE_BYTES);

            let payload = json!({
                "wireMode": "mesh_transport",
                "meshHop": self.hop_count,
                "bundleId": diff.bundle_id,
                "knownUnits": diff.known_units,
                "maxBytes": max_wire,
                "auth": auth,
            });

            let raw = self
                .send_json_bounded(node, &url, &payload, auth, self.default_timeout, max_http)
                .await?;
            let val: Value = serde_json::from_slice(&raw).map_err(|e| {
                MeshError::Codec(format!(
                    "decode peer '{}' bundle export response: {e}",
                    node.node_id
                ))
            })?;

            let b64 = val
                .get("wireBytesBase64")
                .or_else(|| val.get("bundleBytesBase64"))
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    MeshError::Codec(format!(
                        "peer '{}' bundle export missing wireBytesBase64",
                        node.node_id
                    ))
                })?;

            let wire_bytes = pagesift_base64::STANDARD
                .decode_to_vec(b64.as_bytes())
                .map_err(|e| {
                    MeshError::Codec(format!(
                        "invalid base64 bundle from peer '{}': {e}",
                        node.node_id
                    ))
                })?;
            if wire_bytes.len() > max_wire {
                return Err(MeshError::BudgetExhausted(format!(
                    "peer '{}' bundle {} bytes exceeds max_bytes {max_wire}",
                    node.node_id,
                    wire_bytes.len()
                )));
            }
            Ok(wire_bytes)
        })
    }

    fn push_events<'a>(
        &'a self,
        node: &'a NodeDescriptor,
        events: &'a [MeshEvent],
        auth: &'a TenantContext,
    ) -> BoxFuture<'a, Result<EventAck, MeshError>> {
        Box::pin(async move {
            let url = self.resolve_peer_url(node, "/v2/mesh/events/publish")?;
            let payload = json!({
                "wireMode": "mesh_transport",
                "meshHop": self.hop_count,
                "fromNode": self.local_node_id,
                "events": events,
                "auth": auth,
            });

            let raw = self
                .send_json_bounded(
                    node,
                    &url,
                    &payload,
                    auth,
                    self.default_timeout,
                    MAX_EVENT_ACK_BYTES,
                )
                .await?;
            let val: Value = serde_json::from_slice(&raw).map_err(|e| MeshError::Transport {
                availability: NodeAvailability::Unavailable,
                detail: format!(
                    "peer '{}' returned invalid EventAck JSON: {e}",
                    node.node_id
                ),
            })?;

            if let Ok(ack) = serde_json::from_value::<EventAck>(val.clone()) {
                return Ok(ack);
            }
            let accepted_count = val
                .get("acceptedCount")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(events.len());
            let high_water_seq = val
                .get("highWaterSeq")
                .or_else(|| val.get("contiguousSeq"))
                .and_then(Value::as_u64)
                .unwrap_or_else(|| events.iter().map(|e| e.seq).max().unwrap_or(0));
            Ok(EventAck {
                node_id: node.node_id.clone(),
                accepted_count,
                high_water_seq,
            })
        })
    }
}
