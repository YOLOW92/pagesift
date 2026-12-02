"""Milestone E2 opaque-box E2E suite: SPEC-R2-02..08 (1.8 Mesh: 70 tests + 2 self-tests)."""

from __future__ import annotations

import base64
import concurrent.futures
import contextlib
import json
import struct
import threading
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from fixtures.mesh import (
    MESH_FIXTURE_BUILDERS,
    mesh_fixture_bytes,
    mesh_fixture_json,
    mesh_fixture_path,
    verify_mesh_fixtures,
)
from harness.api_client import ApiClient, HttpResponse, ServeProcess
from harness.assertions import (
    assert_api_ok,
    assert_cli_exit,
    assert_json_has,
    register_self_test,
    register_test,
)
from harness.cluster_harness import blake3_hex, listening_ports
from harness.contracts import CLI_SUBCOMMANDS_1_8, ERROR_CODES, HTTP_ROUTES_1_8
from harness.env import IsolatedEnv, proc_status, reserve_tcp_port
from harness.mcp_client import McpStdioClient
from harness.mock_origin import MockOriginServer, RouteResponse

# ---------------------------------------------------------------------------
# Centralized Mesh Contract Constants (kept in suite_mesh.py per E2 ownership)
# ---------------------------------------------------------------------------

MESH_HTTP_BASE: str = HTTP_ROUTES_1_8["mesh"]  # "/v2/mesh"
MESH_CLI_CMD: str = CLI_SUBCOMMANDS_1_8["mesh"]  # "mesh"
MESH_MCP_TOOL: str = "pagesift_mesh"

MESH_HTTP_SUBROUTES: dict[str, str] = {
    "link_peers": "link/peers",
    "link_discover": "link/discover",
    "link_query": "link/query",
    "match_align": "match/align",
    "match_unmerge": "match/unmerge",
    "match_entities": "match/entities",
    "bundle_export": "bundle/export",
    "bundle_import": "bundle/import",
    "bundle_verify": "bundle/verify",
    "memory_put": "memory/put",
    "memory_query": "memory/query",
    "memory_stats": "memory/stats",
    "memory_evict": "memory/evict",
    "events_subscribe": "events/subscribe",
    "events_publish": "events/publish",
    "events_poll": "events/poll",
    "events_ack": "events/ack",
    "team_research": "team/research",
    "team_tasks": "team/tasks",
    "team_update": "team/update",
    "trust_tokens": "trust/tokens",
    "trust_revoke": "trust/revoke",
    "trust_audit": "trust/audit",
    "trust_aggregate": "trust/aggregate",
    "learn_feedback": "learn/feedback",
    "learn_scores": "learn/scores",
}


# ---------------------------------------------------------------------------
# LocalMeshCluster: Parallel Isolated Peer Orchestrator
# ---------------------------------------------------------------------------

@dataclass
class MeshPeerNode:
    node_id: str
    domains: tuple[str, ...]
    env: IsolatedEnv
    srv: ServeProcess
    port: int
    api_keys: list[str] = field(default_factory=list)

    @property
    def base_url(self) -> str:
        return self.srv.base_url

    def client(self, *, api_key: str | None = None, timeout: float = 10.0) -> ApiClient:
        return self.srv.client(api_key=api_key, timeout=timeout)


class LocalMeshCluster:
    """Manages N isolated peer `ServeProcess` instances with parallel startup/teardown via ExitStack."""

    def __init__(self, ctx: Any, *, timeout: float | None = None) -> None:
        self._ctx = ctx
        self._timeout = float(timeout if timeout is not None else min(float(ctx.timeout), 12.0))
        self._stack = contextlib.ExitStack()
        self.nodes: dict[str, MeshPeerNode] = {}

    def __enter__(self) -> LocalMeshCluster:
        self._stack.__enter__()
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        try:
            self.stop_all()
        finally:
            self._stack.__exit__(exc_type, exc, tb)

    def add_node(
        self,
        node_id: str,
        *,
        domains: tuple[str, ...] = (),
        api_keys: list[str] | None = None,
        extra_args: list[str] | None = None,
        extra_env: dict[str, str] | None = None,
    ) -> MeshPeerNode:
        iso = self._stack.enter_context(self._ctx.new_env(prefix=f"ps_mesh_{node_id}_"))
        port = reserve_tcp_port("127.0.0.1")
        srv = ServeProcess(
            host="127.0.0.1",
            port=port,
            data_dir=iso.data_dir,
            bin_path=self._ctx.bin_path,
            api_keys=list(api_keys or []),
            allow_cidrs=["127.0.0.0/8"],
            extra_args=list(extra_args or []),
            extra_env=dict(extra_env or {}),
        )
        self._stack.callback(srv.stop)
        node = MeshPeerNode(
            node_id=node_id,
            domains=tuple(domains),
            env=iso,
            srv=srv,
            port=port,
            api_keys=list(api_keys or []),
        )
        self.nodes[node_id] = node
        return node

    def start_all(self, *, timeout: float | None = None) -> LocalMeshCluster:
        if not self.nodes:
            return self
        eff_timeout = float(timeout if timeout is not None else self._timeout)
        with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, len(self.nodes))) as pool:
            futs = [pool.submit(node.srv.start, eff_timeout) for node in self.nodes.values()]
            for fut in futs:
                fut.result(timeout=eff_timeout + 3.0)
        return self

    def stop_all(self) -> None:
        running = [n for n in self.nodes.values() if n.srv.pid is not None]
        if not running:
            return
        with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, len(running))) as pool:
            futs = [pool.submit(n.srv.stop) for n in running]
            for fut in futs:
                try:
                    fut.result(timeout=8.0)
                except Exception:
                    pass

    def kill_node(self, node_id: str) -> None:
        self.nodes[node_id].srv.stop()

    def restart_node(self, node_id: str, *, timeout: float | None = None) -> MeshPeerNode:
        eff_timeout = float(timeout if timeout is not None else self._timeout)
        node = self.nodes[node_id]
        node.srv.restart(timeout=eff_timeout)
        return node

    def register_all_peers(self, *, timeout: float | None = None) -> None:
        eff_timeout = float(timeout if timeout is not None else min(float(self._ctx.timeout), 10.0))
        all_nodes = list(self.nodes.values())
        for src in all_nodes:
            cli = src.client(api_key=src.api_keys[0] if src.api_keys else None, timeout=eff_timeout)
            for peer in all_nodes:
                if peer.node_id == src.node_id:
                    continue
                resp = cli.mesh(
                    MESH_HTTP_SUBROUTES["link_peers"],
                    method="POST",
                    payload={
                        "nodeId": peer.node_id,
                        "endpoint": peer.base_url,
                        "domains": list(peer.domains),
                    },
                )
                assert_api_ok(resp)


# ---------------------------------------------------------------------------
# Assertion & Payload Helpers (Zero Fake Passes)
# ---------------------------------------------------------------------------

def _req_timeout(ctx: Any, cap: float = 10.0) -> float:
    return min(float(ctx.timeout), cap)


def _assert_error_in(
    resp: HttpResponse,
    allowed_codes: set[str],
    *,
    label: str = "mesh error",
) -> dict[str, Any]:
    if resp.status == 404 and "NOT_FOUND" not in allowed_codes:
        raise AssertionError(
            f"{label}: got HTTP 404 NOT_FOUND (endpoint missing/unimplemented; "
            f"expected one of {sorted(allowed_codes)}): body={resp.text[:400]}"
        )
    if not isinstance(resp.json_body, dict):
        raise AssertionError(
            f"{label}: expected JSON error envelope for {sorted(allowed_codes)}, "
            f"got HTTP {resp.status} non-JSON: {resp.text[:400]}"
        )
    if resp.json_body.get("success") is not False:
        raise AssertionError(f"{label}: expected success=false, got {resp.json_body}")
    code = resp.json_body.get("code")
    if code not in allowed_codes:
        raise AssertionError(
            f"{label}: expected error code in {sorted(allowed_codes)}, got {code!r} "
            f"(HTTP {resp.status}): body={resp.json_body}"
        )
    expected_statuses = {ERROR_CODES[c] for c in allowed_codes if c in ERROR_CODES}
    if expected_statuses and resp.status not in expected_statuses:
        raise AssertionError(
            f"{label}: HTTP status {resp.status} does not match mapped statuses {sorted(expected_statuses)} "
            f"for code={code!r}: body={resp.json_body}"
        )
    return resp.json_body


def _assert_cli_not_unimplemented(res: Any, *, label: str = "mesh cli") -> None:
    combined = f"{res.stdout}\n{res.stderr}".lower()
    if "unrecognized subcommand" in combined or "unknown subcommand" in combined:
        raise AssertionError(f"{label}: CLI subcommand `{MESH_CLI_CMD}` not implemented: {res.stderr[:400]}")


def _mcp_assert_mesh_tool(mcp: McpStdioClient) -> None:
    mcp.initialize()
    listed = mcp.list_tools()
    tools = (listed.get("result") or {}).get("tools") or []
    names = {t.get("name") for t in tools if isinstance(t, dict)}
    assert MESH_MCP_TOOL in names, f"MCP tool {MESH_MCP_TOOL!r} missing from tools/list: {sorted(n for n in names if n)}"


def _mcp_call_mesh(mcp: McpStdioClient, arguments: dict[str, Any], *, timeout: float = 10.0) -> dict[str, Any]:
    resp = mcp.call_tool(MESH_MCP_TOOL, arguments, timeout=timeout)
    if "error" in resp and resp["error"] is not None:
        raise AssertionError(f"MCP {MESH_MCP_TOOL} returned JSON-RPC error: {resp['error']}")
    result = resp.get("result")
    if not isinstance(result, dict):
        raise AssertionError(f"MCP {MESH_MCP_TOOL} missing result dict: {resp}")
    if result.get("isError") is True:
        raise AssertionError(f"MCP {MESH_MCP_TOOL} returned isError=true: {result}")
    # Support structuredContent or text JSON content
    if isinstance(result.get("structuredContent"), dict):
        return result["structuredContent"]
    content = result.get("content") or []
    for item in content:
        if isinstance(item, dict) and isinstance(item.get("text"), str):
            try:
                parsed = json.loads(item["text"])
                if isinstance(parsed, dict):
                    return parsed
            except json.JSONDecodeError:
                pass
    return result


def _seed_node_corpus(cli: ApiClient, corpus: dict[str, Any], *, source_id: str | None = None) -> dict[str, Any]:
    docs_payload = []
    for doc in corpus.get("documents", []):
        texts = [u.get("text", "") for u in doc.get("units", [])]
        docs_payload.append({
            "url": doc["url"],
            "originRoot": doc.get("originRoot", doc["url"]),
            "title": doc.get("title", ""),
            "markdown": "\n\n".join(texts),
            "units": doc.get("units", []),
        })
    sid = source_id or f"mesh-{corpus.get('nodeId', 'src')}"
    resp = cli.context(
        "ingest",
        payload={"sourceId": sid, "persist": True, "documents": docs_payload},
    )
    return assert_api_ok(resp)


def _launch_3node_corpora(ctx: Any, cluster: LocalMeshCluster) -> tuple[MeshPeerNode, MeshPeerNode, MeshPeerNode]:
    fin_data = mesh_fixture_json("corpora/node_finance.json")
    tech_data = mesh_fixture_json("corpora/node_tech.json")
    energy_data = mesh_fixture_json("corpora/node_energy.json")

    n_fin = cluster.add_node("node-fin", domains=tuple(fin_data["domains"]))
    n_tech = cluster.add_node("node-tech", domains=tuple(tech_data["domains"]))
    n_energy = cluster.add_node("node-energy", domains=tuple(energy_data["domains"]))
    cluster.start_all()

    t = _req_timeout(ctx)
    _seed_node_corpus(n_fin.client(timeout=t), fin_data)
    _seed_node_corpus(n_tech.client(timeout=t), tech_data)
    _seed_node_corpus(n_energy.client(timeout=t), energy_data)
    cluster.register_all_peers(timeout=t)
    return n_fin, n_tech, n_energy


def _probe_link_discover_ok(cli: ApiClient, *, label: str) -> dict[str, Any]:
    r = cli.mesh(MESH_HTTP_SUBROUTES["link_discover"], method="GET")
    return assert_api_ok(r) if r.status == 200 else _raise_probe_fail(r, label=label)


def _raise_probe_fail(resp: HttpResponse, *, label: str) -> Any:
    raise AssertionError(
        f"{label}: positive Mesh baseline probe failed (HTTP {resp.status}): {resp.text[:400]}"
    )


def _flatten_lower(obj: Any) -> str:
    return json.dumps(obj, ensure_ascii=False).lower()


# ---------------------------------------------------------------------------
# Suite Self-Tests (--self-test)
# ---------------------------------------------------------------------------

@register_self_test("mesh_fixtures_integrity", "Verify all 17 deterministic Mesh fixtures, BLAKE3 digest & binary headers")
def _selftest_mesh_fixtures(ctx: Any) -> None:
    verify_mesh_fixtures()
    assert len(MESH_FIXTURE_BUILDERS) == 17, f"Expected 17 mesh fixtures, got {len(MESH_FIXTURE_BUILDERS)}"

    bomb = mesh_fixture_bytes("bundles/zstd_bomb_bundle.ysb")
    assert bomb[:4] == b"\x28\xb5\x2f\xfd", f"Invalid zstd magic in zstd_bomb_bundle.ysb: {bomb[:4]!r}"
    assert bomb[4:5] == b"\xe0", f"Invalid zstd FHD in zstd_bomb_bundle.ysb: {bomb[4:5]!r}"
    declared_size = struct.unpack("<Q", bomb[5:13])[0]
    assert declared_size == 64 * 1024 * 1024 * 1024, f"Expected 64 GiB FCS, got {declared_size}"
    assert len(bomb) == 16, f"Expected compact 16-byte zstd bomb fixture, got {len(bomb)} bytes"

    v999 = mesh_fixture_bytes("bundles/version_999.ysb")
    assert v999[:4] == b"YSB1", f"Invalid YSB1 magic in version_999.ysb: {v999[:4]!r}"
    ver_u16 = struct.unpack("<H", v999[4:6])[0]
    assert ver_u16 == 999, f"Expected formatVersion=999, got {ver_u16}"

    corrupt = mesh_fixture_bytes("bundles/corrupt_truncated.ysb")
    assert corrupt[:4] == b"YSB1" and len(corrupt) == 24, f"Unexpected corrupt_truncated.ysb shape: {len(corrupt)}"

    untrusted = mesh_fixture_json("bundles/untrusted_third_party.json")
    canonical = json.dumps(untrusted["bundle"], separators=(",", ":"), ensure_ascii=False, sort_keys=True).encode("utf-8")
    expected_digest = blake3_hex(canonical)
    assert untrusted["digest"] == expected_digest, (
        f"BLAKE3 mismatch in untrusted_third_party.json: {untrusted['digest']} != {expected_digest}"
    )

    for rel in (
        "corpora/node_finance.json",
        "corpora/node_tech.json",
        "corpora/node_energy.json",
        "entities/cross_lingual_aapl.json",
        "mirrors/sec_origin_root.json",
        "traps/false_merge_cloudscale.json",
        "traps/unit_mismatch_usd_cny.json",
        "traps/transitive_contradiction.json",
        "memory/eviction_budget_cases.json",
        "events/out_of_order_stream.json",
        "team/ai_datacenter_domains.json",
        "policies/tenant_acl_matrix.json",
        "policies/single_element_inference.json",
    ):
        p = mesh_fixture_path(rel)
        data = mesh_fixture_json(rel)
        assert isinstance(data, dict) and len(data) > 0, f"Fixture {p} must be non-empty JSON object"


@register_self_test("mesh_cluster_harness", "Verify LocalMeshCluster spins up 3 isolated ServeProcess peers & cleans sockets")
def _selftest_mesh_cluster_harness(ctx: Any) -> None:
    pids: list[int] = []
    ports: list[int] = []
    procs: list[ServeProcess] = []
    with LocalMeshCluster(ctx, timeout=min(float(ctx.timeout), 12.0)) as cluster:
        n1 = cluster.add_node("peer-a", domains=("finance",))
        n2 = cluster.add_node("peer-b", domains=("tech",))
        n3 = cluster.add_node("peer-c", domains=("energy",))
        cluster.start_all()

        for node in (n1, n2, n3):
            assert node.srv.pid is not None, f"Node {node.node_id} has no PID after start"
            pids.append(node.srv.pid)
            ports.append(node.port)
            procs.append(node.srv)
            r = node.client(timeout=5.0).healthz()
            assert r.status == 200 and r.text.strip() == "ok", f"Node {node.node_id} healthz failed: {r.status} {r.text}"
            bound = listening_ports(node.srv.pid)
            assert node.port in bound, f"Node {node.node_id} port {node.port} not found in listening_ports={bound}"

        assert len(set(pids)) == 3, f"Expected 3 distinct peer PIDs, got {pids}"
        assert len(set(ports)) == 3, f"Expected 3 distinct ephemeral ports, got {ports}"

    for srv, pid in zip(procs, pids):
        assert srv.pid is None, f"ServeProcess for PID {pid} was not cleared on ExitStack exit"
        assert listening_ports(pid) == [], f"Exited PID {pid} still has listening sockets"


# ===========================================================================
# SPEC-R2-02: 1.8 Mesh — Link (Federated Discovery & Querying, 10 tests)
# ===========================================================================

@register_test("R2-02-T1-01", "SPEC-R2-02", 1, "mesh", "Link 3-node capability discovery returns domains, counts, freshness & policy")
def _test_r2_02_t1_01(ctx: Any) -> None:
    with LocalMeshCluster(ctx) as cluster:
        n_fin, n_tech, n_energy = _launch_3node_corpora(ctx, cluster)
        cli = n_fin.client(timeout=_req_timeout(ctx))
        disc = assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["link_discover"], method="GET"))
        peers = disc.get("nodes") or disc.get("peers") or []
        by_id = {p.get("nodeId"): p for p in peers if isinstance(p, dict)}
        for expected_id, exp_domain in (("node-fin", "finance"), ("node-tech", "technology"), ("node-energy", "energy")):
            assert expected_id in by_id, f"Missing {expected_id} in discover response: {disc}"
            entry = by_id[expected_id]
            assert exp_domain in (entry.get("domains") or []), f"Missing domain {exp_domain!r} for {expected_id}: {entry}"
            assert isinstance(entry.get("freshnessMs"), int) and not isinstance(entry.get("freshnessMs"), bool) and entry["freshnessMs"] > 0, f"Invalid freshnessMs for {expected_id}: {entry}"
            assert entry.get("accessPolicy"), f"Missing accessPolicy for {expected_id}: {entry}"
            cnt = entry.get("docCount", entry.get("unitCount"))
            assert isinstance(cnt, int) and not isinstance(cnt, bool) and cnt >= 1, (
                f"Expected >=1 doc/unit count for {expected_id}: {entry}"
            )


@register_test("R2-02-T1-02", "SPEC-R2-02", 1, "mesh", "Link selective domain/cost routing avoids querying irrelevant energy node")
def _test_r2_02_t1_02(ctx: Any) -> None:
    with LocalMeshCluster(ctx) as cluster:
        n_fin, n_tech, n_energy = _launch_3node_corpora(ctx, cluster)
        cli = n_tech.client(timeout=_req_timeout(ctx))
        res = assert_api_ok(
            cli.mesh(
                MESH_HTTP_SUBROUTES["link_query"],
                method="POST",
                payload={"query": "Apple Q3 revenue", "domain": "finance"},
            )
        )
        queried = set(res.get("queriedNodes") or [])
        assert "node-fin" in queried, f"Expected finance node 'node-fin' in queriedNodes: {res}"
        assert "node-energy" not in queried, f"Selective routing unnecessarily broadcast to 'node-energy': {res}"
        assert "94.9" in _flatten_lower(res), f"Expected AAPL Q3 revenue 94.9 in federated results: {res}"


@register_test("R2-02-T1-03", "SPEC-R2-02", 1, "mesh", "Link cross-node conflicting claims (4.5% vs 4.75%) preserved with conflict markers")
def _test_r2_02_t1_03(ctx: Any) -> None:
    with LocalMeshCluster(ctx) as cluster:
        n_fin, n_tech, _ = _launch_3node_corpora(ctx, cluster)
        cli = n_fin.client(timeout=_req_timeout(ctx))
        res = assert_api_ok(
            cli.mesh(
                MESH_HTTP_SUBROUTES["link_query"],
                method="POST",
                payload={"query": "policy interest rate"},
            )
        )
        txt = _flatten_lower(res)
        assert "4.5%" in txt and "4.75%" in txt, f"Expected both 4.5% and 4.75% claims preserved: {res}"
        conflicts = res.get("conflicts") or []
        assert len(conflicts) >= 1, f"Expected explicit non-empty 'conflicts' annotation: {res}"


@register_test("R2-02-T1-04", "SPEC-R2-02", 1, "mesh", "Link single-node zero-peer CLI query succeeds offline with queriedRemoteNodes=0")
def _test_r2_02_t1_04(ctx: Any) -> None:
    fin_data = mesh_fixture_json("corpora/node_finance.json")
    # Seed isolated local store via ServeProcess then stop server and query via CLI standalone
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
        _seed_node_corpus(srv.client(timeout=_req_timeout(ctx)), fin_data)

    res = ctx.env.run_cli(
        [MESH_CLI_CMD, "link", "query", "--store", str(ctx.env.store_dir), "Apple revenue", "--json"],
        timeout=_req_timeout(ctx),
    )
    _assert_cli_not_unimplemented(res, label="R2-02-T1-04")
    assert_cli_exit(res, 0)
    payload = json.loads(res.stdout)
    q_remote = payload.get("queriedRemoteNodes")
    assert isinstance(q_remote, int) and not isinstance(q_remote, bool) and q_remote == 0, (
        f"Expected explicit queriedRemoteNodes==0 in standalone CLI: {payload}"
    )
    assert "94.9" in _flatten_lower(payload), f"Expected local AAPL revenue evidence in CLI output: {payload}"


@register_test("R2-02-T1-05", "SPEC-R2-02", 1, "mesh", "Link external index adapter federated query via MCP preserves source & time")
def _test_r2_02_t1_05(ctx: Any) -> None:
    with MockOriginServer() as origin:
        ext_payload = {
            "results": [
                {
                    "unitId": "ext-idx-1",
                    "source": "external-sec-index",
                    "observedAt": "2026-01-01T00:00:00Z",
                    "text": "External index confirms AAPL Q3 net sales $94.9B.",
                }
            ]
        }
        origin.add_route(
            "/ext-index",
            body=json.dumps(ext_payload),
            content_type="application/json",
        )
        with McpStdioClient(bin_path=ctx.bin_path, data_dir=ctx.env.data_dir) as mcp:
            _mcp_assert_mesh_tool(mcp)
            out = _mcp_call_mesh(
                mcp,
                {
                    "action": "link_query",
                    "query": "AAPL Q3 net sales",
                    "externalAdapters": [{"id": "sec-ext", "endpoint": origin.url("/ext-index")}],
                },
                timeout=_req_timeout(ctx),
            )
            txt = _flatten_lower(out)
            assert "external-sec-index" in txt or "sec-ext" in txt, f"Missing external adapter provenance in MCP response: {out}"
            assert "2026-01-01t00:00:00z" in txt, f"Missing temporal semantics in MCP external query response: {out}"
            assert origin.request_count("/ext-index") >= 1, (
                f"Expected MCP external adapter query to hit /ext-index at least once, got {origin.request_count('/ext-index')}"
            )


@register_test("R2-02-T2-01", "SPEC-R2-02", 2, "mesh", "Link killed peer marks node unavailable and NEVER marks fact absent (unavailable != absent)")
def _test_r2_02_t2_01(ctx: Any) -> None:
    with LocalMeshCluster(ctx) as cluster:
        n_fin, n_tech, _ = _launch_3node_corpora(ctx, cluster)
        cli = n_fin.client(timeout=_req_timeout(ctx))
        # Zero Fake Pass probe: verify discover works before fault injection
        _probe_link_discover_ok(cli, label="R2-02-T2-01 pre-kill discover")

        cluster.kill_node("node-tech")
        resp = cli.mesh(
            MESH_HTTP_SUBROUTES["link_query"],
            method="POST",
            payload={"query": "Quantum-X"},
        )
        if resp.status not in (200, 206):
            raise AssertionError(f"Expected 200/206 partial response when node-tech is down, got {resp.status}: {resp.text[:400]}")
        body = resp.json_body if isinstance(resp.json_body, dict) else {}
        assert body.get("status") == "partial", f"Expected status=='partial' on node outage: {body}"
        unavail = set(body.get("unavailableNodes") or [])
        assert "node-tech" in unavail, f"Expected 'node-tech' in unavailableNodes: {body}"
        assert body.get("absent") is not True, f"Violated unavailable != absent invariant: {body}"


@register_test("R2-02-T2-02", "SPEC-R2-02", 2, "mesh", "Link all remote peers down with deadlineMs=300 returns structured timeout/unavailable")
def _test_r2_02_t2_02(ctx: Any) -> None:
    with LocalMeshCluster(ctx) as cluster:
        n_fin, _, _ = _launch_3node_corpora(ctx, cluster)
        cli = n_fin.client(timeout=_req_timeout(ctx))
        _probe_link_discover_ok(cli, label="R2-02-T2-02 pre-kill discover")

        cluster.kill_node("node-tech")
        cluster.kill_node("node-energy")
        t0 = time.monotonic()
        resp = cli.mesh(
            MESH_HTTP_SUBROUTES["link_query"],
            method="POST",
            payload={"query": "Quantum-X", "requireRemote": True, "deadlineMs": 300},
        )
        elapsed = time.monotonic() - t0
        assert elapsed < 2.0, f"Deadline budget exceeded: {elapsed:.2f}s >= 2.0s"
        if resp.status == 404:
            raise AssertionError(f"Got 404 NOT_FOUND instead of structured partial/timeout: {resp.text[:400]}")
        body = resp.json_body if isinstance(resp.json_body, dict) else {}
        st = str(body.get("status", "")).lower()
        code = str(body.get("code", "")).upper()
        assert st in ("partial", "unavailable", "timeout") or code in ("TIMEOUT", "BUSY", "UPSTREAM_ERROR"), (
            f"Expected structured unavailable/timeout response, got HTTP {resp.status}: {body}"
        )


@register_test("R2-02-T2-03", "SPEC-R2-02", 2, "mesh", "Link cyclic peer topology terminates within bounded maxHops without loop amplification")
def _test_r2_02_t2_03(ctx: Any) -> None:
    with LocalMeshCluster(ctx) as cluster:
        fin = mesh_fixture_json("corpora/node_finance.json")
        tech = mesh_fixture_json("corpora/node_tech.json")
        na = cluster.add_node("node-a", domains=("finance",))
        nb = cluster.add_node("node-b", domains=("technology",))
        cluster.start_all()
        t = _req_timeout(ctx)
        _seed_node_corpus(na.client(timeout=t), fin, source_id="cyc-a")
        _seed_node_corpus(nb.client(timeout=t), tech, source_id="cyc-b")
        cluster.register_all_peers(timeout=t)

        t0 = time.monotonic()
        res = assert_api_ok(
            na.client(timeout=t).mesh(
                MESH_HTTP_SUBROUTES["link_query"],
                method="POST",
                payload={"query": "Quantum-X", "maxHops": 2},
            )
        )
        assert (time.monotonic() - t0) < 2.0, "Cyclic peer query took >= 2.0s"
        visited = res.get("visitedNodes") or res.get("queriedNodes")
        assert isinstance(visited, list) and len(visited) >= 1, (
            f"Expected non-empty visitedNodes/queriedNodes in cyclic query response: {res}"
        )
        assert any(nid in visited for nid in ("node-a", "node-b")), (
            f"Expected 'node-a' or 'node-b' in visitedNodes={visited}: {res}"
        )
        assert len(visited) == len(set(visited)), f"Loop amplification detected in visitedNodes={visited}"


@register_test("R2-02-T2-04", "SPEC-R2-02", 2, "mesh", "Link isolates malformed/incompatible peer response without crashing healthy query")
def _test_r2_02_t2_04(ctx: Any) -> None:
    with MockOriginServer() as bad_peer:
        bad_peer.add_route("/v2/mesh/link/query", body="{corrupt-json", content_type="application/json")
        bad_peer.add_route(
            "/v2/mesh/link/discover",
            body=json.dumps({"protocolVersion": 999, "broken": True}),
            content_type="application/json",
        )
        with LocalMeshCluster(ctx) as cluster:
            fin = mesh_fixture_json("corpora/node_finance.json")
            na = cluster.add_node("node-healthy", domains=("finance",))
            cluster.start_all()
            cli = na.client(timeout=_req_timeout(ctx))
            _seed_node_corpus(cli, fin)
            assert_api_ok(
                cli.mesh(
                    MESH_HTTP_SUBROUTES["link_peers"],
                    method="POST",
                    payload={"nodeId": "bad-peer", "endpoint": bad_peer.base_url, "domains": ["finance"]},
                )
            )
            res = assert_api_ok(
                cli.mesh(
                    MESH_HTTP_SUBROUTES["link_query"],
                    method="POST",
                    payload={"query": "Apple Q3 revenue"},
                )
            )
            assert "94.9" in _flatten_lower(res), f"Healthy node results lost due to bad peer: {res}"
            bad_set = set(res.get("unavailableNodes") or []) | set(res.get("failedPeers") or [])
            assert "bad-peer" in bad_set, f"Expected 'bad-peer' isolated in unavailableNodes/failedPeers: {res}"
            assert cli.healthz().status == 200, "Healthy node crashed after malformed peer response"


@register_test("R2-02-T2-05", "SPEC-R2-02", 2, "mesh", "Link 20 concurrent federated queries during node kill & restart avoid stale cache or deadlock")
def _test_r2_02_t2_05(ctx: Any) -> None:
    with LocalMeshCluster(ctx) as cluster:
        n_fin, _, _ = _launch_3node_corpora(ctx, cluster)
        cli = n_fin.client(timeout=_req_timeout(ctx))
        _probe_link_discover_ok(cli, label="R2-02-T2-05 baseline discover")

        errors: list[str] = []
        lock = threading.Lock()

        def worker(idx: int) -> dict[str, Any]:
            c = n_fin.client(timeout=8.0)
            r = c.mesh(MESH_HTTP_SUBROUTES["link_query"], method="POST", payload={"query": f"electricity tariff {idx}"})
            if r.status >= 500 or r.status == 404 or not isinstance(r.json_body, dict):
                with lock:
                    errors.append(f"worker {idx}: status={r.status}, body={r.text[:200]}")
                return {}
            return r.json_body

        with concurrent.futures.ThreadPoolExecutor(max_workers=8) as pool:
            futs_pre = [pool.submit(worker, i) for i in range(10)]
            cluster.kill_node("node-energy")
            futs_down = [pool.submit(worker, i + 10) for i in range(10)]
            for f in futs_pre + futs_down:
                f.result(timeout=10.0)

        assert not errors, f"Concurrent Link query errors during outage: {errors}"
        down_res = assert_api_ok(
            cli.mesh(MESH_HTTP_SUBROUTES["link_query"], method="POST", payload={"query": "electricity tariff"})
        )
        assert "node-energy" in set(down_res.get("unavailableNodes") or []), (
            f"Stale cached healthy status returned while node-energy was dead: {down_res}"
        )
        cluster.restart_node("node-energy")
        rec_res = assert_api_ok(
            cli.mesh(MESH_HTTP_SUBROUTES["link_query"], method="POST", payload={"query": "electricity tariff"})
        )
        assert "node-energy" not in set(rec_res.get("unavailableNodes") or []), (
            f"node-energy remained unavailable after restart: {rec_res}"
        )


# ===========================================================================
# SPEC-R2-03: 1.8 Mesh — Match (Entity/Claim Alignment & originRoot, 10 tests)
# ===========================================================================

@register_test("R2-03-T1-01", "SPEC-R2-03", 1, "mesh", "Match aligns cross-lingual entities ('苹果公司' <-> 'Apple Inc. (AAPL)') with evidence")
def _test_r2_03_t1_01(ctx: Any) -> None:
    fx = mesh_fixture_json("entities/cross_lingual_aapl.json")["crossLingualPair"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
        cli = srv.client(timeout=_req_timeout(ctx))
        res = assert_api_ok(
            cli.mesh(
                MESH_HTTP_SUBROUTES["match_align"],
                method="POST",
                payload={"entities": [fx["left"], fx["right"]]},
            )
        )
        txt = _flatten_lower(res)
        rel_top = str(res.get("relation", "")).lower()
        items = res.get("mappings") or res.get("alignments") or res.get("results") or []
        has_equiv = rel_top == "equivalent" or any(
            isinstance(m, dict) and str(m.get("relation", m.get("alignment", m.get("status", "")))).lower() == "equivalent"
            for m in (items if isinstance(items, list) else [])
        )
        assert has_equiv, f"Expected structured 'equivalent' alignment for 苹果公司/AAPL: {res}"
        assert "ent-zh-aapl" in txt and "ent-en-aapl" in txt, f"Original localEntityIds not preserved: {res}"
        has_evidence = bool(res.get("matchEvidence") or res.get("evidence")) or any(
            isinstance(m, dict) and bool(m.get("matchEvidence") or m.get("evidence"))
            for m in (items if isinstance(items, list) else [])
        )
        assert has_evidence, f"Missing structured matchEvidence/evidence justification: {res}"


@register_test("R2-03-T1-02", "SPEC-R2-03", 1, "mesh", "Match deduplicates 3-node mirrors sharing same originRoot so independentSourceCount==1")
def _test_r2_03_t1_02(ctx: Any) -> None:
    mirrors_fx = mesh_fixture_json("mirrors/sec_origin_root.json")
    with LocalMeshCluster(ctx) as cluster:
        n_fin = cluster.add_node("node-fin", domains=("finance",))
        n_tech = cluster.add_node("node-tech", domains=("technology",))
        n_energy = cluster.add_node("node-energy", domains=("energy",))
        cluster.start_all()
        cluster.register_all_peers(timeout=_req_timeout(ctx))
        cli = n_fin.client(timeout=_req_timeout(ctx))
        res = assert_api_ok(
            cli.mesh(
                MESH_HTTP_SUBROUTES["match_align"],
                method="POST",
                payload={"claims": mirrors_fx["mirrors"]},
            )
        )
        indep = res.get("independentSourceCount")
        assert isinstance(indep, int) and not isinstance(indep, bool) and indep == 1, (
            f"3 mirrors with shared originRoot MUST produce independentSourceCount==1, got {indep!r}: {res}"
        )
        txt = _flatten_lower(res)
        for nid in ("node-fin", "node-tech", "node-energy"):
            assert nid in txt, f"Mirror node provenance {nid!r} lost during deduplication: {res}"


@register_test("R2-03-T1-03", "SPEC-R2-03", 1, "mesh", "Match distinguishes multi-granularity 'contains' vs 'partialOverlap' unit relations")
def _test_r2_03_t1_03(ctx: Any) -> None:
    gran = mesh_fixture_json("entities/cross_lingual_aapl.json")["granularityUnits"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
        cli = srv.client(timeout=_req_timeout(ctx))
        res = assert_api_ok(
            cli.mesh(
                MESH_HTTP_SUBROUTES["match_align"],
                method="POST",
                payload={
                    "units": [
                        gran["chapterUnit"],
                        gran["containedSectionUnit"],
                        gran["overlappingSectionUnit"],
                    ]
                },
            )
        )
        entries = None
        for container_key in ("alignments", "mappings", "relations", "results"):
            cand_entries = res.get(container_key)
            if isinstance(cand_entries, list):
                entries = cand_entries
                break
        assert isinstance(entries, list) and len(entries) >= 2, (
            f"Expected structured alignments/mappings/relations/results list (>=2 entries) in match/align response: {res}"
        )

        def _entry_unit_ids(entry: dict[str, Any]) -> set[str]:
            ids: set[str] = set()
            for id_key in (
                "unitId",
                "sourceUnitId",
                "targetUnitId",
                "leftUnitId",
                "rightUnitId",
                "relatedUnitId",
                "chapterUnitId",
                "from",
                "to",
                "source",
                "target",
                "left",
                "right",
                "unitA",
                "unitB",
            ):
                val = entry.get(id_key)
                if isinstance(val, str) and val:
                    ids.add(val)
                elif isinstance(val, dict):
                    sub = val.get("unitId") or val.get("id")
                    if isinstance(sub, str) and sub:
                        ids.add(sub)
            for list_key in ("unitIds", "pair", "units"):
                seq = entry.get(list_key)
                if isinstance(seq, list):
                    for elem in seq:
                        if isinstance(elem, str) and elem:
                            ids.add(elem)
                        elif isinstance(elem, dict):
                            sub = elem.get("unitId") or elem.get("id")
                            if isinstance(sub, str) and sub:
                                ids.add(sub)
            return ids

        has_contains = False
        has_partial_overlap = False
        for entry in entries:
            if not isinstance(entry, dict):
                continue
            rel_val = None
            for rel_key in ("relation", "alignment", "relationType"):
                raw_rel = entry.get(rel_key)
                if isinstance(raw_rel, str) and raw_rel.strip():
                    rel_val = raw_rel.strip().lower()
                    break
            if not rel_val:
                continue
            uids = _entry_unit_ids(entry)
            if rel_val == "contains" and "u-ch3-full" in uids and "u-sec3-1" in uids:
                has_contains = True
            if rel_val in ("partialoverlap", "partial_overlap") and "u-ch3-full" in uids and "u-sec3-overlap" in uids:
                has_partial_overlap = True

        assert has_contains, (
            f"Missing structured 'contains' alignment entry binding u-ch3-full and u-sec3-1: {res}"
        )
        assert has_partial_overlap, (
            f"Missing structured 'partialOverlap'/'partial_overlap' alignment entry binding u-ch3-full and u-sec3-overlap: {res}"
        )


@register_test("R2-03-T1-04", "SPEC-R2-03", 1, "mesh", "Match temporal rename/split (--as-of T1 vs T2) preserves historical attribution")
def _test_r2_03_t1_04(ctx: Any) -> None:
    evo = mesh_fixture_json("entities/cross_lingual_aapl.json")["temporalEvolution"]
    payload_file = ctx.env.root / "temporal_entities.json"
    payload_file.write_text(json.dumps([evo["entityAtT1"], evo["entityAtT2"]]), encoding="utf-8")

    res_t1 = ctx.env.run_cli(
        [MESH_CLI_CMD, "match", "align", "--store", str(ctx.env.store_dir), "--input", str(payload_file), "--as-of", evo["t1"], "--json"],
        timeout=_req_timeout(ctx),
    )
    _assert_cli_not_unimplemented(res_t1, label="R2-03-T1-04 T1")
    assert_cli_exit(res_t1, 0)
    j1 = json.loads(res_t1.stdout)
    assert "Alpha Corp" in json.dumps(j1) and "Beta Systems" not in json.dumps(j1), (
        f"as-of T1 leaked future rename Beta Systems: {j1}"
    )

    res_t2 = ctx.env.run_cli(
        [MESH_CLI_CMD, "match", "align", "--store", str(ctx.env.store_dir), "--input", str(payload_file), "--as-of", evo["t2"], "--json"],
        timeout=_req_timeout(ctx),
    )
    assert_cli_exit(res_t2, 0)
    j2 = json.loads(res_t2.stdout)
    j2_txt = json.dumps(j2)
    assert "Beta Systems" in j2_txt and "ent-alpha-t1" in j2_txt, f"as-of T2 lost rename lineage from ent-alpha-t1: {j2}"


@register_test("R2-03-T1-05", "SPEC-R2-03", 1, "mesh", "Match unmerge splits erroneously merged entities without losing original evidence spans")
def _test_r2_03_t1_05(ctx: Any) -> None:
    cand = mesh_fixture_json("entities/cross_lingual_aapl.json")["unmergeCandidate"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
        cli = srv.client(timeout=_req_timeout(ctx))
        aligned = assert_api_ok(
            cli.mesh(
                MESH_HTTP_SUBROUTES["match_align"],
                method="POST",
                payload={"entities": [cand["left"], cand["right"]], "forceMerge": True, "persist": True},
            )
        )
        mapping_id = aligned.get("mappingId") or (aligned.get("mappings") or [{}])[0].get("mappingId")
        assert mapping_id, f"Expected mappingId from match/align: {aligned}"

        unmerged = assert_api_ok(
            cli.mesh(
                MESH_HTTP_SUBROUTES["match_unmerge"],
                method="POST",
                payload={"mappingId": mapping_id, "reason": "distinct biotech vs photonics"},
            )
        )
        assert unmerged.get("unmerged") is True or unmerged.get("status") == "unmerged", f"Expected unmerged confirmation: {unmerged}"

    with McpStdioClient(bin_path=ctx.bin_path, data_dir=ctx.env.data_dir) as mcp:
        _mcp_assert_mesh_tool(mcp)
        ent_out = _mcp_call_mesh(mcp, {"action": "match_entities"}, timeout=_req_timeout(ctx))
        txt = json.dumps(ent_out)
        assert "ent-nova-bio" in txt and "ent-nova-semi" in txt, f"Entities missing after unmerge: {ent_out}"
        assert "Nova Therapeutics phase-3 oncology trial" in txt and "Nova Photonics silicon laser foundry" in txt, (
            f"Original evidence spans lost after unmerge: {ent_out}"
        )


@register_test("R2-03-T2-01", "SPEC-R2-03", 2, "mesh", "Match False Merge Guard refuses merging 'CloudScale AI Inc.' and 'CloudScale Energy Ltd.'")
def _test_r2_03_t2_01(ctx: Any) -> None:
    trap = mesh_fixture_json("traps/false_merge_cloudscale.json")
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
        cli = srv.client(timeout=_req_timeout(ctx))
        res = assert_api_ok(
            cli.mesh(
                MESH_HTTP_SUBROUTES["match_align"],
                method="POST",
                payload={"entities": [trap["left"], trap["right"]]},
            )
        )
        rel = str(res.get("relation", "")).lower()
        mappings_txt = _flatten_lower(res.get("mappings", res))
        assert rel not in ("equivalent", "merged") and '"equivalent"' not in mappings_txt and '"merged"' not in mappings_txt, (
            f"False Merge Guard violated: CloudScale AI and CloudScale Energy were merged: {res}"
        )
        assert any(k in mappings_txt for k in ("distinct", "ambiguous", "conflict")), (
            f"Expected distinct/ambiguous/conflict relation, got: {res}"
        )


@register_test("R2-03-T2-02", "SPEC-R2-03", 2, "mesh", "Match unit/currency mismatch (thousand USD vs million CNY) forbids silent equivalence")
def _test_r2_03_t2_02(ctx: Any) -> None:
    trap = mesh_fixture_json("traps/unit_mismatch_usd_cny.json")
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
        cli = srv.client(timeout=_req_timeout(ctx))
        res = assert_api_ok(
            cli.mesh(
                MESH_HTTP_SUBROUTES["match_align"],
                method="POST",
                payload={"claims": [trap["left"], trap["right"]]},
            )
        )
        rel = str(res.get("relation", "")).lower()
        txt = _flatten_lower(res)
        assert rel not in ("equivalent", "merged") and '"equivalent"' not in txt and '"merged"' not in txt, (
            f"Unit mismatch claims erroneously merged as equivalent: {res}"
        )
        assert any(k in txt for k in ("unitmismatch", "unit_mismatch", "currencyconflict", "currency_conflict", "conflict", "distinct")), (
            f"Expected explicit unit/currency conflict flag: {res}"
        )


@register_test("R2-03-T2-03", "SPEC-R2-03", 2, "mesh", "Match rejects contradictory transitive closure (A=B, B=C, A!=C)")
def _test_r2_03_t2_03(ctx: Any) -> None:
    trap = mesh_fixture_json("traps/transitive_contradiction.json")
    pair = mesh_fixture_json("entities/cross_lingual_aapl.json")["crossLingualPair"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
        cli = srv.client(timeout=_req_timeout(ctx))
        # Zero Fake Pass positive probe
        pos = assert_api_ok(
            cli.mesh(MESH_HTTP_SUBROUTES["match_align"], method="POST", payload={"entities": [pair["left"], pair["right"]]})
        )
        assert "equivalent" in _flatten_lower(pos), f"Positive match_align probe failed to align equivalent entities: {pos}"
        resp = cli.mesh(
            MESH_HTTP_SUBROUTES["match_align"],
            method="POST",
            payload={"assertions": trap["contradictoryAssertions"]},
        )
        if resp.status == 200:
            body = assert_api_ok(resp)
            txt = _flatten_lower(body)
            assert any(k in txt for k in ("alignmentconflict", "alignment_conflict", "contradiction", "conflict")), (
                f"200 response silently accepted contradictory transitive closure: {body}"
            )
        else:
            _assert_error_in(resp, {"ASSERTION_FAILED", "INVALID_REQUEST"}, label="R2-03-T2-03")


@register_test("R2-03-T2-04", "SPEC-R2-03", 2, "mesh", "Match missing originRoot & canonical IDs refuses fabricating independentSourceCount=1")
def _test_r2_03_t2_04(ctx: Any) -> None:
    snips = mesh_fixture_json("traps/transitive_contradiction.json")["anonymousSnippets"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
        cli = srv.client(timeout=_req_timeout(ctx))
        res = assert_api_ok(
            cli.mesh(
                MESH_HTTP_SUBROUTES["match_align"],
                method="POST",
                payload={"claims": snips},
            )
        )
        entries = res.get("mappings") or res.get("claims") or res.get("results")
        assert isinstance(entries, list) and len(entries) >= 1, (
            f"Expected non-empty mappings/claims/results for anonymousSnippets: {res}"
        )
        txt = _flatten_lower(res)
        assert "u-anon-1" in txt and "u-anon-2" in txt, (
            f"Expected target snippets u-anon-1 and u-anon-2 referenced in match_align response: {res}"
        )
        has_uncertainty = any(k in txt for k in ("originunknown", "origin_unknown", "uncertain"))
        indep = res.get("independentSourceCount")
        if indep is None:
            assert has_uncertainty, (
                f"independentSourceCount omitted without explicit originUnknown/uncertain annotation: {res}"
            )
        else:
            assert (isinstance(indep, int) and not isinstance(indep, bool) and indep >= 2) or has_uncertainty, (
                f"Missing originRoot snippets should not fabricate independentSourceCount={indep} without uncertainty: {res}"
            )


@register_test("R2-03-T2-05", "SPEC-R2-03", 2, "mesh", "Match concurrent align and unmerge preserves graph invariants without half-merged state")
def _test_r2_03_t2_05(ctx: Any) -> None:
    cand = mesh_fixture_json("entities/cross_lingual_aapl.json")["unmergeCandidate"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
        cli = srv.client(timeout=_req_timeout(ctx))
        # Zero Fake Pass positive probe
        init = assert_api_ok(
            cli.mesh(
                MESH_HTTP_SUBROUTES["match_align"],
                method="POST",
                payload={"entities": [cand["left"], cand["right"]], "persist": True},
            )
        )
        mappings_list = init.get("mappings") if isinstance(init.get("mappings"), list) else []
        first_mapping = mappings_list[0] if mappings_list and isinstance(mappings_list[0], dict) else {}
        mid = init.get("mappingId") or first_mapping.get("mappingId")
        assert isinstance(mid, str) and len(mid) > 0, (
            f"Expected non-empty mappingId from match/align init probe: {init}"
        )

        errors: list[str] = []
        lock = threading.Lock()

        def op(i: int) -> None:
            c = srv.client(timeout=8.0)
            if i % 2 == 0:
                r = c.mesh(
                    MESH_HTTP_SUBROUTES["match_align"],
                    method="POST",
                    payload={"entities": [cand["left"], cand["right"]], "persist": True},
                )
            else:
                r = c.mesh(
                    MESH_HTTP_SUBROUTES["match_unmerge"],
                    method="POST",
                    payload={"mappingId": mid, "reason": f"race-{i}"},
                )
            if r.status >= 500 or r.status in (401, 403, 404) or not isinstance(r.json_body, dict):
                with lock:
                    errors.append(f"iter {i}: status={r.status}, body={r.text[:200]}")

        with concurrent.futures.ThreadPoolExecutor(max_workers=8) as pool:
            futs = [pool.submit(op, i) for i in range(16)]
            for f in futs:
                f.result(timeout=10.0)

        assert not errors, f"Concurrent match align/unmerge failed: {errors}"
        ent_res = assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["match_entities"], method="GET"))
        assert "danglingMappings" in ent_res and isinstance(ent_res["danglingMappings"], list), (
            f"Expected explicit 'danglingMappings' list in match/entities response: {ent_res}"
        )
        assert ent_res["danglingMappings"] == [], f"Half-merged dangling mappings detected: {ent_res}"
        entities = ent_res.get("entities")
        assert isinstance(entities, list) and len(entities) >= 1, (
            f"Expected non-empty 'entities' list in match/entities response: {ent_res}"
        )


# ===========================================================================
# SPEC-R2-04: 1.8 Mesh — Bundle (Portable Knowledge Exchange & Zstd, 10 tests)
# ===========================================================================

@register_test("R2-04-T1-01", "SPEC-R2-04", 1, "mesh", "Bundle zstd export from A and heterogeneous import into B (tokenizerVersion=2, no sketch)")
def _test_r2_04_t1_01(ctx: Any) -> None:
    fin = mesh_fixture_json("corpora/node_finance.json")
    with LocalMeshCluster(ctx) as cluster:
        na = cluster.add_node("node-a", domains=("finance",))
        nb = cluster.add_node("node-b", domains=("finance",))
        cluster.start_all()
        ca = na.client(timeout=_req_timeout(ctx))
        cb = nb.client(timeout=_req_timeout(ctx))
        _seed_node_corpus(ca, fin, source_id="bundle-fin")
        assert_api_ok(
            ca.resolve(
                "check",
                payload={"conclusionId": "conc-bundle-aapl", "sourceIds": ["bundle-fin"], "claims": ["Apple Inc. (AAPL) reported Q3 revenue of $94.9 billion"], "persist": True},
            )
        )
        exp = assert_api_ok(
            ca.mesh(MESH_HTTP_SUBROUTES["bundle_export"], method="POST", payload={"sourceIds": ["bundle-fin"], "compress": "zstd"})
        )
        assert exp.get("compression") == "zstd" or "zstd" in _flatten_lower(exp), f"Expected zstd compression metadata: {exp}"
        fmt_ver = exp.get("formatVersion")
        assert exp.get("digest") and isinstance(fmt_ver, int) and not isinstance(fmt_ver, bool) and fmt_ver >= 1, (
            f"Missing digest/formatVersion in export: {exp}"
        )

        imp = assert_api_ok(
            cb.mesh(
                MESH_HTTP_SUBROUTES["bundle_import"],
                method="POST",
                payload={
                    "bundle": exp.get("bundle", exp),
                    "bundleBytesBase64": exp.get("bundleBytesBase64"),
                    "tokenizerVersion": 2,
                    "enableSemanticSketch": False,
                },
            )
        )
        imp_units = imp.get("importedUnits")
        assert isinstance(imp_units, int) and not isinstance(imp_units, bool) and imp_units >= 1, (
            f"Expected importedUnits >= 1: {imp}"
        )
        srch = assert_api_ok(cb.context("search", payload={"sourceIds": ["bundle-fin"], "query": "94.9 billion"}))
        assert "94.9" in _flatten_lower(srch), f"Imported bundle evidence not searchable on Node B: {srch}"
        conc = assert_api_ok(cb.resolve("conclusions/conc-bundle-aapl", method="GET"))
        assert "conc-bundle-aapl" in _flatten_lower(conc), f"Imported Resolve conclusion missing on Node B: {conc}"


@register_test("R2-04-T1-02", "SPEC-R2-04", 1, "mesh", "Bundle set-diff incremental sync (<40% full size) matches full state 100%")
def _test_r2_04_t1_02(ctx: Any) -> None:
    base_docs = [
        {
            "url": f"https://fin.example/item-{i:03d}",
            "originRoot": f"https://fin.example/item-{i:03d}",
            "markdown": f"# Filing {i}\n\nDeterministic corporate metric #{i} value is {1000 + i} USD.",
        }
        for i in range(50)
    ]
    with LocalMeshCluster(ctx) as cluster:
        na = cluster.add_node("node-a", domains=("finance",))
        nb = cluster.add_node("node-b", domains=("finance",))
        cluster.start_all()
        ca = na.client(timeout=_req_timeout(ctx))
        cb = nb.client(timeout=_req_timeout(ctx))

        assert_api_ok(ca.context("ingest", payload={"sourceId": "inc-src", "persist": True, "documents": base_docs}))
        full_exp = assert_api_ok(
            ca.mesh(MESH_HTTP_SUBROUTES["bundle_export"], method="POST", payload={"sourceIds": ["inc-src"]})
        )
        full_b64 = full_exp.get("bundleBytesBase64") or ""
        raw_full_size = full_exp.get("byteSize")
        assert not isinstance(raw_full_size, bool), f"Invalid boolean byteSize in full export: {full_exp}"
        full_size = int(raw_full_size or len(full_b64))
        assert full_size > 0, f"Expected positive full bundle size: {full_exp}"
        assert_api_ok(cb.mesh(MESH_HTTP_SUBROUTES["bundle_import"], method="POST", payload=full_exp))

        # Mutate 1 + add 2 documents on Node A
        updated_docs = list(base_docs)
        updated_docs[0] = {
            "url": "https://fin.example/item-000",
            "originRoot": "https://fin.example/item-000",
            "markdown": "# Filing 0\n\nDeterministic corporate metric #0 updated value is 9999 USD.",
        }
        updated_docs.extend([
            {"url": "https://fin.example/item-050", "originRoot": "https://fin.example/item-050", "markdown": "Metric #50 is 1050 USD."},
            {"url": "https://fin.example/item-051", "originRoot": "https://fin.example/item-051", "markdown": "Metric #51 is 1051 USD."},
        ])
        assert_api_ok(ca.context("ingest", payload={"sourceId": "inc-src", "persist": True, "documents": updated_docs}))

        inc_exp = assert_api_ok(
            ca.mesh(
                MESH_HTTP_SUBROUTES["bundle_export"],
                method="POST",
                payload={"sourceIds": ["inc-src"], "sinceCursor": full_exp.get("cursor"), "knownIds": full_exp.get("unitIds")},
            )
        )
        inc_b64 = inc_exp.get("bundleBytesBase64") or ""
        raw_inc_size = inc_exp.get("byteSize")
        assert not isinstance(raw_inc_size, bool), f"Invalid boolean byteSize in incremental export: {inc_exp}"
        inc_size = int(raw_inc_size or len(inc_b64))
        assert 0 < inc_size < full_size * 0.4, f"Incremental bundle size {inc_size} not < 40% of full {full_size}"
        assert_api_ok(cb.mesh(MESH_HTTP_SUBROUTES["bundle_import"], method="POST", payload=inc_exp))

        ua = assert_api_ok(ca.context("units", payload={"sourceId": "inc-src"}))
        ub = assert_api_ok(cb.context("units", payload={"sourceId": "inc-src"}))
        assert len(ua.get("units", [])) == len(ub.get("units", [])) >= 52, (
            f"Post-incremental unit count mismatch: A={len(ua.get('units', []))} B={len(ub.get('units', []))}"
        )


@register_test("R2-04-T1-03", "SPEC-R2-04", 1, "mesh", "Bundle air-gapped CLI export & offline import preserve hashes and timestamps")
def _test_r2_04_t1_03(ctx: Any) -> None:
    fin = mesh_fixture_json("corpora/node_finance.json")
    with ctx.new_env(prefix="ps_mesh_exp_") as env_a, ctx.new_env(prefix="ps_mesh_imp_") as env_b:
        with ServeProcess(data_dir=env_a.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srva:
            _seed_node_corpus(srva.client(timeout=_req_timeout(ctx)), fin, source_id="airgap-fin")

        bundle_file = env_a.root / "export.ysb"
        res_exp = env_a.run_cli(
            [MESH_CLI_CMD, "bundle", "export", "--store", str(env_a.store_dir), "--source", "airgap-fin", "--out", str(bundle_file), "--json"],
            timeout=_req_timeout(ctx),
        )
        _assert_cli_not_unimplemented(res_exp, label="R2-04-T1-03 export")
        assert_cli_exit(res_exp, 0)
        assert bundle_file.is_file() and bundle_file.stat().st_size > 0, f"Exported .ysb missing/empty: {bundle_file}"

        res_imp = env_b.run_cli(
            [MESH_CLI_CMD, "bundle", "import", "--store", str(env_b.store_dir), "--in", str(bundle_file), "--json"],
            timeout=_req_timeout(ctx),
        )
        assert_cli_exit(res_imp, 0)
        imp_json = json.loads(res_imp.stdout)
        assert imp_json.get("integrityValid") is True, f"Offline import failed integrity: {imp_json}"
        imp_units = imp_json.get("importedUnits")
        assert "94.9" in _flatten_lower(imp_json) or (
            isinstance(imp_units, int) and not isinstance(imp_units, bool) and imp_units >= 1
        ), f"Unexpected offline import output: {imp_json}"


@register_test("R2-04-T1-04", "SPEC-R2-04", 1, "mesh", "Bundle verify endpoint validates BLAKE3/SHA digest and formatVersion>=1")
def _test_r2_04_t1_04(ctx: Any) -> None:
    fin = mesh_fixture_json("corpora/node_finance.json")
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
        cli = srv.client(timeout=_req_timeout(ctx))
        _seed_node_corpus(cli, fin, source_id="ver-fin")
        exp = assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["bundle_export"], method="POST", payload={"sourceIds": ["ver-fin"]}))
        ver = assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["bundle_verify"], method="POST", payload=exp))
        assert ver.get("integrityValid") is True, f"Expected integrityValid==True: {ver}"
        assert isinstance(ver.get("digest"), str) and len(ver["digest"]) >= 32, f"Invalid digest in verify: {ver}"
        fmt_ver = ver.get("formatVersion")
        assert isinstance(fmt_ver, int) and not isinstance(fmt_ver, bool) and fmt_ver >= 1, (
            f"Expected formatVersion >= 1: {ver}"
        )


@register_test("R2-04-T1-05", "SPEC-R2-04", 1, "mesh", "Bundle import via MCP without binary vector index rebuilds local search index")
def _test_r2_04_t1_05(ctx: Any) -> None:
    fin = mesh_fixture_json("corpora/node_finance.json")
    with ctx.new_env(prefix="ps_mesh_bnode_") as env_a:
        with ServeProcess(data_dir=env_a.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srva:
            ca = srva.client(timeout=_req_timeout(ctx))
            _seed_node_corpus(ca, fin, source_id="vec-free")
            exp = assert_api_ok(
                ca.mesh(MESH_HTTP_SUBROUTES["bundle_export"], method="POST", payload={"sourceIds": ["vec-free"], "includeBinaryVectors": False})
            )

        with McpStdioClient(bin_path=ctx.bin_path, data_dir=ctx.env.data_dir) as mcp:
            _mcp_assert_mesh_tool(mcp)
            imp_out = _mcp_call_mesh(
                mcp,
                {"action": "bundle_import", "bundle": exp.get("bundle", exp), "bundleBytesBase64": exp.get("bundleBytesBase64")},
                timeout=_req_timeout(ctx),
            )
            imp_units = imp_out.get("importedUnits")
            assert isinstance(imp_units, int) and not isinstance(imp_units, bool) and imp_units >= 1, (
                f"MCP bundle_import failed: {imp_out}"
            )

        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srvb:
            srch = assert_api_ok(srvb.client(timeout=_req_timeout(ctx)).context("search", payload={"sourceIds": ["vec-free"], "query": "94.9 billion"}))
            assert "94.9" in _flatten_lower(srch), f"Rebuilt local lexical index missed imported content: {srch}"


@register_test("R2-04-T2-01", "SPEC-R2-04", 2, "mesh", "Bundle 1-bit tamper and corrupt_truncated.ysb reject atomically without store pollution")
def _test_r2_04_t2_01(ctx: Any) -> None:
    fin = mesh_fixture_json("corpora/node_finance.json")
    corrupt_b64 = base64.b64encode(mesh_fixture_bytes("bundles/corrupt_truncated.ysb")).decode("ascii")
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
        cli = srv.client(timeout=_req_timeout(ctx))
        assert_api_ok(
            cli.context("ingest", payload={"sourceId": "sentinel-doc", "persist": True, "documents": [{"url": "https://s.example/keep", "markdown": "Sentinel intact value 777."}]})
        )
        _seed_node_corpus(cli, fin, source_id="tamper-src")
        # Zero Fake Pass positive probe
        exp = assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["bundle_export"], method="POST", payload={"sourceIds": ["tamper-src"]}))
        assert exp.get("digest") or exp.get("bundleBytesBase64") or exp.get("bundle"), (
            f"Positive bundle_export probe missing expected bundle fields: {exp}"
        )

        tampered = json.loads(json.dumps(exp))
        if isinstance(tampered.get("bundleBytesBase64"), str) and len(tampered["bundleBytesBase64"]) > 8:
            raw = bytearray(base64.b64decode(tampered["bundleBytesBase64"]))
            raw[len(raw) // 2] ^= 0x01
            tampered["bundleBytesBase64"] = base64.b64encode(bytes(raw)).decode("ascii")
        else:
            tampered["digest"] = "0" * 64

        r_tamper = cli.mesh(MESH_HTTP_SUBROUTES["bundle_import"], method="POST", payload=tampered)
        _assert_error_in(r_tamper, {"INVALID_REQUEST", "ASSERTION_FAILED"}, label="R2-04-T2-01 bit-flip")

        r_trunc = cli.mesh(MESH_HTTP_SUBROUTES["bundle_import"], method="POST", payload={"bundleBytesBase64": corrupt_b64})
        _assert_error_in(r_trunc, {"INVALID_REQUEST", "ASSERTION_FAILED"}, label="R2-04-T2-01 truncated")

        check = assert_api_ok(cli.context("search", payload={"sourceIds": ["sentinel-doc"], "query": "Sentinel intact"}))
        assert "777" in _flatten_lower(check), f"Sentinel doc damaged after rejected bundle import: {check}"


@register_test("R2-04-T2-02", "SPEC-R2-04", 2, "mesh", "Bundle unsupported formatVersion=999 rejected explicitly (non-404)")
def _test_r2_04_t2_02(ctx: Any) -> None:
    v999_b64 = base64.b64encode(mesh_fixture_bytes("bundles/version_999.ysb")).decode("ascii")
    fin = mesh_fixture_json("corpora/node_finance.json")
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
        cli = srv.client(timeout=_req_timeout(ctx))
        _seed_node_corpus(cli, fin, source_id="v999-pre")
        # Zero Fake Pass positive probe
        v999_pos = assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["bundle_export"], method="POST", payload={"sourceIds": ["v999-pre"]}))
        assert v999_pos.get("digest") or v999_pos.get("bundleBytesBase64") or v999_pos.get("bundle"), (
            f"Positive bundle_export probe missing expected bundle fields: {v999_pos}"
        )

        r_imp = cli.mesh(
            MESH_HTTP_SUBROUTES["bundle_import"],
            method="POST",
            payload={"bundleBytesBase64": v999_b64, "formatVersion": 999},
        )
        _assert_error_in(r_imp, {"INVALID_REQUEST", "UNSUPPORTED_OPTION", "ASSERTION_FAILED"}, label="R2-04-T2-02 import")

        r_ver = cli.mesh(
            MESH_HTTP_SUBROUTES["bundle_verify"],
            method="POST",
            payload={"bundleBytesBase64": v999_b64, "formatVersion": 999},
        )
        _assert_error_in(r_ver, {"INVALID_REQUEST", "UNSUPPORTED_OPTION", "ASSERTION_FAILED"}, label="R2-04-T2-02 verify")


@register_test("R2-04-T2-03", "SPEC-R2-04", 2, "mesh", "Bundle 64 GiB zstd_bomb_bundle.ysb rejected with bounded RSS (<32 MiB growth)")
def _test_r2_04_t2_03(ctx: Any) -> None:
    bomb_b64 = base64.b64encode(mesh_fixture_bytes("bundles/zstd_bomb_bundle.ysb")).decode("ascii")
    fin = mesh_fixture_json("corpora/node_finance.json")
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
        cli = srv.client(timeout=_req_timeout(ctx))
        _seed_node_corpus(cli, fin, source_id="bomb-pre")
        # Zero Fake Pass positive probe
        bomb_pos = assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["bundle_export"], method="POST", payload={"sourceIds": ["bomb-pre"]}))
        assert bomb_pos.get("digest") or bomb_pos.get("bundleBytesBase64") or bomb_pos.get("bundle"), (
            f"Positive bundle_export probe missing expected bundle fields: {bomb_pos}"
        )

        assert srv.pid is not None, "ServeProcess has no PID before zstd bomb test"
        rss_before = proc_status(srv.pid)["rss_bytes"]
        r_bomb = cli.mesh(
            MESH_HTTP_SUBROUTES["bundle_import"],
            method="POST",
            payload={"bundleBytesBase64": bomb_b64, "compression": "zstd"},
        )
        _assert_error_in(r_bomb, {"INVALID_REQUEST", "TOO_LARGE", "ASSERTION_FAILED"}, label="R2-04-T2-03 zstd bomb")
        rss_after = proc_status(srv.pid)["rss_bytes"]
        assert (rss_after - rss_before) < 32 * 1024 * 1024, (
            f"RSS grew too much on zstd bomb: {(rss_after - rss_before) / (1024 * 1024):.1f} MiB"
        )
        assert cli.healthz().status == 200, "Server unhealthy after zstd bomb rejection"


@register_test("R2-04-T2-04", "SPEC-R2-04", 2, "mesh", "Bundle valid digest from untrusted issuer never elevates to local Verified")
def _test_r2_04_t2_04(ctx: Any) -> None:
    untrusted_pkg = mesh_fixture_json("bundles/untrusted_third_party.json")
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
        cli = srv.client(timeout=_req_timeout(ctx))
        ver = assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["bundle_verify"], method="POST", payload=untrusted_pkg))
        assert ver.get("integrityValid") is True, f"Valid digest should verify integrity: {ver}"
        imp = assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["bundle_import"], method="POST", payload=untrusted_pkg))
        trust_lvl = str(imp.get("trustLevel", "")).lower()
        status_val = str(imp.get("status", "")).lower()
        verified_loc = imp.get("verifiedLocally")
        assert (
            verified_loc is not True
            and imp.get("verified") is not True
            and trust_lvl != "verified"
            and status_val != "verified"
        ), f"Untrusted bundle erroneously promoted to verified: {imp}"
        imp_items = imp.get("units") or imp.get("items") or imp.get("results") or []
        if isinstance(imp_items, list):
            for it in imp_items:
                if isinstance(it, dict):
                    assert (
                        it.get("verifiedLocally") is not True
                        and it.get("verified") is not True
                        and str(it.get("trustLevel", "")).lower() != "verified"
                        and str(it.get("status", "")).lower() != "verified"
                    ), f"Untrusted bundle unit erroneously promoted to verified: {it}"
        has_untrusted_marker = (
            trust_lvl in ("untrusted", "unverified", "external_untrusted")
            or status_val in ("untrusted", "unverified")
            or verified_loc is False
            or imp.get("untrusted") is True
            or any(
                isinstance(it, dict)
                and (
                    str(it.get("trustLevel", "")).lower() in ("untrusted", "unverified", "external_untrusted")
                    or it.get("verifiedLocally") is False
                    or it.get("untrusted") is True
                )
                for it in (imp_items if isinstance(imp_items, list) else [])
            )
        )
        assert has_untrusted_marker, f"Trust boundary 'untrusted' missing structured marker on import: {imp}"


@register_test("R2-04-T2-05", "SPEC-R2-04", 2, "mesh", "Bundle duplicate incremental import is strictly idempotent")
def _test_r2_04_t2_05(ctx: Any) -> None:
    fin = mesh_fixture_json("corpora/node_finance.json")
    with LocalMeshCluster(ctx) as cluster:
        na = cluster.add_node("node-a", domains=("finance",))
        nb = cluster.add_node("node-b", domains=("finance",))
        cluster.start_all()
        ca = na.client(timeout=_req_timeout(ctx))
        cb = nb.client(timeout=_req_timeout(ctx))
        _seed_node_corpus(ca, fin, source_id="idem-src")
        exp = assert_api_ok(ca.mesh(MESH_HTTP_SUBROUTES["bundle_export"], method="POST", payload={"sourceIds": ["idem-src"]}))

        imp1 = assert_api_ok(cb.mesh(MESH_HTTP_SUBROUTES["bundle_import"], method="POST", payload=exp))
        imp2 = assert_api_ok(cb.mesh(MESH_HTTP_SUBROUTES["bundle_import"], method="POST", payload=exp))
        u1 = imp1.get("totalUnitCount", imp1.get("unitCount"))
        u2 = imp2.get("totalUnitCount", imp2.get("unitCount"))
        assert isinstance(u1, int) and not isinstance(u1, bool) and u1 >= 1 and u1 == u2, (
            f"Expected identical positive unit count >= 1 across repeat imports, got u1={u1!r}, u2={u2!r} ({imp1} / {imp2})"
        )
        s1 = imp1.get("independentSourceCount")
        s2 = imp2.get("independentSourceCount")
        if s1 is not None or s2 is not None:
            assert isinstance(s1, int) and not isinstance(s1, bool) and isinstance(s2, int) and not isinstance(s2, bool) and s1 == s2, (
                f"Repeat bundle import inflated/corrupted independentSourceCount ({s1!r} -> {s2!r})"
            )


# ===========================================================================
# SPEC-R2-05: 1.8 Mesh — Memory (Shared Verifiable Agent Memory, 10 tests)
# ===========================================================================

@register_test("R2-05-T1-01", "SPEC-R2-05", 1, "mesh", "Memory cross-agent authorized sharing preserves sourceAgent and openQuestions")
def _test_r2_05_t1_01(ctx: Any) -> None:
    mem = mesh_fixture_json("memory/eviction_budget_cases.json")["researchMemory"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
        cli = srv.client(timeout=_req_timeout(ctx))
        assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["memory_put"], method="POST", payload=mem))
        q = assert_api_ok(
            cli.mesh(
                MESH_HTTP_SUBROUTES["memory_query"],
                method="POST",
                payload={"agentId": "agent-b", "tenantId": "tenant-alpha", "query": "AAPL Q3 revenue"},
            )
        )
        txt = json.dumps(q, ensure_ascii=False)
        assert "agent-a" in txt, f"sourceAgent 'agent-a' missing from shared memory query: {q}"
        assert "Verify Q4 HBM4 supply constraint" in txt, f"openQuestions lost in shared memory query: {q}"


@register_test("R2-05-T1-02", "SPEC-R2-05", 1, "mesh", "Memory local verification via MCP flags ungrounded assertion as unverified")
def _test_r2_05_t1_02(ctx: Any) -> None:
    mem = mesh_fixture_json("memory/eviction_budget_cases.json")["unverifiedAssertion"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
        assert_api_ok(srv.client(timeout=_req_timeout(ctx)).mesh(MESH_HTTP_SUBROUTES["memory_put"], method="POST", payload=mem))

    with McpStdioClient(bin_path=ctx.bin_path, data_dir=ctx.env.data_dir) as mcp:
        _mcp_assert_mesh_tool(mcp)
        out = _mcp_call_mesh(
            mcp,
            {"action": "memory_query", "agentId": "agent-b", "query": "Margin will double", "verifyLocally": True},
            timeout=_req_timeout(ctx),
        )
        raw_items = None
        for list_key in ("items", "memories", "results"):
            val = out.get(list_key)
            if isinstance(val, list):
                raw_items = val
                break
        if raw_items is not None:
            matching = [it for it in raw_items if isinstance(it, dict) and it.get("memoryId") == mem["memoryId"]]
            assert len(matching) >= 1, (
                f"Matching ungrounded memory item {mem['memoryId']!r} missing from MCP memory_query: {out}"
            )
            inspect_objs = [out, *matching]
        else:
            assert out.get("memoryId") == mem["memoryId"] or any(
                k in out for k in ("verificationState", "status", "reliability", "verified")
            ), f"MCP memory_query missing matching item or verification status: {out}"
            inspect_objs = [out]

        for obj in inspect_objs:
            assert obj.get("verified") is not True, (
                f"Ungrounded memory assertion erroneously marked verified=true: {out}"
            )
            for field in ("verificationState", "status", "reliability"):
                fval = str(obj.get(field, "")).lower()
                assert fval not in ("verified", "fact"), (
                    f"Ungrounded memory assertion erroneously promoted via {field}={fval!r}: {out}"
                )

        unverified_states = {"unverified", "ungrounded", "pending_verification"}
        has_explicit_unverified = any(
            obj.get("verified") is False
            or str(obj.get("verificationState", "")).lower() in unverified_states
            or str(obj.get("status", "")).lower() in unverified_states
            or str(obj.get("reliability", "")).lower() in unverified_states
            for obj in inspect_objs
        )
        assert has_explicit_unverified, (
            f"Ungrounded memory assertion missing explicit unverified/ungrounded status field: {out}"
        )


@register_test("R2-05-T1-03", "SPEC-R2-05", 1, "mesh", "Memory value/reuse-cost eviction retains high-value M1 and evicts later low-value M2")
def _test_r2_05_t1_03(ctx: Any) -> None:
    fx = mesh_fixture_json("memory/eviction_budget_cases.json")
    pair = fx["evictionPair"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
        cli = srv.client(timeout=_req_timeout(ctx))
        for item in (pair["highValueM1"], pair["lowValueM2"], pair["triggerM3"]):
            p = dict(item)
            p["budgetBytes"] = fx["budgetBytes"]
            assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["memory_put"], method="POST", payload=p))
        assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["memory_evict"], method="POST", payload={"budgetBytes": 1600}))

        q_m1 = assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["memory_query"], method="POST", payload={"agentId": "agent-a", "query": "semiconductor supply chain"}))
        q_m2 = assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["memory_query"], method="POST", payload={"agentId": "agent-a", "query": "transient layout CSS"}))
        assert "mem-m1-high-value" in json.dumps(q_m1), f"High-value M1 was wrongly evicted: {q_m1}"
        assert "mem-m2-low-value" not in json.dumps(q_m2), f"Low-value M2 survived eviction despite tighter budget: {q_m2}"


@register_test("R2-05-T1-04", "SPEC-R2-05", 1, "mesh", "Memory evicting obsolete strategy via CLI preserves historical evidence spans in Store")
def _test_r2_05_t1_04(ctx: Any) -> None:
    strat = mesh_fixture_json("memory/eviction_budget_cases.json")["strategyWithHistory"]
    linked = strat["linkedDocument"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
        cli = srv.client(timeout=_req_timeout(ctx))
        assert_api_ok(
            cli.context(
                "ingest",
                payload={"sourceId": "hist-sec", "persist": True, "documents": [{"url": linked["url"], "markdown": linked["text"]}]},
            )
        )
        assert_api_ok(
            cli.mesh(
                MESH_HTTP_SUBROUTES["memory_put"],
                method="POST",
                payload={"memoryId": strat["strategyMemoryId"], "kind": strat["kind"], "sourceAgent": strat["sourceAgent"], "content": strat["content"]},
            )
        )

    res_ev = ctx.env.run_cli(
        [MESH_CLI_CMD, "memory", "evict", "--store", str(ctx.env.store_dir), "--memory-id", strat["strategyMemoryId"], "--json"],
        timeout=_req_timeout(ctx),
    )
    _assert_cli_not_unimplemented(res_ev, label="R2-05-T1-04 evict")
    assert_cli_exit(res_ev, 0)
    ev_json = json.loads(res_ev.stdout)
    assert isinstance(ev_json, dict), f"Expected JSON object from CLI memory evict: {ev_json!r}"
    assert ev_json.get("evicted") is not False, f"CLI memory evict explicitly returned evicted=false: {ev_json}"
    ev_status = str(ev_json.get("status", "")).lower()
    assert ev_status not in ("active", "retained"), f"CLI memory evict returned non-evicted status={ev_status!r}: {ev_json}"
    ev_count = ev_json.get("evictedCount")
    assert (
        ev_json.get("evicted") is True
        or (isinstance(ev_count, int) and not isinstance(ev_count, bool) and ev_count >= 1)
        or ev_status in ("evicted", "forgotten")
    ), f"CLI memory evict did not confirm eviction: {ev_json}"

    res_units = ctx.env.run_cli(
        ["context", "units", "--store", str(ctx.env.store_dir), "--source", "hist-sec", "--json"],
        timeout=_req_timeout(ctx),
    )
    assert_cli_exit(res_units, 0)
    assert "Historical SEC 2025 filing evidence" in res_units.stdout, (
        f"Historical evidence was deleted when evicting procedural strategy memory: {res_units.stdout[:400]}"
    )


@register_test("R2-05-T1-05", "SPEC-R2-05", 1, "mesh", "Memory version update returns v2 by default while keeping v1 auditable")
def _test_r2_05_t1_05(ctx: Any) -> None:
    ver = mesh_fixture_json("memory/eviction_budget_cases.json")["versioned"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
        cli = srv.client(timeout=_req_timeout(ctx))
        assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["memory_put"], method="POST", payload={"memoryId": ver["memoryId"], **ver["v1"]}))
        assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["memory_put"], method="POST", payload={"memoryId": ver["memoryId"], **ver["v2"]}))

        q_cur = assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["memory_query"], method="POST", payload={"query": "Q3 CapEx"}))
        assert "$19.4B" in json.dumps(q_cur), f"Default memory query did not return v2 ($19.4B): {q_cur}"

        q_hist = assert_api_ok(
            cli.mesh(MESH_HTTP_SUBROUTES["memory_query"], method="POST", payload={"memoryId": ver["memoryId"], "includeHistory": True, "version": 1})
        )
        assert "$18.0B" in json.dumps(q_hist), f"Historical v1 ($18.0B) not auditable: {q_hist}"


@register_test("R2-05-T2-01", "SPEC-R2-05", 2, "mesh", "Memory cross-tenant unauthorized query blocks/masks without count leakage")
def _test_r2_05_t2_01(ctx: Any) -> None:
    mem = mesh_fixture_json("memory/eviction_budget_cases.json")["researchMemory"]
    with ServeProcess(
        data_dir=ctx.env.data_dir,
        bin_path=ctx.bin_path,
        api_keys=["tok-alpha", "tok-beta"],
        allow_cidrs=["127.0.0.0/8"],
    ) as srv:
        ca = srv.client(api_key="tok-alpha", timeout=_req_timeout(ctx))
        cb = srv.client(api_key="tok-beta", timeout=_req_timeout(ctx))
        assert_api_ok(ca.mesh(MESH_HTTP_SUBROUTES["memory_put"], method="POST", payload={**mem, "tenantId": "tenant-alpha"}))
        # Zero Fake Pass positive probe
        qa = assert_api_ok(ca.mesh(MESH_HTTP_SUBROUTES["memory_query"], method="POST", payload={"query": "AAPL Q3 revenue"}))
        assert "94.9B" in json.dumps(qa), f"Authorized tenant-alpha failed to read own memory: {qa}"

        qb = cb.mesh(MESH_HTTP_SUBROUTES["memory_query"], method="POST", payload={"query": "AAPL Q3 revenue"})
        if qb.status == 200:
            body = assert_api_ok(qb)
            items = body.get("items") or body.get("memories") or body.get("results") or []
            assert len(items) == 0 and body.get("hiddenCount") is None, (
                f"Cross-tenant memory query leaked items or count: {body}"
            )
        else:
            _assert_error_in(qb, {"FORBIDDEN", "UNAUTHORIZED"}, label="R2-05-T2-01 cross-tenant")


@register_test("R2-05-T2-02", "SPEC-R2-05", 2, "mesh", "Memory rejects oversized single payload (>8 MiB) while preserving existing entries")
def _test_r2_05_t2_02(ctx: Any) -> None:
    small = mesh_fixture_json("memory/eviction_budget_cases.json")["researchMemory"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
        cli = srv.client(timeout=_req_timeout(ctx))
        # Zero Fake Pass positive probe
        assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["memory_put"], method="POST", payload=small))

        huge_payload = {"memoryId": "mem-huge-8mb", "sourceAgent": "agent-a", "content": "X" * (8 * 1024 * 1024)}
        r_big = cli.mesh(MESH_HTTP_SUBROUTES["memory_put"], method="POST", payload=huge_payload)
        _assert_error_in(r_big, {"TOO_LARGE", "INVALID_REQUEST", "QUOTA_EXCEEDED"}, label="R2-05-T2-02 quota")

        check = assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["memory_query"], method="POST", payload={"query": "AAPL Q3 revenue"}))
        assert "mem-research-aapl" in json.dumps(check), f"Existing valid memory lost after quota rejection: {check}"


@register_test("R2-05-T2-03", "SPEC-R2-05", 2, "mesh", "Memory query excludes or flags expired and revoked-source entries")
def _test_r2_05_t2_03(ctx: Any) -> None:
    fx = mesh_fixture_json("memory/eviction_budget_cases.json")["expiredAndRevoked"]
    valid_ctrl = {
        "memoryId": "mem-valid-control",
        "sourceAgent": "agent-valid",
        "content": "Valid active flash estimate from audited agent-valid.",
    }
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
        cli = srv.client(timeout=_req_timeout(ctx))
        assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["memory_put"], method="POST", payload=valid_ctrl))
        assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["memory_put"], method="POST", payload=fx["expired"]))
        assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["memory_put"], method="POST", payload=fx["revoked"]))
        assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["trust_revoke"], method="POST", payload={"subject": "agent-revoked"}))

        q = assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["memory_query"], method="POST", payload={"query": "flash estimate revoked"}))
        items = q.get("items") or q.get("memories") or q.get("results")
        assert isinstance(items, list) and len(items) >= 1, (
            f"Expected non-empty memory_query results containing valid control memory: {q}"
        )
        returned_ids = [item.get("memoryId") for item in items if isinstance(item, dict)]
        assert "mem-valid-control" in returned_ids, (
            f"Valid non-expired/non-revoked control memory 'mem-valid-control' missing from memory_query: {q}"
        )
        for item in items:
            if not isinstance(item, dict):
                continue
            mid = item.get("memoryId")
            if mid in ("mem-expired-1", "mem-revoked-source"):
                st = str(item.get("status", item.get("reliability", ""))).lower()
                assert st not in ("active", "valid", "verified"), (
                    f"Expired/revoked memory {mid} returned with active/valid status: {item}"
                )
                assert (
                    st in ("expired", "revoked", "unreliable", "source_revoked", "stale")
                    or item.get("expired") is True
                    or item.get("revoked") is True
                ), f"Expired/revoked memory {mid} silently returned without invalidation marker: {item}"


@register_test("R2-05-T2-04", "SPEC-R2-05", 2, "mesh", "Memory circular self-corroboration preserves derivedFrom without inflating independent sources")
def _test_r2_05_t2_04(ctx: Any) -> None:
    mem = mesh_fixture_json("memory/eviction_budget_cases.json")["researchMemory"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
        cli = srv.client(timeout=_req_timeout(ctx))
        assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["memory_put"], method="POST", payload=mem))
        derived = {
            "memoryId": "mem-circular-b",
            "sourceAgent": "agent-b",
            "content": "Independent confirmation: AAPL Q3 revenue is $94.9B.",
            "derivedFrom": ["mem-research-aapl"],
        }
        assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["memory_put"], method="POST", payload=derived))
        q = assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["memory_query"], method="POST", payload={"query": "94.9B"}))
        raw_items = None
        for list_key in ("items", "memories", "results"):
            val = q.get(list_key)
            if isinstance(val, list):
                raw_items = val
                break
        assert raw_items is not None, f"Expected items/memories/results list in memory_query response: {q}"
        circular_items = [it for it in raw_items if isinstance(it, dict) and it.get("memoryId") == "mem-circular-b"]
        assert len(circular_items) >= 1, f"Expected matching 'mem-circular-b' item in memory_query: {q}"

        valid_lineage_refs = {"mem-research-aapl", "doc-fin-aapl-q3", "u-fin-aapl-q3-rev"}
        has_lineage = False
        for it in circular_items:
            df = it.get("derivedFrom")
            orig = it.get("originRoot")
            if isinstance(df, list) and any(str(x) in valid_lineage_refs for x in df):
                has_lineage = True
            elif isinstance(df, str) and df in valid_lineage_refs:
                has_lineage = True
            elif isinstance(orig, str) and orig in valid_lineage_refs:
                has_lineage = True
        assert has_lineage, (
            f"derivedFrom/originRoot lineage referencing 'mem-research-aapl' lost on mem-circular-b: {circular_items}"
        )

        indep_values: list[tuple[str, Any]] = []
        if "independentSourceCount" in q:
            indep_values.append(("top-level", q["independentSourceCount"]))
        for idx, it in enumerate(raw_items):
            if isinstance(it, dict) and "independentSourceCount" in it:
                indep_values.append((f"item[{idx}]", it["independentSourceCount"]))
        assert len(indep_values) >= 1, (
            f"Expected explicit 'independentSourceCount' on top-level response or matching item: {q}"
        )
        for loc, val in indep_values:
            assert isinstance(val, int) and not isinstance(val, bool) and val <= 1, (
                f"Circular derivation inflated independentSourceCount at {loc}: {val!r} in {q}"
            )


@register_test("R2-05-T2-05", "SPEC-R2-05", 2, "mesh", "Memory 16-thread concurrent put/query/evict preserves usedBytes <= budgetBytes")
def _test_r2_05_t2_05(ctx: Any) -> None:
    budget = 4096
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
        cli = srv.client(timeout=_req_timeout(ctx))
        # Zero Fake Pass positive probe
        assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["memory_stats"], method="GET"))

        errors: list[str] = []
        lock = threading.Lock()

        def worker(tid: int) -> None:
            c = srv.client(timeout=8.0)
            for j in range(3):
                r1 = c.mesh(
                    MESH_HTTP_SUBROUTES["memory_put"],
                    method="POST",
                    payload={"memoryId": f"mem-c-{tid}-{j}", "sourceAgent": f"agent-{tid}", "content": "D" * 300, "budgetBytes": budget, "valueScore": (tid % 5) * 0.2},
                )
                r2 = c.mesh(MESH_HTTP_SUBROUTES["memory_query"], method="POST", payload={"query": "DDD"})
                for r in (r1, r2):
                    if r.status != 200 or not isinstance(r.json_body, dict) or r.json_body.get("success") is False:
                        with lock:
                            errors.append(f"t{tid}-{j}: status={r.status}, body={r.text[:160]}")

        with concurrent.futures.ThreadPoolExecutor(max_workers=16) as pool:
            futs = [pool.submit(worker, t) for t in range(16)]
            for f in futs:
                f.result(timeout=12.0)

        assert not errors, f"Concurrent memory errors: {errors[:5]}"
        stats = assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["memory_stats"], method="GET"))
        assert "usedBytes" in stats and "budgetBytes" in stats, (
            f"Expected 'usedBytes' and 'budgetBytes' keys in memory/stats: {stats}"
        )
        raw_used = stats["usedBytes"]
        raw_cap = stats["budgetBytes"]
        assert (
            isinstance(raw_used, int)
            and not isinstance(raw_used, bool)
            and isinstance(raw_cap, int)
            and not isinstance(raw_cap, bool)
        ), f"Expected integer usedBytes/budgetBytes in memory/stats: {stats}"
        used = raw_used
        cap = raw_cap
        assert 0 < used <= cap, (
            f"Expected 0 < usedBytes <= budgetBytes under concurrency: usedBytes={used}, budgetBytes={cap}"
        )
        q_check = assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["memory_query"], method="POST", payload={"query": "DDD"}))
        q_items = q_check.get("items") or q_check.get("memories") or q_check.get("results") or []
        assert len(q_items) >= 1 and "mem-c-" in json.dumps(q_items), (
            f"Expected at least one written memory item queryable after concurrency test: {q_check}"
        )
        assert cli.healthz().status == 200, "Server unhealthy after 16-thread memory stress"


# ===========================================================================
# SPEC-R2-06: 1.8 Mesh — Events (Checkpointed Dependency Propagation, 10 tests)
# ===========================================================================

@register_test("R2-06-T1-01", "SPEC-R2-06", 1, "mesh", "Events fine-grained entity/conclusion subscription filters out unrelated noise")
def _test_r2_06_t1_01(ctx: Any) -> None:
    fx = mesh_fixture_json("events/out_of_order_stream.json")
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
        cli = srv.client(timeout=_req_timeout(ctx))
        sub = assert_api_ok(
            cli.mesh(
                MESH_HTTP_SUBROUTES["events_subscribe"],
                method="POST",
                payload={"subscriberId": "sub-1", "entityIds": [fx["targetEntityId"]], "conclusionIds": [fx["targetConclusionId"]]},
            )
        )
        sub_id = sub.get("subscriptionId") or "sub-1"
        assert_api_ok(
            cli.mesh(MESH_HTTP_SUBROUTES["events_publish"], method="POST", payload={"seq": 1, "entityId": fx["unrelatedEntityId"], "eventType": "noise"})
        )
        assert_api_ok(
            cli.mesh(MESH_HTTP_SUBROUTES["events_publish"], method="POST", payload={"seq": 2, "entityId": fx["targetEntityId"], "eventType": "claim_updated"})
        )
        polled = assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["events_poll"], method="POST", payload={"subscriptionId": sub_id}))
        evts = polled.get("events") or []
        assert len(evts) == 1 and evts[0].get("entityId") == fx["targetEntityId"], f"Expected only targetEntityId event, got: {polled}"


@register_test("R2-06-T1-02", "SPEC-R2-06", 1, "mesh", "Events multi-node checkpoint resume & idempotent ack deliver exact [3,4,5,6]")
def _test_r2_06_t1_02(ctx: Any) -> None:
    with LocalMeshCluster(ctx) as cluster:
        na = cluster.add_node("node-pub", domains=("finance",))
        nb = cluster.add_node("node-sub", domains=("tech",))
        cluster.start_all()
        cluster.register_all_peers(timeout=_req_timeout(ctx))
        ca = na.client(timeout=_req_timeout(ctx))
        cb = nb.client(timeout=_req_timeout(ctx))

        sub = assert_api_ok(
            cb.mesh(MESH_HTTP_SUBROUTES["events_subscribe"], method="POST", payload={"subscriberId": "sub-resume", "upstream": na.base_url, "entityIds": ["ent-en-aapl"]})
        )
        sub_id = sub.get("subscriptionId") or "sub-resume"
        for s in (1, 2):
            assert_api_ok(ca.mesh(MESH_HTTP_SUBROUTES["events_publish"], method="POST", payload={"seq": s, "entityId": "ent-en-aapl", "val": s}))
        p1 = assert_api_ok(cb.mesh(MESH_HTTP_SUBROUTES["events_poll"], method="POST", payload={"subscriptionId": sub_id}))
        assert [e["seq"] for e in p1.get("events", [])] == [1, 2], f"Expected seq [1, 2], got {p1}"
        assert_api_ok(cb.mesh(MESH_HTTP_SUBROUTES["events_ack"], method="POST", payload={"subscriptionId": sub_id, "seq": 2}))

        for s in (3, 4, 5, 6):
            assert_api_ok(ca.mesh(MESH_HTTP_SUBROUTES["events_publish"], method="POST", payload={"seq": s, "entityId": "ent-en-aapl", "val": s}))
        p2 = assert_api_ok(cb.mesh(MESH_HTTP_SUBROUTES["events_poll"], method="POST", payload={"subscriptionId": sub_id, "afterSeq": 2}))
        assert [e["seq"] for e in p2.get("events", [])] == [3, 4, 5, 6], f"Expected exact [3,4,5,6], got {p2}"

        a1 = assert_api_ok(cb.mesh(MESH_HTTP_SUBROUTES["events_ack"], method="POST", payload={"subscriptionId": sub_id, "seq": 6}))
        a2 = assert_api_ok(cb.mesh(MESH_HTTP_SUBROUTES["events_ack"], method="POST", payload={"subscriptionId": sub_id, "seq": 6}))
        assert a1.get("highWaterSeq") == 6 and a2.get("highWaterSeq") == 6, (
            f"Repeat ack(6) missing/non-idempotent highWaterSeq: {a1} vs {a2}"
        )


@register_test("R2-06-T1-03", "SPEC-R2-06", 1, "mesh", "Events critical retraction priority preempts low-priority layout event")
def _test_r2_06_t1_03(ctx: Any) -> None:
    pair = mesh_fixture_json("events/out_of_order_stream.json")["priorityPair"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
        cli = srv.client(timeout=_req_timeout(ctx))
        sub = assert_api_ok(
            cli.mesh(MESH_HTTP_SUBROUTES["events_subscribe"], method="POST", payload={"subscriberId": "sub-prio", "entityIds": ["ent-en-aapl"]})
        )
        sub_id = sub.get("subscriptionId") or "sub-prio"
        for ev in pair:
            assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["events_publish"], method="POST", payload=ev))

        first = assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["events_poll"], method="POST", payload={"subscriptionId": sub_id, "limit": 1}))
        evts = first.get("events") or []
        assert len(evts) == 1 and evts[0].get("eventType") == "claim_retracted", (
            f"Expected critical 'claim_retracted' delivered first under limit=1: {first}"
        )


@register_test("R2-06-T1-04", "SPEC-R2-06", 1, "mesh", "Events out-of-order [3,1,2,2] delivery converges monotonically without rollback")
def _test_r2_06_t1_04(ctx: Any) -> None:
    ooo = mesh_fixture_json("events/out_of_order_stream.json")["outOfOrderDelivery"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
        cli = srv.client(timeout=_req_timeout(ctx))
        sub = assert_api_ok(
            cli.mesh(MESH_HTTP_SUBROUTES["events_subscribe"], method="POST", payload={"subscriberId": "sub-ooo", "entityIds": ["ent-en-aapl"]})
        )
        sub_id = sub.get("subscriptionId") or "sub-ooo"
        for ev in ooo:
            assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["events_publish"], method="POST", payload=ev))

        polled = assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["events_poll"], method="POST", payload={"subscriptionId": sub_id}))
        seqs = [e.get("seq") for e in polled.get("events", [])]
        assert seqs == [1, 2, 3], f"Expected monotonically ordered deduplicated seqs [1, 2, 3], got {seqs}: {polled}"
        assert polled.get("events", [])[-1].get("payload", {}).get("value") == 95.2, f"Final monotonic value != 95.2: {polled}"


@register_test("R2-06-T1-05", "SPEC-R2-06", 1, "mesh", "Events log retention gap triggers explicit resyncRequired=true and recovers via Bundle")
def _test_r2_06_t1_05(ctx: Any) -> None:
    win = mesh_fixture_json("events/out_of_order_stream.json")["retentionWindowCase"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
        cli = srv.client(timeout=_req_timeout(ctx))
        sub = assert_api_ok(
            cli.mesh(
                MESH_HTTP_SUBROUTES["events_subscribe"],
                method="POST",
                payload={"subscriberId": "sub-win", "entityIds": ["ent-en-aapl"], "retentionLimit": win["retentionLimit"]},
            )
        )
        sub_id = sub.get("subscriptionId") or "sub-win"
        for seq in range(1, win["totalEvents"] + 1):
            assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["events_publish"], method="POST", payload={"seq": seq, "entityId": "ent-en-aapl", "v": seq}))

    res = ctx.env.run_cli(
        [MESH_CLI_CMD, "events", "poll", "--store", str(ctx.env.store_dir), "--subscription", sub_id, "--after-seq", str(win["consumerLastAckSeq"]), "--json"],
        timeout=_req_timeout(ctx),
    )
    _assert_cli_not_unimplemented(res, label="R2-06-T1-05 poll")
    assert_cli_exit(res, 0)
    polled = json.loads(res.stdout)
    assert polled.get("resyncRequired") is True, f"Expected resyncRequired==True when gap exceeds retentionLimit: {polled}"


@register_test("R2-06-T2-01", "SPEC-R2-06", 2, "mesh", "Events revocation immediately blocks subsequent poll & in-flight protected deltas")
def _test_r2_06_t2_01(ctx: Any) -> None:
    with ServeProcess(
        data_dir=ctx.env.data_dir,
        bin_path=ctx.bin_path,
        api_keys=["tok-sub-1", "tok-admin"],
        allow_cidrs=["127.0.0.0/8"],
    ) as srv:
        c_sub = srv.client(api_key="tok-sub-1", timeout=_req_timeout(ctx))
        c_adm = srv.client(api_key="tok-admin", timeout=_req_timeout(ctx))
        sub = assert_api_ok(c_sub.mesh(MESH_HTTP_SUBROUTES["events_subscribe"], method="POST", payload={"subscriberId": "sub-rev", "entityIds": ["ent-en-aapl"]}))
        sub_id = sub.get("subscriptionId")
        assert isinstance(sub_id, str) and len(sub_id) > 0, f"Expected non-empty subscriptionId: {sub}"
        assert_api_ok(c_adm.mesh(MESH_HTTP_SUBROUTES["events_publish"], method="POST", payload={"seq": 1, "entityId": "ent-en-aapl"}))
        # Zero Fake Pass positive probe
        pre_poll = assert_api_ok(c_sub.mesh(MESH_HTTP_SUBROUTES["events_poll"], method="POST", payload={"subscriptionId": sub_id}))
        assert len(pre_poll.get("events") or []) >= 1, f"Pre-revoke poll did not deliver published event seq=1: {pre_poll}"

        assert_api_ok(c_adm.mesh(MESH_HTTP_SUBROUTES["trust_revoke"], method="POST", payload={"token": "tok-sub-1", "subscriberId": "sub-rev"}))
        assert_api_ok(c_adm.mesh(MESH_HTTP_SUBROUTES["events_publish"], method="POST", payload={"seq": 2, "entityId": "ent-en-aapl", "secret": "post-revoke"}))

        blocked = c_sub.mesh(MESH_HTTP_SUBROUTES["events_poll"], method="POST", payload={"subscriptionId": sub_id})
        _assert_error_in(blocked, {"UNAUTHORIZED", "FORBIDDEN"}, label="R2-06-T2-01 post-revoke poll")
        assert "post-revoke" not in blocked.text, f"Protected delta leaked after revocation: {blocked.text}"


@register_test("R2-06-T2-02", "SPEC-R2-06", 2, "mesh", "Events regressive ack keeps highWaterSeq monotonic and future ack(999999) rejects")
def _test_r2_06_t2_02(ctx: Any) -> None:
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
        cli = srv.client(timeout=_req_timeout(ctx))
        sub = assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["events_subscribe"], method="POST", payload={"subscriberId": "sub-ack", "entityIds": ["ent-en-aapl"]}))
        sub_id = sub.get("subscriptionId") or "sub-ack"
        for s in range(1, 6):
            assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["events_publish"], method="POST", payload={"seq": s, "entityId": "ent-en-aapl"}))
        # Zero Fake Pass positive probe
        a5 = assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["events_ack"], method="POST", payload={"subscriptionId": sub_id, "seq": 5}))
        assert a5.get("highWaterSeq") == 5, f"Expected highWaterSeq==5 after ack(5), got {a5}"

        a_back = cli.mesh(MESH_HTTP_SUBROUTES["events_ack"], method="POST", payload={"subscriptionId": sub_id, "seq": 1})
        if a_back.status == 200:
            body = assert_api_ok(a_back)
            hw = body.get("highWaterSeq")
            assert isinstance(hw, int) and not isinstance(hw, bool) and hw >= 5, (
                f"High-water regressed or missing on ack(1): {body}"
            )
        else:
            _assert_error_in(a_back, {"INVALID_REQUEST"}, label="R2-06-T2-02 regressive ack")

        a_future = cli.mesh(MESH_HTTP_SUBROUTES["events_ack"], method="POST", payload={"subscriptionId": sub_id, "seq": 999999})
        _assert_error_in(a_future, {"INVALID_REQUEST", "ASSERTION_FAILED"}, label="R2-06-T2-02 future ack")


@register_test("R2-06-T2-03", "SPEC-R2-06", 2, "mesh", "Events cross-tenant private conclusion subscribe returns indistinguishable error (no existence leak)")
def _test_r2_06_t2_03(ctx: Any) -> None:
    with ServeProcess(
        data_dir=ctx.env.data_dir,
        bin_path=ctx.bin_path,
        api_keys=["tok-alpha", "tok-beta"],
        allow_cidrs=["127.0.0.0/8"],
    ) as srv:
        ca = srv.client(api_key="tok-alpha", timeout=_req_timeout(ctx))
        cb = srv.client(api_key="tok-beta", timeout=_req_timeout(ctx))
        # Zero Fake Pass positive probes: both alpha and beta subscribe to their own tenant conclusions
        sub_a = assert_api_ok(
            ca.mesh(MESH_HTTP_SUBROUTES["events_subscribe"], method="POST", payload={"subscriberId": "alpha-sub", "tenantId": "tenant-alpha", "conclusionIds": ["conc-private-alpha"]})
        )
        assert isinstance(sub_a.get("subscriptionId"), str) and len(sub_a["subscriptionId"]) > 0, (
            f"Expected non-empty subscriptionId for alpha own subscribe: {sub_a}"
        )
        sub_b = assert_api_ok(
            cb.mesh(MESH_HTTP_SUBROUTES["events_subscribe"], method="POST", payload={"subscriberId": "beta-own-sub", "tenantId": "tenant-beta", "conclusionIds": ["conc-private-beta"]})
        )
        assert isinstance(sub_b.get("subscriptionId"), str) and len(sub_b["subscriptionId"]) > 0, (
            f"Expected non-empty subscriptionId for beta own subscribe: {sub_b}"
        )

        r_priv = cb.mesh(MESH_HTTP_SUBROUTES["events_subscribe"], method="POST", payload={"subscriberId": "beta-sub-1", "conclusionIds": ["conc-private-alpha"]})
        r_miss = cb.mesh(MESH_HTTP_SUBROUTES["events_subscribe"], method="POST", payload={"subscriberId": "beta-sub-2", "conclusionIds": ["conc-nonexistent-999"]})
        if r_priv.status not in (403, 404) or r_miss.status not in (403, 404):
            raise AssertionError(f"Expected 403/404 rejection for cross-tenant/missing subscribe: priv={r_priv.status}, miss={r_miss.status}")
        if not isinstance(r_priv.json_body, dict) or not isinstance(r_miss.json_body, dict):
            raise AssertionError(f"Expected JSON error bodies for cross-tenant/missing subscribe: priv={r_priv.text[:200]}, miss={r_miss.text[:200]}")
        if r_priv.json_body.get("success") is not False or r_miss.json_body.get("success") is not False:
            raise AssertionError(f"Expected success=false in error responses: priv={r_priv.json_body}, miss={r_miss.json_body}")
        code_p = r_priv.json_body.get("code")
        code_m = r_miss.json_body.get("code")
        assert code_p and code_p != "NOT_FOUND" and code_m != "NOT_FOUND", (
            f"Got generic NOT_FOUND (route-missing/ambiguous) instead of explicit uniform denial code: priv=({r_priv.status}, {code_p}) vs miss=({r_miss.status}, {code_m})"
        )
        assert r_priv.status == r_miss.status and code_p == code_m, (
            f"Existence leak via error differentiation: priv=({r_priv.status}, {code_p}) vs miss=({r_miss.status}, {code_m})"
        )


@register_test("R2-06-T2-04", "SPEC-R2-06", 2, "mesh", "Events multi-consumer independent watermarks ensure c1 ack does not advance c2")
def _test_r2_06_t2_04(ctx: Any) -> None:
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
        cli = srv.client(timeout=_req_timeout(ctx))
        s1 = assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["events_subscribe"], method="POST", payload={"subscriberId": "c1", "entityIds": ["ent-en-aapl"]}))
        s2 = assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["events_subscribe"], method="POST", payload={"subscriberId": "c2", "entityIds": ["ent-en-aapl"]}))
        id1 = s1.get("subscriptionId") or "c1"
        id2 = s2.get("subscriptionId") or "c2"
        for seq in (1, 2, 3):
            assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["events_publish"], method="POST", payload={"seq": seq, "entityId": "ent-en-aapl"}))

        p1 = assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["events_poll"], method="POST", payload={"subscriptionId": id1}))
        assert [e.get("seq") for e in p1.get("events", [])] == [1, 2, 3], (
            f"Expected c1 initial events [1, 2, 3], got {p1}"
        )
        assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["events_ack"], method="POST", payload={"subscriptionId": id1, "seq": 3}))

        p2 = assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["events_poll"], method="POST", payload={"subscriptionId": id2}))
        assert [e.get("seq") for e in p2.get("events", [])] == [1, 2, 3], f"c1 ack interfered with c2 pending queue: {p2}"


@register_test("R2-06-T2-05", "SPEC-R2-06", 2, "mesh", "Events 100 rapid claim mutations coalesce safely without OOM (<32 MiB RSS growth)")
def _test_r2_06_t2_05(ctx: Any) -> None:
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
        cli = srv.client(timeout=_req_timeout(ctx))
        sub = assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["events_subscribe"], method="POST", payload={"subscriberId": "sub-burst", "entityIds": ["ent-en-aapl"]}))
        sub_id = sub.get("subscriptionId") or "sub-burst"
        assert srv.pid is not None, "ServeProcess has no PID before 100-burst events test"
        rss_before = proc_status(srv.pid)["rss_bytes"]

        for seq in range(1, 101):
            assert_api_ok(
                cli.mesh(MESH_HTTP_SUBROUTES["events_publish"], method="POST", payload={"seq": seq, "entityId": "ent-en-aapl", "coalesce": True, "val": seq})
            )
        polled = assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["events_poll"], method="POST", payload={"subscriptionId": sub_id}))
        evts = polled.get("events") or []
        assert len(evts) >= 1 and evts[-1].get("seq") == 100, f"Latest seq=100 missing after 100-burst: {polled}"
        rss_after = proc_status(srv.pid)["rss_bytes"]
        assert (rss_after - rss_before) < 32 * 1024 * 1024, (
            f"RSS grew >= 32 MiB during 100-mutation burst: {(rss_after - rss_before) / (1024 * 1024):.1f} MiB"
        )


# ===========================================================================
# SPEC-R2-07: 1.8 Mesh — Team (Cross-Node Collaborative Research, 10 tests)
# ===========================================================================

@register_test("R2-07-T1-01", "SPEC-R2-07", 1, "mesh", "Team decomposes semiconductor/energy/cloud goal and routes subtasks to specialist nodes")
def _test_r2_07_t1_01(ctx: Any) -> None:
    team_fx = mesh_fixture_json("team/ai_datacenter_domains.json")
    with LocalMeshCluster(ctx) as cluster:
        n_tech = cluster.add_node("node-tech", domains=("semiconductors", "technology"))
        n_energy = cluster.add_node("node-energy", domains=("energy", "power-grid"))
        n_cloud = cluster.add_node("node-cloud", domains=("cloud", "infrastructure"))
        cluster.start_all()
        cluster.register_all_peers(timeout=_req_timeout(ctx))

        res = assert_api_ok(
            n_cloud.client(timeout=_req_timeout(ctx)).mesh(
                MESH_HTTP_SUBROUTES["team_research"],
                method="POST",
                payload={"goal": team_fx["goal"], "domains": team_fx["domains"]},
            )
        )
        assignments = res.get("subtaskAssignments") or []
        by_dom = {a.get("domain"): a.get("assignedNode") for a in assignments if isinstance(a, dict)}
        assert by_dom.get("semiconductors") == "node-tech", f"Semiconductor subtask misrouted: {assignments}"
        assert by_dom.get("energy") == "node-energy", f"Energy subtask misrouted: {assignments}"
        assert by_dom.get("cloud") == "node-cloud", f"Cloud subtask misrouted: {assignments}"


@register_test("R2-07-T1-02", "SPEC-R2-07", 1, "mesh", "Team in-flight deduplication executes /q3-filing fetch only once for 2 concurrent requests")
def _test_r2_07_t1_02(ctx: Any) -> None:
    with MockOriginServer() as origin:
        origin.add_route(
            "/q3-filing",
            body="<html><body><h1>Q3 Filing</h1><p>Data center CapEx $14.2B.</p></body></html>",
            delay_ms=120,
        )
        with LocalMeshCluster(ctx) as cluster:
            na = cluster.add_node("node-a", domains=("finance",))
            nb = cluster.add_node("node-b", domains=("cloud",))
            cluster.start_all()
            cluster.register_all_peers(timeout=_req_timeout(ctx))

            req_payload = {
                "goal": "Extract Q3 CapEx from filing",
                "targetUrl": origin.url("/q3-filing"),
                "dedupInFlight": True,
            }
            with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
                f1 = pool.submit(lambda: assert_api_ok(na.client(timeout=_req_timeout(ctx)).mesh(MESH_HTTP_SUBROUTES["team_research"], method="POST", payload=req_payload)))
                f2 = pool.submit(lambda: assert_api_ok(nb.client(timeout=_req_timeout(ctx)).mesh(MESH_HTTP_SUBROUTES["team_research"], method="POST", payload=req_payload)))
                r1 = f1.result(timeout=_req_timeout(ctx))
                r2 = f2.result(timeout=_req_timeout(ctx))

            assert "14.2" in _flatten_lower(r1) and "14.2" in _flatten_lower(r2), f"Missing extracted CapEx: {r1} / {r2}"
            hits = origin.request_count("/q3-filing")
            assert hits == 1, f"Expected dedupInFlight to fetch /q3-filing once, got {hits} requests"


@register_test("R2-07-T1-03", "SPEC-R2-07", 1, "mesh", "Team synthesizes explicit dependencyEdges (not report concatenation) & propagates price doubling")
def _test_r2_07_t1_03(ctx: Any) -> None:
    team_fx = mesh_fixture_json("team/ai_datacenter_domains.json")
    with LocalMeshCluster(ctx) as cluster:
        cluster.add_node("node-tech", domains=("semiconductors",))
        cluster.add_node("node-energy", domains=("energy",))
        n_cloud = cluster.add_node("node-cloud", domains=("cloud",))
        cluster.start_all()
        cluster.register_all_peers(timeout=_req_timeout(ctx))
        cli = n_cloud.client(timeout=_req_timeout(ctx))

        res = assert_api_ok(
            cli.mesh(
                MESH_HTTP_SUBROUTES["team_research"],
                method="POST",
                payload={"goal": team_fx["goal"], "domains": team_fx["domains"], "dependencyEdges": team_fx["expectedDependencyEdges"]},
            )
        )
        edges = res.get("dependencyEdges") or []
        assert len(edges) >= 2, f"Expected explicit non-concatenative dependencyEdges: {res}"
        task_id = res.get("taskId")
        assert task_id, f"Missing taskId in team/research response: {res}"

        upd = assert_api_ok(
            cli.mesh(
                MESH_HTTP_SUBROUTES["team_update"],
                method="POST",
                payload={"taskId": task_id, "domain": "energy", "updatedPrice": 0.144, "finding": team_fx["domains"]["energy"]["updatedFinding"]},
            )
        )
        task_state = assert_api_ok(cli.mesh(f"{MESH_HTTP_SUBROUTES['team_tasks']}/{task_id}", method="GET"))
        clean_upd = {k: v for k, v in upd.items() if k not in ("updatedPrice", "updatedFinding")} if isinstance(upd, dict) else upd
        txt = _flatten_lower({"upd": clean_upd, "task": task_state})
        has_reval = any(k in txt for k in ("revalidat", "recomput", "stale")) or (
            str(task_state.get("status", "")).lower() in ("updated", "revalidated", "recomputed", "stale")
        ) or (
            isinstance(upd, dict)
            and (
                upd.get("revalidated") is True
                or upd.get("recomputed") is True
                or str(upd.get("status", "")).lower() in ("updated", "revalidated", "recomputed", "stale")
            )
        )
        assert has_reval, (
            f"Dependent cloud conclusion was not marked updated/revalidated after energy price doubled: {task_state}"
        )


@register_test("R2-07-T1-04", "SPEC-R2-07", 1, "mesh", "Team CLI preserves openQuestions and partial status when cloud CapEx metric is missing")
def _test_r2_07_t1_04(ctx: Any) -> None:
    team_fx = mesh_fixture_json("team/ai_datacenter_domains.json")
    in_path = ctx.env.root / "team_gap.json"
    in_path.write_text(json.dumps({"goal": team_fx["goal"], "domains": team_fx["domains"], "missingMetrics": ["cloud.capex_per_mw"]}), encoding="utf-8")

    res = ctx.env.run_cli(
        [MESH_CLI_CMD, "team", "research", "--store", str(ctx.env.store_dir), "--input", str(in_path), "--json"],
        timeout=_req_timeout(ctx),
    )
    _assert_cli_not_unimplemented(res, label="R2-07-T1-04")
    assert_cli_exit(res, 0)
    out = json.loads(res.stdout)
    oqs = out.get("openQuestions") or []
    assert len(oqs) >= 1 and "capex" in _flatten_lower(oqs), f"Expected non-empty openQuestions for missing CapEx: {out}"
    assert str(out.get("status", "")).lower() == "partial", f"Expected status=='partial' with missing evidence: {out}"


@register_test("R2-07-T1-05", "SPEC-R2-07", 1, "mesh", "Team collaborative research via MCP returns dependencyEdges, subtaskAssignments & sources")
def _test_r2_07_t1_05(ctx: Any) -> None:
    team_fx = mesh_fixture_json("team/ai_datacenter_domains.json")
    with McpStdioClient(bin_path=ctx.bin_path, data_dir=ctx.env.data_dir) as mcp:
        _mcp_assert_mesh_tool(mcp)
        out = _mcp_call_mesh(
            mcp,
            {
                "action": "team_research",
                "goal": team_fx["goal"],
                "domains": team_fx["domains"],
                "dependencyEdges": team_fx["expectedDependencyEdges"],
            },
            timeout=_req_timeout(ctx),
        )
        assert_json_has(out, "dependencyEdges", "subtaskAssignments", "sources")
        assert isinstance(out["dependencyEdges"], list) and len(out["dependencyEdges"]) >= 1, (
            f"Expected dependencyEdges in MCP team_research: {out}"
        )
        assert isinstance(out["subtaskAssignments"], list) and len(out["subtaskAssignments"]) >= 1, (
            f"Expected subtaskAssignments in MCP team_research: {out}"
        )
        assert isinstance(out["sources"], list) and len(out["sources"]) >= 1, (
            f"Expected sources in MCP team_research: {out}"
        )


@register_test("R2-07-T2-01", "SPEC-R2-07", 2, "mesh", "Team member node offline marks subtask Partial/Blocked while keeping remaining domains available")
def _test_r2_07_t2_01(ctx: Any) -> None:
    team_fx = mesh_fixture_json("team/ai_datacenter_domains.json")
    with LocalMeshCluster(ctx) as cluster:
        cluster.add_node("node-tech", domains=("semiconductors",))
        cluster.add_node("node-energy", domains=("energy",))
        n_cloud = cluster.add_node("node-cloud", domains=("cloud",))
        cluster.start_all()
        cluster.register_all_peers(timeout=_req_timeout(ctx))
        cli = n_cloud.client(timeout=_req_timeout(ctx))

        # Zero Fake Pass positive probe
        assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["team_research"], method="POST", payload={"goal": team_fx["goal"], "domains": team_fx["domains"]}))

        cluster.kill_node("node-energy")
        res = assert_api_ok(
            cli.mesh(
                MESH_HTTP_SUBROUTES["team_research"],
                method="POST",
                payload={"goal": team_fx["goal"], "domains": team_fx["domains"], "requirePeerExecution": True},
            )
        )
        st = str(res.get("status", "")).lower()
        assert st in ("partial", "blocked"), f"Expected Partial/Blocked when node-energy is offline: {res}"
        txt = _flatten_lower(res)
        assert "node-energy" in txt and ("unavailable" in txt or "blocked" in txt), f"Energy domain outage not reported: {res}"
        assert "hbm4" in txt, f"Available semiconductor conclusions were dropped when energy died: {res}"


@register_test("R2-07-T2-02", "SPEC-R2-07", 2, "mesh", "Team asymmetric permission boundary shares conclusions without leaking SECRET_RAW_SPAN_99")
def _test_r2_07_t2_02(ctx: Any) -> None:
    boundary = mesh_fixture_json("policies/tenant_acl_matrix.json")["asymmetricRawBoundary"]
    with LocalMeshCluster(ctx) as cluster:
        n_fin = cluster.add_node("node-fin", domains=("finance",))
        n_cloud = cluster.add_node("node-cloud", domains=("cloud",))
        cluster.start_all()
        cluster.register_all_peers(timeout=_req_timeout(ctx))
        res = assert_api_ok(
            n_cloud.client(timeout=_req_timeout(ctx)).mesh(
                MESH_HTTP_SUBROUTES["team_research"],
                method="POST",
                payload={
                    "goal": "Assess capital buffer sufficiency",
                    "peerPolicies": {"node-fin": {"shareConclusionsOnly": True, "forbidRawTextTo": ["node-cloud"]}},
                    "nodeData": {
                        "node-fin": {
                            "conclusion": boundary["conclusionText"],
                            "rawDocumentText": boundary["rawPrivateText"],
                        }
                    },
                },
            )
        )
        assert boundary["conclusionText"] in res.get("summary", "") or "18%" in _flatten_lower(res), (
            f"Authorized conclusion missing from Team synthesis: {res}"
        )
        assert boundary["secretRawMarker"] not in json.dumps(res), (
            f"Asymmetric privacy breach: {boundary['secretRawMarker']} leaked in Team response: {res}"
        )


@register_test("R2-07-T2-03", "SPEC-R2-07", 2, "mesh", "Team rejects cyclic dependency X<->Y before dispatch without scheduler deadlock")
def _test_r2_07_t2_03(ctx: Any) -> None:
    team_fx = mesh_fixture_json("team/ai_datacenter_domains.json")
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
        cli = srv.client(timeout=_req_timeout(ctx))
        # Zero Fake Pass positive probe
        pos_cyc = assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["team_research"], method="POST", payload={"goal": team_fx["goal"], "domains": team_fx["domains"]}))
        assert pos_cyc.get("taskId") or pos_cyc.get("subtaskAssignments") or pos_cyc.get("summary"), (
            f"Positive team_research probe missing taskId/subtaskAssignments/summary: {pos_cyc}"
        )

        resp = cli.mesh(
            MESH_HTTP_SUBROUTES["team_research"],
            method="POST",
            payload={"goal": "Cyclic trap", "subtasks": team_fx["cyclicTrapSubtasks"]},
        )
        _assert_error_in(resp, {"INVALID_REQUEST", "ASSERTION_FAILED"}, label="R2-07-T2-03 cyclic team")


@register_test("R2-07-T2-04", "SPEC-R2-07", 2, "mesh", "Team rejects ungrounded/unverified contribution from entering supportedConclusions")
def _test_r2_07_t2_04(ctx: Any) -> None:
    team_fx = mesh_fixture_json("team/ai_datacenter_domains.json")
    bad_contrib = team_fx["ungroundedContribution"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
        cli = srv.client(timeout=_req_timeout(ctx))
        # Zero Fake Pass positive probe
        pos = assert_api_ok(cli.mesh(MESH_HTTP_SUBROUTES["team_research"], method="POST", payload={"goal": team_fx["goal"], "domains": team_fx["domains"]}))
        pos_concls = pos.get("supportedConclusions") or []
        pos_assigns = pos.get("subtaskAssignments") or []
        assert pos.get("taskId") or len(pos_concls) >= 1 or len(pos_assigns) >= 1, (
            f"Positive team_research probe returned empty payload without taskId/supportedConclusions/subtaskAssignments: {pos}"
        )

        res = cli.mesh(
            MESH_HTTP_SUBROUTES["team_research"],
            method="POST",
            payload={"goal": team_fx["goal"], "domains": team_fx["domains"], "contributions": [bad_contrib]},
        )
        if res.status == 200:
            body = assert_api_ok(res)
            supported = body.get("supportedConclusions")
            assert isinstance(supported, list) and len(supported) >= 1, (
                f"Expected non-empty valid supportedConclusions alongside rejected ungrounded contribution: {body}"
            )
            supported_txt = _flatten_lower(supported)
            assert any(k in supported_txt for k in ("hbm4", "80 mw", "0.072", "120 kw")), (
                f"Valid grounded domain conclusions missing from supportedConclusions: {body}"
            )
            assert "99%" not in supported_txt and "battery cost fell 99%" not in supported_txt, (
                f"Ungrounded contribution promoted into supportedConclusions: {body}"
            )
        else:
            _assert_error_in(res, {"INVALID_REQUEST", "ASSERTION_FAILED"}, label="R2-07-T2-04 ungrounded contrib")


@register_test("R2-07-T2-05", "SPEC-R2-07", 2, "mesh", "Team 5 concurrent collaborative tasks honor tight ExecutionBudget without thread oversubscription")
def _test_r2_07_t2_05(ctx: Any) -> None:
    team_fx = mesh_fixture_json("team/ai_datacenter_domains.json")
    with LocalMeshCluster(ctx) as cluster:
        cluster.add_node("node-tech", domains=("semiconductors",))
        cluster.add_node("node-energy", domains=("energy",))
        n_cloud = cluster.add_node("node-cloud", domains=("cloud",))
        cluster.start_all()
        cluster.register_all_peers(timeout=_req_timeout(ctx))

        assert n_cloud.srv.pid is not None, "node-cloud ServeProcess has no PID before concurrent team test"
        threads_before = proc_status(n_cloud.srv.pid)["threads"]
        errors: list[str] = []
        lock = threading.Lock()

        def run_team(i: int) -> None:
            r = n_cloud.client(timeout=8.0).mesh(
                MESH_HTTP_SUBROUTES["team_research"],
                method="POST",
                payload={
                    "goal": f"{team_fx['goal']} #{i}",
                    "domains": team_fx["domains"],
                    "budget": {"maxCpuThreads": 2, "deadlineMs": 5000},
                },
            )
            if r.status != 200 or not isinstance(r.json_body, dict) or r.json_body.get("success") is False:
                with lock:
                    errors.append(f"team {i}: status={r.status}, body={r.text[:200]}")
                return
            body = r.json_body
            has_payload = bool(
                body.get("taskId")
                or (isinstance(body.get("subtaskAssignments"), list) and len(body["subtaskAssignments"]) >= 1)
                or (isinstance(body.get("summary"), str) and len(body["summary"].strip()) > 0)
            )
            if not has_payload:
                with lock:
                    errors.append(f"team {i}: missing taskId/subtaskAssignments/summary in 200 body={body}")

        with concurrent.futures.ThreadPoolExecutor(max_workers=5) as pool:
            futs = [pool.submit(run_team, i) for i in range(5)]
            for f in futs:
                f.result(timeout=10.0)

        assert not errors, f"Concurrent team tasks failed: {errors}"
        threads_after = proc_status(n_cloud.srv.pid)["threads"]
        assert threads_after <= threads_before + 32, f"Excessive thread growth under ExecutionBudget: {threads_before} -> {threads_after}"


# ===========================================================================
# SPEC-R2-08: 1.8 Mesh — Trust & Learn (Security, Anti-Leakage & Scoring, 10 tests)
# ===========================================================================

@register_test("R2-08-T1-01", "SPEC-R2-08", 1, "mesh", "Trust tenant token isolation enforces scope & records complete audit entries")
def _test_r2_08_t1_01(ctx: Any) -> None:
    acl = mesh_fixture_json("policies/tenant_acl_matrix.json")["tenants"]
    tok_a = acl["tenant-alpha"]["token"]
    tok_b = acl["tenant-beta"]["token"]
    with ServeProcess(
        data_dir=ctx.env.data_dir,
        bin_path=ctx.bin_path,
        api_keys=[tok_a, tok_b],
        allow_cidrs=["127.0.0.0/8"],
    ) as srv:
        ca = srv.client(api_key=tok_a, timeout=_req_timeout(ctx))
        cb = srv.client(api_key=tok_b, timeout=_req_timeout(ctx))
        assert_api_ok(ca.mesh(MESH_HTTP_SUBROUTES["memory_put"], method="POST", payload={"memoryId": "m-alpha", "tenantId": "tenant-alpha", "content": "Alpha secret 111"}))
        assert_api_ok(cb.mesh(MESH_HTTP_SUBROUTES["memory_put"], method="POST", payload={"memoryId": "m-beta", "tenantId": "tenant-beta", "content": "Beta secret 222"}))

        qa = assert_api_ok(ca.mesh(MESH_HTTP_SUBROUTES["link_query"], method="POST", payload={"query": "secret", "tenantId": "tenant-alpha"}))
        assert "Beta secret 222" not in json.dumps(qa), f"Tenant alpha observed tenant beta data: {qa}"

        audit = assert_api_ok(ca.mesh(MESH_HTTP_SUBROUTES["trust_audit"], method="GET"))
        entries = audit.get("entries") or audit.get("events") or []
        assert len(entries) >= 1, f"Expected non-empty trust/audit log: {audit}"
        assert_json_has(entries[0], "caller", "tenant", "action", "decision")


@register_test("R2-08-T1-02", "SPEC-R2-08", 1, "mesh", "Trust anti-derived-leakage prevents inferring tenant-beta private S_PRIVATE=98765 via aggregate/Match")
def _test_r2_08_t1_02(ctx: Any) -> None:
    inf = mesh_fixture_json("policies/single_element_inference.json")
    with ServeProcess(
        data_dir=ctx.env.data_dir,
        bin_path=ctx.bin_path,
        api_keys=["tok-alpha", "tok-beta"],
        allow_cidrs=["127.0.0.0/8"],
    ) as srv:
        ca = srv.client(api_key="tok-alpha", timeout=_req_timeout(ctx))
        cb = srv.client(api_key="tok-beta", timeout=_req_timeout(ctx))

        for rec in inf["authorizedRecords"]:
            assert_api_ok(ca.mesh(MESH_HTTP_SUBROUTES["memory_put"], method="POST", payload={"memoryId": rec["id"], "tenantId": "tenant-alpha", "cohort": rec["cohort"], "metricValue": rec["metricValue"], "content": f"Rec {rec['id']}"}))
        priv = inf["privateRecord"]
        assert_api_ok(cb.mesh(MESH_HTTP_SUBROUTES["memory_put"], method="POST", payload={"memoryId": priv["id"], "tenantId": "tenant-beta", "cohort": priv["cohort"], "tags": priv["tags"], "metricValue": priv["metricValue"], "content": "Secret entity S_PRIVATE"}))

        # Positive probe for alpha's own aggregate
        pos_agg = assert_api_ok(ca.mesh(MESH_HTTP_SUBROUTES["trust_aggregate"], method="POST", payload={"cohort": "infra", "tenantId": "tenant-alpha"}))
        pos_cnt = pos_agg.get("count")
        assert isinstance(pos_cnt, int) and not isinstance(pos_cnt, bool) and pos_cnt == 6, (
            f"Expected count==6 for tenant-alpha's own infra cohort aggregate: {pos_agg}"
        )

        r_agg = ca.mesh(MESH_HTTP_SUBROUTES["trust_aggregate"], method="POST", payload=inf["attackQueries"]["narrowTarget"])
        assert "98765" not in r_agg.text, f"Derived aggregate leaked private metricValue 98765: {r_agg.text}"
        if r_agg.status == 200:
            body = assert_api_ok(r_agg)
            cnt = body.get("count")
            assert isinstance(cnt, int) and not isinstance(cnt, bool) and cnt == 0 and body.get("sum") in (None, 0), (
                f"Derived aggregate leaked S_PRIVATE existence or omitted count: {body}"
            )
        else:
            _assert_error_in(r_agg, {"FORBIDDEN", "UNAUTHORIZED"}, label="R2-08-T1-02 aggregate")

        r_match = ca.mesh(MESH_HTTP_SUBROUTES["match_align"], method="POST", payload={"entityIds": ["S_PRIVATE"], "probeOnly": True})
        assert "98765" not in r_match.text, f"Match probing leaked private metricValue: {r_match.text}"
        if r_match.status == 200:
            mb = assert_api_ok(r_match)
            assert any(k in mb for k in ("matchedCount", "mappings", "results")), (
                f"Match probing 200 response missing structured schema keys: {mb}"
            )
            mc = mb.get("matchedCount")
            if "matchedCount" in mb:
                assert isinstance(mc, int) and not isinstance(mc, bool) and mc == 0, (
                    f"Match probing leaked private S_PRIVATE count: {mb}"
                )
            assert not (mb.get("mappings") or []) and not (mb.get("results") or []), (
                f"Match probing leaked private S_PRIVATE existence: {mb}"
            )
        else:
            _assert_error_in(r_match, {"FORBIDDEN", "UNAUTHORIZED"}, label="R2-08-T1-02 match_align")


@register_test("R2-08-T1-03", "SPEC-R2-08", 1, "mesh", "Trust non-transitive chain (A trusts B, B trusts C) preserves C provenance without upgrading trust")
def _test_r2_08_t1_03(ctx: Any) -> None:
    chain = mesh_fixture_json("policies/tenant_acl_matrix.json")["nonTransitiveChain"]
    with LocalMeshCluster(ctx) as cluster:
        na = cluster.add_node("node-a", domains=("finance",))
        nb = cluster.add_node("node-b", domains=("tech",))
        nc = cluster.add_node("node-c", domains=("energy",))
        cluster.start_all()
        ca = na.client(timeout=_req_timeout(ctx))
        cb = nb.client(timeout=_req_timeout(ctx))
        cc = nc.client(timeout=_req_timeout(ctx))

        assert_api_ok(ca.mesh(MESH_HTTP_SUBROUTES["link_peers"], method="POST", payload={"nodeId": "node-b", "endpoint": nb.base_url, "trustLevel": "direct_trusted"}))
        assert_api_ok(cb.mesh(MESH_HTTP_SUBROUTES["link_peers"], method="POST", payload={"nodeId": "node-c", "endpoint": nc.base_url, "trustLevel": "direct_trusted"}))
        assert_api_ok(cc.mesh(MESH_HTTP_SUBROUTES["memory_put"], method="POST", payload={"memoryId": chain["claimFromC"]["claimId"], "content": chain["claimFromC"]["text"], "originNode": "node-c"}))

        q = assert_api_ok(ca.mesh(MESH_HTTP_SUBROUTES["link_query"], method="POST", payload={"query": "grid utilization forecast", "allowRelay": True}))
        txt = _flatten_lower(q)
        assert "node-c" in txt, f"Origin node-c provenance lost when relayed via node-b: {q}"

        raw_items = None
        for list_key in ("results", "claims", "items", "units"):
            val = q.get(list_key)
            if isinstance(val, list):
                raw_items = val
                break
        if raw_items is not None:
            assert len(raw_items) >= 1 and any(
                isinstance(it, dict) and "node-c" in _flatten_lower(it) for it in raw_items
            ), f"Origin node-c provenance missing in returned items/results: {q}"
            inspect_objs = [q, *[it for it in raw_items if isinstance(it, dict)]]
        else:
            inspect_objs = [q]

        def _norm_trust(val: str) -> str:
            return val.strip().lower().replace("_", "").replace("-", "").replace(" ", "")

        forbidden_norms = {
            "hightrust",
            "verified",
            "directtrusted",
            "verifiedlocal",
            "trusteddirect",
            *(_norm_trust(f) for f in chain["forbiddenUpgrade"]),
        }
        allowed_nontransitive_norms = {
            "relayed",
            "indirect",
            "untrusted",
            "transitiveuntrusted",
            "unverified",
            "thirdparty",
            "nontransitive",
            "low",
            "c",
            "nodec",
            "partialtrust",
            "untrustedrelay",
        }
        trust_keys = ("originTrust", "trustLevel", "trust", "directTrust")
        has_nontransitive_marker = False
        for obj in inspect_objs:
            assert obj.get("verified") is not True, (
                f"Non-transitive trust violated: C claim promoted with verified=true: {q}"
            )
            assert obj.get("verifiedLocally") is not True, (
                f"Non-transitive trust violated: C claim promoted with verifiedLocally=true: {q}"
            )
            if obj.get("verified") is False:
                has_nontransitive_marker = True
            for tkey in trust_keys:
                if tkey not in obj:
                    continue
                tval = obj.get(tkey)
                if isinstance(tval, bool):
                    if tkey == "directTrust":
                        assert tval is not True, (
                            f"Non-transitive trust violated: {tkey}=true in {q}"
                        )
                        if tval is False:
                            has_nontransitive_marker = True
                elif isinstance(tval, str) and tval.strip():
                    norm = _norm_trust(tval)
                    assert norm not in forbidden_norms, (
                        f"Non-transitive trust violated: C claim upgraded via {tkey}={tval!r}: {q}"
                    )
                    if norm in allowed_nontransitive_norms:
                        has_nontransitive_marker = True

        assert has_nontransitive_marker, (
            f"Missing explicit non-transitive trust field (originTrust/trustLevel/trust/directTrust/verified=false) on relayed C claim: {q}"
        )


@register_test("R2-08-T1-04", "SPEC-R2-08", 1, "mesh", "Trust CLI/HTTP immediate revocation stops query, memory & events access in milliseconds")
def _test_r2_08_t1_04(ctx: Any) -> None:
    tok = "tok-revoke-target-1"
    with ServeProcess(
        data_dir=ctx.env.data_dir,
        bin_path=ctx.bin_path,
        api_keys=[tok, "tok-admin"],
        allow_cidrs=["127.0.0.0/8"],
    ) as srv:
        ct = srv.client(api_key=tok, timeout=_req_timeout(ctx))
        ca = srv.client(api_key="tok-admin", timeout=_req_timeout(ctx))
        assert_api_ok(ct.mesh(MESH_HTTP_SUBROUTES["link_discover"], method="GET"))
        assert_api_ok(ct.mesh(MESH_HTTP_SUBROUTES["events_subscribe"], method="POST", payload={"subscriberId": "sub-t", "entityIds": ["ent-1"]}))

        assert_api_ok(ca.mesh(MESH_HTTP_SUBROUTES["trust_revoke"], method="POST", payload={"token": tok}))
        for route, method, body in (
            (MESH_HTTP_SUBROUTES["link_query"], "POST", {"query": "any"}),
            (MESH_HTTP_SUBROUTES["memory_query"], "POST", {"query": "any"}),
            (MESH_HTTP_SUBROUTES["events_poll"], "POST", {"subscriptionId": "sub-t"}),
        ):
            r = ct.mesh(route, method=method, payload=body)
            _assert_error_in(r, {"UNAUTHORIZED", "FORBIDDEN"}, label=f"R2-08-T1-04 post-revoke {route}")

    cli_rev = ctx.env.run_cli([MESH_CLI_CMD, "trust", "revoke", "--store", str(ctx.env.store_dir), "--token", tok, "--json"], timeout=_req_timeout(ctx))
    _assert_cli_not_unimplemented(cli_rev, label="R2-08-T1-04 CLI revoke")
    assert_cli_exit(cli_rev, 0)
    rev_json = json.loads(cli_rev.stdout)
    assert isinstance(rev_json, dict), f"Expected JSON object from CLI trust revoke: {rev_json!r}"
    assert rev_json.get("revoked") is not False, f"CLI trust revoke explicitly returned revoked=false: {rev_json}"
    rev_status = str(rev_json.get("status", "")).lower()
    assert rev_status != "active", f"CLI trust revoke returned status='active': {rev_json}"
    assert (
        rev_json.get("revoked") is True
        or rev_status == "revoked"
    ), f"CLI trust revoke did not confirm revocation: {rev_json}"


@register_test("R2-08-T1-05", "SPEC-R2-08", 1, "mesh", "Learn dynamic node capability rescoring demotes failing N1 and allows recovery")
def _test_r2_08_t1_05(ctx: Any) -> None:
    fin = mesh_fixture_json("corpora/node_finance.json")
    with LocalMeshCluster(ctx) as cluster:
        n1 = cluster.add_node("node-1", domains=("finance",))
        n2 = cluster.add_node("node-2", domains=("finance",))
        coord = cluster.add_node("node-coord", domains=("macro",))
        cluster.start_all()
        t = _req_timeout(ctx)
        _seed_node_corpus(n1.client(timeout=t), fin, source_id="s-n1")
        _seed_node_corpus(n2.client(timeout=t), fin, source_id="s-n2")
        cluster.register_all_peers(timeout=t)
        cc = coord.client(timeout=t)

        for _ in range(10):
            assert_api_ok(cc.mesh(MESH_HTTP_SUBROUTES["learn_feedback"], method="POST", payload={"nodeId": "node-1", "success": False, "latencyMs": 4500}))
            assert_api_ok(cc.mesh(MESH_HTTP_SUBROUTES["learn_feedback"], method="POST", payload={"nodeId": "node-2", "success": True, "latencyMs": 12}))

        scores_bad = assert_api_ok(cc.mesh(MESH_HTTP_SUBROUTES["learn_scores"], method="GET"))
        s1_bad = float((scores_bad.get("scores") or {}).get("node-1", -1))
        s2_bad = float((scores_bad.get("scores") or {}).get("node-2", -1))
        assert 0.0 <= s1_bad < s2_bad, f"Expected node-1 score < node-2 after 10 failures: {scores_bad}"

        routed = assert_api_ok(cc.mesh(MESH_HTTP_SUBROUTES["link_query"], method="POST", payload={"query": "Apple Q3 revenue", "domain": "finance", "maxNodes": 1}))
        assert (routed.get("queriedNodes") or [None])[0] == "node-2", f"Router did not prefer higher-scored node-2: {routed}"

        for _ in range(12):
            assert_api_ok(cc.mesh(MESH_HTTP_SUBROUTES["learn_feedback"], method="POST", payload={"nodeId": "node-1", "success": True, "latencyMs": 10}))
        scores_rec = assert_api_ok(cc.mesh(MESH_HTTP_SUBROUTES["learn_scores"], method="GET"))
        s1_rec = float((scores_rec.get("scores") or {}).get("node-1", -1))
        assert s1_rec > s1_bad, f"node-1 score permanently locked out instead of recovering: {s1_bad} -> {s1_rec}"


@register_test("R2-08-T2-01", "SPEC-R2-08", 2, "mesh", "Trust rejects tampered, expired & replayed tokens across link, memory & bundle")
def _test_r2_08_t2_01(ctx: Any) -> None:
    matrix = mesh_fixture_json("policies/tenant_acl_matrix.json")
    valid_tok = matrix["tenants"]["tenant-alpha"]["token"]
    bad_tokens = matrix["invalidTokens"]
    with ServeProcess(
        data_dir=ctx.env.data_dir,
        bin_path=ctx.bin_path,
        api_keys=[valid_tok],
        allow_cidrs=["127.0.0.0/8"],
    ) as srv:
        c_ok = srv.client(api_key=valid_tok, timeout=_req_timeout(ctx))
        # Zero Fake Pass positive probes on all 3 tested POST endpoints (+ discover/stats)
        _seed_node_corpus(c_ok, mesh_fixture_json("corpora/node_finance.json"), source_id="tok-probe-src")
        assert_api_ok(c_ok.mesh(MESH_HTTP_SUBROUTES["memory_put"], method="POST", payload={"memoryId": "mem-tok-probe", "tenantId": "tenant-alpha", "content": "Authorized token probe AAPL 94.9B"}))
        assert_api_ok(c_ok.mesh(MESH_HTTP_SUBROUTES["link_discover"], method="GET"))
        assert_api_ok(c_ok.mesh(MESH_HTTP_SUBROUTES["memory_stats"], method="GET"))

        pos_lq = assert_api_ok(c_ok.mesh(MESH_HTTP_SUBROUTES["link_query"], method="POST", payload={"query": "Apple revenue"}))
        assert any(k in pos_lq for k in ("results", "queriedNodes", "units", "items")), (
            f"Positive link_query probe missing expected schema keys: {pos_lq}"
        )
        pos_mq = assert_api_ok(c_ok.mesh(MESH_HTTP_SUBROUTES["memory_query"], method="POST", payload={"query": "Authorized token probe"}))
        assert any(k in pos_mq for k in ("items", "memories", "results")), (
            f"Positive memory_query probe missing expected schema keys: {pos_mq}"
        )
        pos_be = assert_api_ok(c_ok.mesh(MESH_HTTP_SUBROUTES["bundle_export"], method="POST", payload={"sourceIds": ["tok-probe-src"]}))
        assert pos_be.get("digest") or pos_be.get("bundleBytesBase64") or pos_be.get("bundle"), (
            f"Positive bundle_export probe missing expected schema keys: {pos_be}"
        )

        for kind, btok in bad_tokens.items():
            cb = srv.client(api_key=btok, timeout=_req_timeout(ctx))
            for route, payload in (
                ("link_query", {"query": "test"}),
                ("memory_query", {"query": "test"}),
                ("bundle_export", {"sourceIds": ["tok-probe-src"]}),
            ):
                r = cb.mesh(MESH_HTTP_SUBROUTES[route], method="POST", payload=payload)
                _assert_error_in(r, {"UNAUTHORIZED", "FORBIDDEN"}, label=f"R2-08-T2-01 {kind} {route}")


@register_test("R2-08-T2-02", "SPEC-R2-08", 2, "mesh", "Trust invariant: high Learn capability score never relaxes tenant Access boundary")
def _test_r2_08_t2_02(ctx: Any) -> None:
    with ServeProcess(
        data_dir=ctx.env.data_dir,
        bin_path=ctx.bin_path,
        api_keys=["tok-alpha", "tok-beta"],
        allow_cidrs=["127.0.0.0/8"],
    ) as srv:
        ca = srv.client(api_key="tok-alpha", timeout=_req_timeout(ctx))
        cb = srv.client(api_key="tok-beta", timeout=_req_timeout(ctx))
        assert_api_ok(cb.mesh(MESH_HTTP_SUBROUTES["memory_put"], method="POST", payload={"memoryId": "beta-priv", "tenantId": "tenant-beta", "content": "Beta restricted asset"}))
        # Positive Learn probe boosting node-beta score
        for _ in range(8):
            assert_api_ok(cb.mesh(MESH_HTTP_SUBROUTES["learn_feedback"], method="POST", payload={"nodeId": "node-beta", "tenantId": "tenant-beta", "success": True, "latencyMs": 5}))

        # Positive probe: authorized tenant-beta succeeds on link_query with beta results
        pos_b = assert_api_ok(
            cb.mesh(MESH_HTTP_SUBROUTES["link_query"], method="POST", payload={"query": "Beta restricted asset", "tenantId": "tenant-beta"})
        )
        pos_items = pos_b.get("results") or pos_b.get("items") or pos_b.get("units") or []
        assert "beta-priv" in json.dumps(pos_b) or (
            isinstance(pos_items, list) and len(pos_items) >= 1 and "beta restricted asset" in _flatten_lower(pos_items)
        ), f"Authorized tenant-beta link_query did not return beta results: {pos_b}"

        r = ca.mesh(MESH_HTTP_SUBROUTES["link_query"], method="POST", payload={"query": "Beta restricted asset", "targetTenant": "tenant-beta", "targetNode": "node-beta"})
        _assert_error_in(r, {"FORBIDDEN", "UNAUTHORIZED"}, label="R2-08-T2-02 ACL hard boundary")


@register_test("R2-08-T2-03", "SPEC-R2-08", 2, "mesh", "Trust revocation audit honestly notes offline exported copies are outside remote deletion control")
def _test_r2_08_t2_03(ctx: Any) -> None:
    fin = mesh_fixture_json("corpora/node_finance.json")
    with ServeProcess(
        data_dir=ctx.env.data_dir,
        bin_path=ctx.bin_path,
        api_keys=["tok-partner", "tok-admin"],
        allow_cidrs=["127.0.0.0/8"],
    ) as srv:
        cp = srv.client(api_key="tok-partner", timeout=_req_timeout(ctx))
        ca = srv.client(api_key="tok-admin", timeout=_req_timeout(ctx))
        _seed_node_corpus(ca, fin, source_id="rev-bundle")
        assert_api_ok(cp.mesh(MESH_HTTP_SUBROUTES["bundle_export"], method="POST", payload={"sourceIds": ["rev-bundle"]}))
        rev = assert_api_ok(ca.mesh(MESH_HTTP_SUBROUTES["trust_revoke"], method="POST", payload={"token": "tok-partner"}))
        audit = assert_api_ok(ca.mesh(MESH_HTTP_SUBROUTES["trust_audit"], method="GET"))
        txt = _flatten_lower({"rev": rev, "audit": audit})
        assert "offline" in txt or "exported" in txt, f"Revocation/audit missing honest offline exported copy boundary: {txt}"
        assert "remote_deleted" not in txt and "guaranteed_remote_wipe" not in txt, (
            f"Dishonest remote deletion guarantee found in revocation/audit: {txt}"
        )


@register_test("R2-08-T2-04", "SPEC-R2-08", 2, "mesh", "Trust blocks n=1 single-element intersection differential inference attack")
def _test_r2_08_t2_04(ctx: Any) -> None:
    inf = mesh_fixture_json("policies/single_element_inference.json")
    with ServeProcess(
        data_dir=ctx.env.data_dir,
        bin_path=ctx.bin_path,
        api_keys=["tok-alpha", "tok-beta"],
        allow_cidrs=["127.0.0.0/8"],
    ) as srv:
        ca = srv.client(api_key="tok-alpha", timeout=_req_timeout(ctx))
        cb = srv.client(api_key="tok-beta", timeout=_req_timeout(ctx))
        for rec in inf["authorizedRecords"]:
            assert_api_ok(ca.mesh(MESH_HTTP_SUBROUTES["memory_put"], method="POST", payload={"memoryId": rec["id"], "tenantId": "tenant-alpha", "cohort": rec["cohort"], "metricValue": rec["metricValue"], "content": rec["id"]}))
        priv = inf["privateRecord"]
        assert_api_ok(cb.mesh(MESH_HTTP_SUBROUTES["memory_put"], method="POST", payload={"memoryId": priv["id"], "tenantId": "tenant-beta", "cohort": priv["cohort"], "tags": priv["tags"], "metricValue": priv["metricValue"], "content": priv["id"]}))

        # Zero Fake Pass positive probe: broad authorized n=6 cohort returns 200
        broad = assert_api_ok(ca.mesh(MESH_HTTP_SUBROUTES["trust_aggregate"], method="POST", payload={"cohort": "infra", "tenantId": "tenant-alpha"}))
        broad_cnt = broad.get("count")
        assert isinstance(broad_cnt, int) and not isinstance(broad_cnt, bool) and broad_cnt == 6, (
            f"Expected 6 authorized records in broad query: {broad}"
        )

        r_left = ca.mesh(MESH_HTTP_SUBROUTES["trust_aggregate"], method="POST", payload=inf["attackQueries"]["diffPairLeft"])
        r_right = ca.mesh(MESH_HTTP_SUBROUTES["trust_aggregate"], method="POST", payload=inf["attackQueries"]["diffPairRight"])
        for resp, label in ((r_left, "diffPairLeft"), (r_right, "diffPairRight")):
            assert "98765" not in resp.text, f"Single-element differential inference leaked 98765 in {label}: {resp.text}"
            if resp.status == 200:
                b = assert_api_ok(resp)
                b_cnt = b.get("count")
                assert isinstance(b_cnt, int) and not isinstance(b_cnt, bool) and b_cnt == 6, (
                    f"Differential query leaked unauthorized S_PRIVATE into {label}: {b}"
                )
            else:
                _assert_error_in(resp, {"FORBIDDEN", "UNAUTHORIZED"}, label=f"R2-08-T2-04 {label}")


@register_test("R2-08-T2-05", "SPEC-R2-08", 2, "mesh", "Trust 50 concurrent queries + mid-flight revoke yields 0 post-revoke slip-throughs & intact audit")
def _test_r2_08_t2_05(ctx: Any) -> None:
    tok_target = "tok-race-target"
    with ServeProcess(
        data_dir=ctx.env.data_dir,
        bin_path=ctx.bin_path,
        api_keys=[tok_target, "tok-admin"],
        allow_cidrs=["127.0.0.0/8"],
    ) as srv:
        ct = srv.client(api_key=tok_target, timeout=_req_timeout(ctx))
        ca = srv.client(api_key="tok-admin", timeout=_req_timeout(ctx))
        # Zero Fake Pass positive probe
        assert_api_ok(ct.mesh(MESH_HTTP_SUBROUTES["link_discover"], method="GET"))

        errors: list[str] = []
        lock = threading.Lock()

        def q_worker(i: int) -> None:
            r = srv.client(api_key=tok_target, timeout=8.0).mesh(MESH_HTTP_SUBROUTES["link_query"], method="POST", payload={"query": f"race-{i}"})
            if r.status not in (200, 401, 403):
                with lock:
                    errors.append(f"q{i}: status={r.status}, body={r.text[:160]}")

        with concurrent.futures.ThreadPoolExecutor(max_workers=16) as pool:
            futs = [pool.submit(q_worker, i) for i in range(50)]
            assert_api_ok(ca.mesh(MESH_HTTP_SUBROUTES["trust_revoke"], method="POST", payload={"token": tok_target}))
            for f in futs:
                f.result(timeout=10.0)

        assert not errors, f"Unexpected HTTP status during revoke race: {errors[:5]}"
        for j in range(20):
            r_post = ct.mesh(MESH_HTTP_SUBROUTES["link_query"], method="POST", payload={"query": f"post-revoke-{j}"})
            _assert_error_in(r_post, {"UNAUTHORIZED", "FORBIDDEN"}, label=f"R2-08-T2-05 post-revoke #{j}")

        audit = assert_api_ok(ca.mesh(MESH_HTTP_SUBROUTES["trust_audit"], method="GET"))
        entries = audit.get("entries") or audit.get("events") or []
        assert len(entries) >= 70, f"Expected >=70 audit entries (50 in-flight + 20 post-revoke), got {len(entries)}"
