#!/usr/bin/env python3
"""Unified opaque-box E2E test runner for PageSift 1.8 (Python 3.14 stdlib only)."""

from __future__ import annotations

import argparse
import hashlib
import importlib
import inspect
import json
import os
import pkgutil
import socket
import subprocess
import sys
import time
import tomllib
import urllib.request
from collections import defaultdict
from dataclasses import dataclass
from pathlib import Path
from typing import Any

_TESTS_E2E_DIR = Path(__file__).resolve().parent
_REPO_ROOT = _TESTS_E2E_DIR.parent
for _p in (str(_TESTS_E2E_DIR), str(_REPO_ROOT)):
    if _p not in sys.path:
        sys.path.insert(0, _p)

from harness.api_client import ApiClient, ServeProcess  # noqa: E402
from harness.assertions import (  # noqa: E402
    SELF_TEST_REGISTRY,
    TEST_REGISTRY,
    SkipTest,
    TestCase,
    TestResult,
    assert_api_error,
    assert_api_ok,
    assert_cli_exit,
    assert_close,
    assert_json_has,
    assert_no_excluded_leak,
    assert_no_gpu_used,
)
from harness.cluster_harness import (  # noqa: E402
    CLUSTER_TOKEN_CONTEXT,
    LocalCluster,
    blake3_derive_key_hex,
    blake3_hex,
    listening_ports,
)
from harness.contracts import normalize_spec_id  # noqa: E402
from harness.env import (  # noqa: E402
    IsolatedEnv,
    locate_binary,
    proc_status,
    r4_env,
    reserve_tcp_port,
    write_toml_config,
)
from harness.mcp_client import McpHttpClient, McpServerProcess, McpStdioClient  # noqa: E402
from harness.mock_cdp import MockCdpServer  # noqa: E402
from harness.mock_llm import LlmReply, MockLlmServer  # noqa: E402
from harness.mock_origin import MockOriginServer  # noqa: E402


@dataclass
class RunContext:
    bin_path: Path
    infra_live: bool
    timeout: float
    env: IsolatedEnv
    repo_root: Path = _REPO_ROOT

    def new_env(self, prefix: str = "ps_e2e_") -> IsolatedEnv:
        return IsolatedEnv(bin_path=self.bin_path, prefix=prefix)


def _discover_suites() -> list[str]:
    suites_dir = _TESTS_E2E_DIR / "suites"
    if not suites_dir.is_dir():
        return []
    loaded: list[str] = []
    for info in sorted(pkgutil.iter_modules([str(suites_dir)]), key=lambda m: m.name):
        if not info.name.startswith("suite_"):
            continue
        mod_name = f"suites.{info.name}"
        importlib.import_module(mod_name)
        loaded.append(mod_name)
    return loaded


def _call_with_optional_ctx(fn: Any, ctx: RunContext) -> None:
    sig = inspect.signature(fn)
    if len(sig.parameters) == 0:
        fn()
    else:
        fn(ctx)


# --- Built-in Core Harness Self-Tests ---

def _selftest_env_r4_and_toml(ctx: RunContext) -> None:
    env = r4_env(
        base_env={"CUDA_VISIBLE_DEVICES": "0,1", "PAGESIFT_GPU": "cuda", "KEEP_ME": "1"},
        data_dir=ctx.env.data_dir,
        config_path=ctx.env.config_path,
        extra={"CUDA_VISIBLE_DEVICES": "0", "PAGESIFT_GPU": "auto", "EXTRA_VAR": "ok"},
    )
    assert env["CUDA_VISIBLE_DEVICES"] == "", f"R4 violated: {env['CUDA_VISIBLE_DEVICES']!r}"
    assert env["PAGESIFT_GPU"] == "off", f"R4 violated: {env['PAGESIFT_GPU']!r}"
    assert env["PYTHONNOUSERSITE"] == "1"
    assert env["PAGESIFT_DATA_DIR"] == str(ctx.env.data_dir)
    assert env["PAGESIFT_CONFIG"] == str(ctx.env.config_path)
    assert env["EXTRA_VAR"] == "ok"

    cfg_file = write_toml_config(
        ctx.env.config_path,
        {
            "server": {"host": "127.0.0.1", "port": 3999, "persist_jobs": True},
            "browser": {"remote": "http://127.0.0.1:9222"},
            "llm": {"model": "mock-gpt", "base_url": "http://127.0.0.1:8000/v1"},
            "cluster": {
                "role": "gateway",
                "h2c": True,
                "workers": [{"id": "w1", "token_hash": "00" * 32}],
            },
            "policy": {"allow_cidrs": ["127.0.0.0/8"]},
        },
    )
    text = cfg_file.read_text(encoding="utf-8")
    assert "[server]" in text and "[browser]" in text and "[[cluster.workers]]" in text
    assert 'remote = "http://127.0.0.1:9222"' in text

    res = ctx.env.run_cli(["doctor"], timeout=ctx.timeout)
    assert_cli_exit(res, 0)
    assert_no_gpu_used(res.stdout + "\n" + res.stderr)
    assert "PAGESIFT_GPU=off" in res.stdout or "gpu:" in res.stdout.lower()

    st = proc_status(os.getpid())
    assert st["threads"] >= 1 and st["rss_bytes"] > 0 and st["hwm_bytes"] >= st["rss_bytes"]


def _selftest_mock_origin(ctx: RunContext) -> None:
    with MockOriginServer() as origin:
        origin.add_route("/cached", body="hello-etag", etag='"v1"')
        origin.add_route("/cached-raw", body="hello-raw-etag", etag="v1")
        origin.configure_flaky(failures=2, status=429, retry_after=1)

        # Basic GET + ETag 304 + RFC 9110 If-None-Match negative/positive matching
        with urllib.request.urlopen(origin.url("/cached"), timeout=5.0) as r1:
            assert r1.status == 200 and r1.read() == b"hello-etag"
        req304 = urllib.request.Request(origin.url("/cached"), headers={"If-None-Match": '"v1"'})
        try:
            urllib.request.urlopen(req304, timeout=5.0)
            raise AssertionError("Expected 304 Not Modified")
        except urllib.error.HTTPError as e:
            assert e.code == 304

        req_mismatch = urllib.request.Request(origin.url("/cached"), headers={"If-None-Match": '"v10"'})
        with urllib.request.urlopen(req_mismatch, timeout=5.0) as r_mm:
            assert r_mm.status == 200 and r_mm.read() == b"hello-etag"

        req_weak_list = urllib.request.Request(origin.url("/cached"), headers={"If-None-Match": '"v10", W/"v1"'})
        try:
            urllib.request.urlopen(req_weak_list, timeout=5.0)
            raise AssertionError("Expected 304 Not Modified for comma-separated weak ETag")
        except urllib.error.HTTPError as e:
            assert e.code == 304

        req_star = urllib.request.Request(origin.url("/cached"), headers={"If-None-Match": "*"})
        try:
            urllib.request.urlopen(req_star, timeout=5.0)
            raise AssertionError("Expected 304 Not Modified for If-None-Match: *")
        except urllib.error.HTTPError as e:
            assert e.code == 304

        # Unquoted etag="v1" MUST NOT match If-None-Match: v10
        req_raw_mismatch = urllib.request.Request(origin.url("/cached-raw"), headers={"If-None-Match": "v10"})
        with urllib.request.urlopen(req_raw_mismatch, timeout=5.0) as r_rmm:
            assert r_rmm.status == 200 and r_rmm.read() == b"hello-raw-etag"
        req_raw_match = urllib.request.Request(origin.url("/cached-raw"), headers={"If-None-Match": "v1"})
        try:
            urllib.request.urlopen(req_raw_match, timeout=5.0)
            raise AssertionError("Expected 304 Not Modified for exact unquoted ETag match")
        except urllib.error.HTTPError as e:
            assert e.code == 304

        # Redirect chain /redirect/2 -> 200
        with urllib.request.urlopen(origin.url("/redirect/2"), timeout=5.0) as r_red:
            assert r_red.status == 200 and b"Redirect Target" in r_red.read()

        # /gone -> 410
        try:
            urllib.request.urlopen(origin.url("/gone"), timeout=5.0)
            raise AssertionError("Expected 410")
        except urllib.error.HTTPError as e:
            assert e.code == 410

        # /flaky -> 429, 429, 200
        for _ in range(2):
            try:
                urllib.request.urlopen(origin.url("/flaky"), timeout=5.0)
                raise AssertionError("Expected 429")
            except urllib.error.HTTPError as e:
                assert e.code == 429 and e.headers.get("Retry-After") == "1"
        with urllib.request.urlopen(origin.url("/flaky"), timeout=5.0) as r_ok:
            assert r_ok.status == 200

        # /webhook & /ssrf-trap
        wh_req = urllib.request.Request(
            origin.url("/webhook"),
            data=b'{"event":"done"}',
            headers={"Content-Type": "application/json", "X-Firecrawl-Signature": "sig"},
            method="POST",
        )
        with urllib.request.urlopen(wh_req, timeout=5.0) as rw:
            assert rw.status == 200
        assert len(origin.webhooks) == 1
        assert origin.webhooks[0].json_body == {"event": "done"}
        assert origin.ssrf_hits == 0

        with urllib.request.urlopen(origin.url("/ssrf-trap"), timeout=5.0) as rt:
            assert rt.status == 200
        assert origin.ssrf_hits == 1
        assert origin.request_count("/cached") == 5
        assert origin.request_count("/cached-raw") == 2


def _selftest_mock_llm(ctx: RunContext) -> None:
    with MockLlmServer() as llm:
        llm.queue_responses(
            LlmReply(content="rate limited", status=429, retry_after=2),
            {"answer": 42},
        )
        req_body = json.dumps({"model": "mock-gpt", "messages": [{"role": "user", "content": "hi"}]}).encode("utf-8")
        req1 = urllib.request.Request(llm.chat_url, data=req_body, headers={"Content-Type": "application/json"})
        try:
            urllib.request.urlopen(req1, timeout=5.0)
            raise AssertionError("Expected 429")
        except urllib.error.HTTPError as e:
            assert e.code == 429 and e.headers.get("Retry-After") == "2"

        req2 = urllib.request.Request(llm.chat_url, data=req_body, headers={"Content-Type": "application/json"})
        with urllib.request.urlopen(req2, timeout=5.0) as resp2:
            assert resp2.status == 200
            assert resp2.headers.get("x-ratelimit-limit-tokens") == "100000"
            data = json.loads(resp2.read().decode("utf-8"))
            assert data["choices"][0]["message"]["content"] == '{"answer": 42}'

        with urllib.request.urlopen(f"{llm.base_url}/models/mock-gpt", timeout=5.0) as mr:
            mdata = json.loads(mr.read().decode("utf-8"))
            assert mdata["id"] == "mock-gpt"

        assert llm.call_count == 2
        llm.reset()
        assert llm.call_count == 0


def _ws_client_roundtrip(cdp: MockCdpServer, target_url: str) -> None:
    # Verify /json/version has exact Content-Length and webSocketDebuggerUrl.
    with urllib.request.urlopen(f"{cdp.http_url}/json/version", timeout=5.0) as r:
        assert r.status == 200
        cl = r.headers.get("Content-Length")
        raw = r.read()
        assert cl is not None and int(cl) == len(raw)
        info = json.loads(raw.decode("utf-8"))
        assert info["webSocketDebuggerUrl"] == cdp.ws_url

    # Minimal RFC6455 masked client handshake + CDP command sequence verification.
    sock = socket.create_connection(("127.0.0.1", cdp.port), timeout=5.0)
    try:
        key = "dGhlIHNhbXBsZSBub25jZQ=="
        upgrade = (
            "GET /devtools/browser/mock HTTP/1.1\r\n"
            f"Host: 127.0.0.1:{cdp.port}\r\n"
            "Upgrade: websocket\r\n"
            "Connection: Upgrade\r\n"
            f"Sec-WebSocket-Key: {key}\r\n"
            "Sec-WebSocket-Version: 13\r\n\r\n"
        ).encode("ascii")
        sock.sendall(upgrade)
        resp = b""
        while b"\r\n\r\n" not in resp:
            resp += sock.recv(4096)
        assert b"101 Switching Protocols" in resp

        def send_masked(opcode: int, payload: bytes) -> None:
            mask = b"\x12\x34\x56\x78"
            n = len(payload)
            b1 = 0x80 | opcode
            if n < 126:
                hdr = bytes([b1, 0x80 | n])
            else:
                hdr = bytes([b1, 0x80 | 126]) + n.to_bytes(2, "big")
            masked = bytes(b ^ mask[i % 4] for i, b in enumerate(payload))
            sock.sendall(hdr + mask + masked)

        def recv_frame() -> tuple[int, bytes]:
            def exact(k: int) -> bytes:
                out = b""
                while len(out) < k:
                    c = sock.recv(k - len(out))
                    if not c:
                        raise EOFError("ws eof")
                    out += c
                return out

            h = exact(2)
            op = h[0] & 0x0F
            ln = h[1] & 0x7F
            if ln == 126:
                ln = int.from_bytes(exact(2), "big")
            elif ln == 127:
                ln = int.from_bytes(exact(8), "big")
            return op, exact(ln)

        # Ping -> Pong
        send_masked(0x9, b"ping")
        op, pl = recv_frame()
        assert op == 0xA and pl == b"ping"

        def cdp_call(cid: int, method: str, params: dict[str, Any], sid: str | None = None) -> dict[str, Any]:
            msg: dict[str, Any] = {"id": cid, "method": method, "params": params}
            if sid:
                msg["sessionId"] = sid
            send_masked(0x1, json.dumps(msg).encode("utf-8"))
            while True:
                op_r, pl_r = recv_frame()
                assert op_r == 0x1
                obj = json.loads(pl_r.decode("utf-8"))
                if obj.get("id") == cid:
                    return obj

        v = cdp_call(1, "Browser.getVersion", {})
        assert "MockChrome" in v["result"]["product"]
        ctx_r = cdp_call(2, "Target.createBrowserContext", {})
        tgt_r = cdp_call(3, "Target.createTarget", {"url": "about:blank", "browserContextId": ctx_r["result"]["browserContextId"]})
        att_r = cdp_call(4, "Target.attachToTarget", {"targetId": tgt_r["result"]["targetId"], "flatten": True})
        sid = att_r["result"]["sessionId"]
        cdp_call(5, "Page.enable", {}, sid)
        cdp_call(6, "Page.navigate", {"url": target_url}, sid)
        iso = cdp_call(7, "Page.createIsolatedWorld", {"frameId": "frame-1", "worldName": "pagesift"}, sid)
        assert iso["result"]["executionContextId"] == 2
        prep = cdp_call(8, "Runtime.callFunctionOn", {"executionContextId": 2, "functionDeclaration": "function(){ __pagesift=[]; return frames; }"}, sid)
        assert prep["result"]["result"]["description"] == "Array(0)"
        ser = cdp_call(9, "Runtime.callFunctionOn", {"executionContextId": 2, "functionDeclaration": "function(o){ bodyOnly; outerHTML; }"}, sid)
        assert "Hello Mock SPA" in ser["result"]["result"]["value"]["html"]
        send_masked(0x8, b"")
    finally:
        sock.close()


def _selftest_mock_cdp_and_scrape(ctx: RunContext) -> None:
    with MockOriginServer() as origin, MockCdpServer() as cdp:
        spa_html = (
            "<html><head><title>Mock SPA</title></head>"
            "<body><div id='app'>Loading...</div>"
            "<script>document.getElementById('app').innerHTML = '<h1>Hello Mock SPA</h1><p>Rendered cleanly.</p>';</script>"
            "</body></html>"
        )
        origin.add_route("/spa", body=spa_html)
        cdp.link_origin(origin)
        _ws_client_roundtrip(cdp, origin.url("/spa"))

        # Also exercise real `pagesift scrape` using remote CDP config against MockCdpServer.
        with ctx.new_env(prefix="ps_cdp_st_") as env:
            cfg = env.write_config({"browser": {"remote": cdp.http_url}})
            res = env.run_cli(
                [
                    "scrape",
                    origin.url("/spa"),
                    "--allow-cidr",
                    "127.0.0.0/8",
                    "--engine",
                    "browser",
                    "--format",
                    "json",
                ],
                use_config=True,
                config_path=cfg,
                timeout=ctx.timeout,
            )
            assert_cli_exit(res, 0)
            payload = json.loads(res.stdout)
            assert payload["success"] is True
            md = payload["data"].get("markdown", "")
            assert "Hello Mock SPA" in md, f"Expected rendered SPA text in markdown, got: {md!r}"
            assert any(c["method"] == "Page.navigate" for c in cdp.commands)


def _selftest_serve_and_api_client(ctx: RunContext) -> None:
    with MockOriginServer() as origin:
        origin.add_route("/article", body="<html><head><title>E2E Article</title></head><body><h1>Article Title</h1><p>Body paragraph.</p></body></html>")
        with ServeProcess(
            data_dir=ctx.env.data_dir,
            bin_path=ctx.bin_path,
            allow_cidrs=["127.0.0.0/8"],
        ) as srv:
            cli = srv.client()
            hz = cli.healthz()
            assert hz.status == 200 and hz.text.strip() == "ok"

            mt = cli.metrics()
            assert mt.status == 200 and len(mt.text) > 0

            nf = cli.request("GET", "/v2/does-not-exist")
            assert_api_error(nf, "NOT_FOUND", 404)

            sc = cli.scrape(origin.url("/article"), formats=["markdown"])
            body = assert_api_ok(sc, expected_status=200)
            assert_json_has(body, "data.markdown")
            assert "Article Title" in body["data"]["markdown"]

            srv.restart()
            assert cli.healthz().text.strip() == "ok"


def _selftest_mcp_clients(ctx: RunContext) -> None:
    # 1) stdio MCP client
    with McpStdioClient(bin_path=ctx.bin_path, config_path=None) as stdio:
        init_resp = stdio.initialize()
        assert "result" in init_resp, f"MCP stdio initialize failed: {init_resp}"
        tools_resp = stdio.list_tools()
        assert "result" in tools_resp and isinstance(tools_resp["result"].get("tools"), list)
        assert len(tools_resp["result"]["tools"]) > 0

    # 2) HTTP MCP client (Legacy + Modern 2026-07-28 + DNS rebinding 403 guard)
    with McpServerProcess(bin_path=ctx.bin_path) as mcp_srv:
        legacy = McpHttpClient(mcp_srv.port, mode="legacy")
        init_r = legacy.initialize()
        assert init_r.status == 200 and legacy.session_id, f"Legacy MCP init failed: {init_r}"
        tl_r = legacy.list_tools()
        assert tl_r.status == 200 and len(tl_r.json_body["result"]["tools"]) > 0

        # DNS rebinding guard: disallowed Host header must return 403
        rebind = legacy.post_raw(
            {"jsonrpc": "2.0", "id": 99, "method": "tools/list", "params": {}},
            host_header="evil.attacker.example:3003",
        )
        assert rebind.status == 403, f"Expected 403 on bad Host header, got {rebind.status}: {rebind.text}"
        legacy.close()

        modern = McpHttpClient(mcp_srv.port, mode="modern", protocol_version="2026-07-28")
        mod_tl = modern.list_tools()
        assert mod_tl.status == 200 and len(mod_tl.json_body["result"]["tools"]) > 0


def _selftest_assertions_and_cluster(ctx: RunContext) -> None:
    assert normalize_spec_id("SPEC-R5-02(A)") == "SPEC-R5-02A"
    assert normalize_spec_id("spec_r5_02a") == "SPEC-R5-02A"

    assert_close(1.0000000001, 1.0, rel_tol=1e-9)
    assert_json_has({"a": {"b": [{"c": 123}]}}, "a.b.0.c")
    assert_no_gpu_used("ok gpu: not available: GPU disabled by PAGESIFT_GPU=off")
    assert_no_excluded_leak({"status": "ok", "features": ["mesh", "compute", "runtime"]}, "EX-01_forge")

    try:
        assert_no_excluded_leak({"endpoint": "/v2/forge", "mode": "forge"}, "EX-01_forge")
        raise AssertionError("Expected exclusion failure")
    except AssertionError:
        pass

    # Verify pure-Python BLAKE3 against standard vectors
    assert blake3_hex(b"") == "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
    assert blake3_hex(b"abc") == "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85"
    # Multi-block > 1024 bytes check
    assert len(blake3_hex(b"x" * 2500)) == 64
    assert (
        blake3_derive_key_hex(CLUSTER_TOKEN_CONTEXT, b"secret")
        == "b77d53581816e3be6ad764447c8cfdd1ead737b2c8f7cca8a0b937aee41fd482"
    )

    # Verify LocalCluster deep-merges extra_sections["cluster"] and emits derive_key token_hash
    with LocalCluster(bin_path=ctx.bin_path) as cl:
        gw = cl.add_gateway("gw1", worker_ids=["w1"])
        wk = cl.add_worker(
            "w1",
            gateways=["127.0.0.1:7700"],
            extra_sections={"cluster": {"profile": {"avail_ram_mb": 768}}},
        )
        gw_cfg = tomllib.loads(gw.config_path.read_text(encoding="utf-8"))
        wk_cfg = tomllib.loads(wk.config_path.read_text(encoding="utf-8"))
        assert wk_cfg["cluster"]["role"] == "worker"
        assert wk_cfg["cluster"]["id"] == "w1"
        assert wk_cfg["cluster"]["token"] == wk.token
        assert wk_cfg["cluster"]["gateways"] == ["127.0.0.1:7700"]
        assert wk_cfg["cluster"]["h2c"] is True
        assert wk_cfg["cluster"]["profile"]["avail_ram_mb"] == 768
        assert gw_cfg["cluster"]["workers"][0]["token_hash"] == blake3_derive_key_hex(
            CLUSTER_TOKEN_CONTEXT,
            (wk.token or "").encode("utf-8"),
        )

    # Verify listening_ports() observes a bound loopback socket owned by this process
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        s.listen(1)
        port = s.getsockname()[1]
        assert port in listening_ports(os.getpid())


CORE_SELF_TESTS: list[tuple[str, str, Any]] = [
    ("core.env_r4_toml_doctor", "R4 env isolation, TOML writer, doctor & proc_status", _selftest_env_r4_and_toml),
    ("core.mock_origin", "MockOriginServer routes, 304, redirects, 410, 429, webhook, ssrf-trap", _selftest_mock_origin),
    ("core.mock_llm", "MockLlmServer chat/completions, models, 429 Retry-After & call_count", _selftest_mock_llm),
    ("core.mock_cdp_and_scrape", "MockCdpServer HTTP /json/version, RFC6455 WS, CDP & pagesift scrape", _selftest_mock_cdp_and_scrape),
    ("core.serve_api_client", "ServeProcess healthz, metrics, 404 uniform error, scrape & restart", _selftest_serve_and_api_client),
    ("core.mcp_clients", "McpStdioClient & McpHttpClient (Legacy, Modern 2026-07-28, Host 403)", _selftest_mcp_clients),
    ("core.assertions_cluster", "Oracles, spec normalization, exclusion checks, BLAKE3 & /proc ports", _selftest_assertions_and_cluster),
]


def _run_self_tests(bin_path: Path, timeout: float, fail_fast: bool) -> int:
    print(f"Running PageSift E2E harness self-tests (bin={bin_path})...")
    passed = 0
    failed = 0
    total_start = time.monotonic()

    all_cases: list[tuple[str, str, Any]] = list(CORE_SELF_TESTS)
    for st in SELF_TEST_REGISTRY:
        all_cases.append((f"suite.{st.name}", st.description, st.fn))

    for name, desc, fn in all_cases:
        t0 = time.monotonic()
        try:
            with IsolatedEnv(bin_path=bin_path, prefix="ps_selftest_") as iso:
                ctx = RunContext(bin_path=bin_path, infra_live=False, timeout=timeout, env=iso)
                _call_with_optional_ctx(fn, ctx)
            ms = (time.monotonic() - t0) * 1000.0
            print(f"  [PASS] {name} ({ms:.1f} ms) - {desc}")
            passed += 1
        except Exception as exc:
            ms = (time.monotonic() - t0) * 1000.0
            print(f"  [FAIL] {name} ({ms:.1f} ms) - {exc}")
            failed += 1
            if fail_fast:
                break

    total_ms = (time.monotonic() - total_start) * 1000.0
    print(f"Self-test summary: {passed} passed, {failed} failed ({total_ms:.1f} ms)")
    return 0 if failed == 0 else 1


def _parse_csv(raw: str | None) -> set[str]:
    if not raw:
        return set()
    return {item.strip() for item in raw.split(",") if item.strip()}


def _filter_cases(
    cases: list[TestCase],
    *,
    tier_arg: str,
    feature_arg: str,
    spec_arg: str,
) -> list[TestCase]:
    tiers_raw = _parse_csv(tier_arg.lower())
    all_tiers = not tiers_raw or "all" in tiers_raw
    wanted_tiers: set[int] = set()
    if not all_tiers:
        for t in tiers_raw:
            try:
                wanted_tiers.add(int(t))
            except ValueError as exc:
                raise SystemExit(f"Invalid --tier value {t!r}; expected 1|2|3|4|all") from exc

    features_raw = _parse_csv(feature_arg.lower())
    all_features = not features_raw or "all" in features_raw

    specs_raw = _parse_csv(spec_arg)
    wanted_specs = {normalize_spec_id(s) for s in specs_raw}

    selected: list[TestCase] = []
    for tc in cases:
        if not all_tiers and tc.tier not in wanted_tiers:
            continue
        if not all_features and tc.feature.lower() not in features_raw:
            continue
        if wanted_specs and normalize_spec_id(tc.spec_id) not in wanted_specs:
            continue
        selected.append(tc)
    return selected


def _print_list(cases: list[TestCase], loaded_suites: list[str]) -> None:
    print(f"Discovered suite modules ({len(loaded_suites)}): {', '.join(loaded_suites) if loaded_suites else '(none)'}")
    print(f"Registered E2E tests: {len(cases)}")
    for tc in cases:
        print(f"  T{tc.tier} | {tc.feature:<10} | {tc.spec_id:<14} | {tc.test_id} - {tc.description}")


def _print_summary(results: list[TestResult], total_ms: float) -> None:
    counts = defaultdict(int)
    by_tier: dict[int, dict[str, int]] = defaultdict(lambda: defaultdict(int))
    by_feature: dict[str, dict[str, int]] = defaultdict(lambda: defaultdict(int))
    by_spec: dict[str, dict[str, int]] = defaultdict(lambda: defaultdict(int))

    for r in results:
        counts[r.status] += 1
        by_tier[r.tier][r.status] += 1
        by_feature[r.feature][r.status] += 1
        by_spec[normalize_spec_id(r.spec_id)][r.status] += 1

    print("\n=== E2E Summary ===")
    print(
        f"Total: {len(results)} | PASS: {counts['PASS']} | FAIL: {counts['FAIL']} | "
        f"SKIP: {counts['SKIP']} | Duration: {total_ms:.1f} ms"
    )
    if by_tier:
        print("\nBy Tier:")
        for tier in sorted(by_tier):
            c = by_tier[tier]
            print(f"  Tier {tier}: PASS={c['PASS']} FAIL={c['FAIL']} SKIP={c['SKIP']}")
    if by_feature:
        print("\nBy Feature:")
        for feat in sorted(by_feature):
            c = by_feature[feat]
            print(f"  {feat}: PASS={c['PASS']} FAIL={c['FAIL']} SKIP={c['SKIP']}")
    if by_spec:
        print("\nBy Spec ID:")
        for sp in sorted(by_spec):
            c = by_spec[sp]
            print(f"  {sp}: PASS={c['PASS']} FAIL={c['FAIL']} SKIP={c['SKIP']}")


def _build_pagesift() -> None:
    print("Building pagesift (`cargo build --profile quick -p pagesift`) with R4 env...")
    env = r4_env()
    # gate: need=explicit --build flag requested by user; done=none; merge=single cargo build
    res = subprocess.run(
        ["cargo", "build", "--profile", "quick", "-p", "pagesift"],
        cwd=str(_REPO_ROOT),
        env=env,
    )
    if res.returncode != 0:
        raise SystemExit(res.returncode)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="PageSift 1.8 Opaque-Box E2E Test Runner")
    parser.add_argument("--list", action="store_true", help="List matching tests without running")
    parser.add_argument("--self-test", action="store_true", help="Run harness & suite self-tests")
    parser.add_argument("--tier", default="all", help="Tier filter: 1|2|3|4|all or CSV (e.g. 1,2)")
    parser.add_argument("--feature", default="all", help="Feature filter CSV or 'all'")
    parser.add_argument("--spec", default="", help="Spec ID filter CSV (e.g. SPEC-R1-01,SPEC-R5-02A)")
    parser.add_argument("--bin", dest="bin_path", default=None, help="Explicit path to pagesift binary")
    parser.add_argument("--build", action="store_true", help="Build pagesift (--profile quick) before running")
    parser.add_argument("--skip-build", action="store_true", help="Skip cargo build (default)")
    parser.add_argument("--infra-live", action="store_true", help="Enable live SSH/Colab infra checks")
    parser.add_argument("--report-json", default=None, help="Write structured JSON report to path")
    parser.add_argument("--timeout", type=float, default=60.0, help="Per-test command timeout in seconds")
    parser.add_argument("--fail-fast", action="store_true", help="Stop immediately on first failure")
    args = parser.parse_args(argv)

    if args.build and not args.skip_build:
        _build_pagesift()

    loaded_suites = _discover_suites()
    filtered = _filter_cases(
        list(TEST_REGISTRY),
        tier_arg=args.tier,
        feature_arg=args.feature,
        spec_arg=args.spec,
    )

    if args.list:
        _print_list(filtered, loaded_suites)
        return 0

    bin_path = locate_binary(args.bin_path)

    if args.self_test:
        return _run_self_tests(bin_path, timeout=args.timeout, fail_fast=args.fail_fast)

    if not filtered:
        print(
            f"ERROR: No E2E tests matched filters (tier={args.tier!r}, feature={args.feature!r}, "
            f"spec={args.spec!r}; loaded suites={loaded_suites}).",
            file=sys.stderr,
        )
        return 2

    results: list[TestResult] = []
    t_all = time.monotonic()
    for tc in filtered:
        t0 = time.monotonic()
        status: str = "PASS"
        detail = ""
        try:
            with IsolatedEnv(bin_path=bin_path, prefix="ps_e2e_") as iso:
                ctx = RunContext(
                    bin_path=bin_path,
                    infra_live=bool(args.infra_live),
                    timeout=float(args.timeout),
                    env=iso,
                )
                _call_with_optional_ctx(tc.fn, ctx)
        except SkipTest as exc:
            status = "SKIP"
            detail = str(exc)
        except Exception as exc:
            status = "FAIL"
            detail = f"{type(exc).__name__}: {exc}"

        dur_ms = (time.monotonic() - t0) * 1000.0
        res = TestResult(
            test_id=tc.test_id,
            spec_id=tc.spec_id,
            tier=tc.tier,
            feature=tc.feature,
            status=status,  # type: ignore[arg-type]
            duration_ms=dur_ms,
            detail=detail,
        )
        results.append(res)
        tag = f"[{status}]"
        msg = f"  {tag:<6} T{tc.tier} {tc.spec_id} {tc.test_id} ({dur_ms:.1f} ms)"
        if detail:
            msg += f" — {detail}"
        print(msg)
        if status == "FAIL" and args.fail_fast:
            break

    total_ms = (time.monotonic() - t_all) * 1000.0
    _print_summary(results, total_ms)

    if args.report_json:
        report_path = Path(args.report_json)
        report_path.parent.mkdir(parents=True, exist_ok=True)
        report_payload = {
            "bin_path": str(bin_path),
            "infra_live": bool(args.infra_live),
            "total": len(results),
            "passed": sum(1 for r in results if r.status == "PASS"),
            "failed": sum(1 for r in results if r.status == "FAIL"),
            "skipped": sum(1 for r in results if r.status == "SKIP"),
            "duration_ms": round(total_ms, 2),
            "results": [r.to_dict() for r in results],
        }
        report_path.write_text(json.dumps(report_payload, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")

    failed = sum(1 for r in results if r.status == "FAIL")
    return 0 if failed == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main())
