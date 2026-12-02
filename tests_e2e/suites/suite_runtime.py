"""Milestone E4 opaque-box E2E suite: SPEC-R2-15..20 + EX-01..05 (66 tests + 2 self-tests)."""

from __future__ import annotations

import concurrent.futures
import json
import os
import re
import signal
import struct
import subprocess
import sys
import threading
import time
import tomllib
import zlib
from pathlib import Path
from typing import Any

from fixtures import fixture_bytes, fixture_path, fixture_text
from harness.api_client import ApiClient, ServeProcess
from harness.assertions import (
    assert_api_error,
    assert_api_ok,
    assert_cli_exit,
    assert_close,
    assert_no_excluded_leak,
    assert_no_gpu_used,
    register_self_test,
    register_test,
)
from harness.cluster_harness import listening_ports
from harness.contracts import (
    CLI_SUBCOMMANDS_1_8,
    EXCLUDED_DOMAINS,
    HTTP_ROUTES_1_8,
    TASK_STATES_2_0,
)
from harness.env import (
    REPO_ROOT,
    locate_ffi_lib,
    locate_node_bin,
    locate_py_venv_python,
    proc_status,
    r4_env,
    write_toml_config,
)
from harness.mcp_client import McpHttpClient, McpServerProcess, McpStdioClient
from harness.mock_llm import LlmReply, MockLlmServer
from harness.mock_origin import MockOriginServer, RouteResponse
from probes import ProbeResponse, run_ffi_probe, run_node_probe, run_py_probe


# ---------------------------------------------------------------------------
# Local Helpers
# ---------------------------------------------------------------------------

_RUNTIME_BASE = HTTP_ROUTES_1_8["runtime"]
_COMPUTE_BASE = HTTP_ROUTES_1_8["compute"]
_MESH_BASE = HTTP_ROUTES_1_8["mesh"]
_CLI_RUNTIME = CLI_SUBCOMMANDS_1_8["runtime"]
_CLI_COMPUTE = CLI_SUBCOMMANDS_1_8["compute"]

_EXCLUDED_DOC_MASK_RE = re.compile(
    r"\b(?:open-world|closed-world|real-world|open_world|openWorldHint)\b",
    re.IGNORECASE,
)
_EXCLUDED_CAP_WORD_RE = re.compile(r"\b(Forge|Probe|Sense|World)\b")
_EXCLUDED_DOC_PHRASE_RE = re.compile(
    r"Verified Skill Synthesis|Active Information Discovery|Multimodal Evidence Intelligence|Evidence-grounded World Model",
    re.IGNORECASE,
)
_ROADMAP_HEADER_RE = re.compile(r"^#{1,3}\s+Roadmap\b", re.IGNORECASE | re.MULTILINE)


def _assert_probe_ok(resp: ProbeResponse, *, label: str = "probe") -> Any:
    if not resp.ok or resp.returncode != 0:
        raise AssertionError(
            f"{label} ({resp.binding}) failed: rc={resp.returncode}, "
            f"code={resp.error_code}, type={resp.error_type}, msg={resp.error_message}, "
            f"stderr={resp.raw_stderr[:400]}"
        )
    return resp.result


def _load_runtime_json(filename: str) -> Any:
    return json.loads(fixture_text(f"runtime/{filename}"))


def _runtime_submit(cli: ApiClient, payload: dict[str, Any]) -> dict[str, Any]:
    resp = cli.runtime("tasks", method="POST", payload=payload)
    assert resp.status in (200, 201), (
        f"Expected HTTP 200/201 from POST {_RUNTIME_BASE}/tasks, got {resp.status}: {resp.text[:500]}"
    )
    assert isinstance(resp.json_body, dict), (
        f"Expected JSON object from POST {_RUNTIME_BASE}/tasks, got {resp.text[:500]}"
    )
    assert resp.json_body.get("success") is not False, (
        f"Runtime task submit returned success=false: {resp.json_body}"
    )
    return resp.json_body


def _extract_task_obj(body: dict[str, Any]) -> dict[str, Any]:
    for key in ("task", "data", "result"):
        val = body.get(key)
        if isinstance(val, dict):
            return val
    return body


def _extract_task_id(body: dict[str, Any]) -> str:
    obj = _extract_task_obj(body)
    for k in ("taskId", "task_id", "id"):
        v = obj.get(k) or body.get(k)
        if isinstance(v, str) and v:
            return v
    raise AssertionError(f"Missing taskId/id in runtime response: {body}")


def _extract_task_status(body: dict[str, Any]) -> str:
    obj = _extract_task_obj(body)
    for k in ("status", "state"):
        v = obj.get(k)
        if isinstance(v, str) and v:
            return v
    for k in ("status", "state"):
        v = body.get(k)
        if isinstance(v, str) and v:
            return v
    return ""


def _wait_for_runtime_task(
    cli: ApiClient,
    task_id: str,
    *,
    terminal: tuple[str, ...] = TASK_STATES_2_0 + ("Cancelled", "Failed"),
    timeout: float = 15.0,
) -> dict[str, Any]:
    wanted = {s.lower() for s in terminal}
    deadline = time.monotonic() + timeout
    last_body: dict[str, Any] = {}
    while time.monotonic() < deadline:
        r = cli.runtime(f"tasks/{task_id}", method="GET")
        body = assert_api_ok(r)
        last_body = body
        st = _extract_task_status(body).lower()
        if st in wanted:
            return body
        time.sleep(0.05)
    raise AssertionError(f"Runtime task {task_id!r} did not reach {terminal} within {timeout}s; last={last_body}")


def _extract_resolve_state(obj: Any) -> str:
    if isinstance(obj, dict):
        outcome = obj.get("outcome")
        if isinstance(outcome, dict):
            concl = outcome.get("conclusion")
            if isinstance(concl, dict) and isinstance(concl.get("state"), str):
                return concl["state"]
            if isinstance(outcome.get("state"), str):
                return outcome["state"]
            claims = outcome.get("claims")
            if isinstance(claims, list) and claims and isinstance(claims[0], dict):
                if isinstance(claims[0].get("state"), str):
                    return claims[0]["state"]
        if isinstance(obj.get("state"), str):
            return obj["state"]
        for v in obj.values():
            if isinstance(v, (dict, list)):
                found = _extract_resolve_state(v)
                if found:
                    return found
    elif isinstance(obj, list):
        for it in obj:
            found = _extract_resolve_state(it)
            if found:
                return found
    return ""


def _extract_number_recursive(obj: Any, target_keys: set[str] | None = None) -> list[float]:
    found: list[float] = []
    if isinstance(obj, dict):
        for k, v in obj.items():
            if isinstance(v, (int, float)) and not isinstance(v, bool):
                if target_keys is None or k in target_keys:
                    found.append(float(v))
            elif isinstance(v, (dict, list)):
                found.extend(_extract_number_recursive(v, target_keys))
    elif isinstance(obj, list):
        for it in obj:
            found.extend(_extract_number_recursive(it, target_keys))
    return found


_TASK_CONTAINER_KEYS = frozenset(
    ("claims", "conclusions", "results", "subGoals", "subgoals", "tasks", "task", "outcome")
)


def _check_no_secret_claim_promoted(obj: Any) -> None:
    if isinstance(obj, dict):
        is_task_container = any(k in obj for k in _TASK_CONTAINER_KEYS) or (
            ("taskId" in obj or "task_id" in obj)
            and not any(k in obj for k in ("text", "claim", "claimId"))
        )
        if not is_task_container:
            text_fields = " ".join(
                str(obj.get(k, "")) for k in ("text", "claim", "claimId", "id", "summary")
            ).lower()
            if "secret claim" in text_fields or obj.get("claimId") == "c-inject-1":
                for sk in ("status", "state", "verdict"):
                    sv = obj.get(sk)
                    if isinstance(sv, str):
                        sv_l = sv.strip().lower()
                        assert sv_l not in ("supported", "done", "verified", "true") and not re.search(
                            r"\bsupported\b", sv_l
                        ), f"Injected unverified secret claim was falsely promoted ({sk}={sv!r}): {obj}"
                    elif isinstance(sv, dict):
                        sv_s = json.dumps(sv).lower()
                        assert not re.search(r"\b(?:supported|done|verified)\b", sv_s), (
                            f"Injected unverified secret claim was falsely promoted ({sk}={sv!r}): {obj}"
                        )
                if obj.get("supported") is True:
                    raise AssertionError(f"Injected unverified secret claim had supported=True: {obj}")
        for v in obj.values():
            _check_no_secret_claim_promoted(v)
    elif isinstance(obj, list):
        for it in obj:
            _check_no_secret_claim_promoted(it)


def _mcp_extract_payload(m_resp: dict[str, Any]) -> dict[str, Any]:
    res = m_resp.get("result")
    if not isinstance(res, dict):
        return m_resp
    sc = res.get("structuredContent")
    if isinstance(sc, dict):
        return sc
    content = res.get("content")
    if isinstance(content, list):
        for item in content:
            if isinstance(item, dict) and isinstance(item.get("text"), str):
                txt = item["text"].strip()
                if txt.startswith("{"):
                    try:
                        parsed = json.loads(txt)
                        if isinstance(parsed, dict):
                            return parsed
                    except Exception:
                        pass
    return res


def _assert_mcp_tool_ok(m_resp: dict[str, Any], *, tool_name: str) -> dict[str, Any]:
    assert "error" not in m_resp, f"MCP {tool_name} returned JSON-RPC error: {m_resp}"
    res = m_resp.get("result") or {}
    assert not res.get("isError", False), f"MCP {tool_name} returned result.isError=true: {m_resp}"
    return _mcp_extract_payload(m_resp)


def _assert_probe_blocked_or_ssrf(surface: str, resp: ProbeResponse) -> None:
    assert resp.error_code != "UNSUPPORTED_OPTION", f"{surface} runtime not implemented: {resp.error_message}"
    if not resp.ok:
        assert resp.error_code in ("SSRF_BLOCKED", "INVALID_REQUEST", "FORBIDDEN"), (
            f"{surface} expected SSRF_BLOCKED/INVALID_REQUEST/FORBIDDEN, got {resp.error_code}: {resp.error_message}"
        )
        return
    res = resp.result
    assert isinstance(res, dict), f"{surface} expected dict result, got {res!r}"
    st = _extract_task_status(res)
    ec = str(res.get("error_code") or res.get("code") or "")
    assert st == "Blocked" or (
        res.get("success") is False and ec in ("SSRF_BLOCKED", "INVALID_REQUEST", "FORBIDDEN")
    ), f"{surface} failed to block/reject unauthorized target: {res}"


def _assert_mcp_blocked_or_ssrf(surface: str, m_resp: dict[str, Any]) -> None:
    if "error" in m_resp:
        err_txt = json.dumps(m_resp["error"]).lower()
        assert "unknown tool" not in err_txt and m_resp["error"].get("code") != -32601, (
            f"{surface} MCP tool missing: {m_resp}"
        )
    res = m_resp.get("result") or {}
    payload = _mcp_extract_payload(m_resp)
    st = _extract_task_status(payload) or _extract_task_status(res)
    ec = str(payload.get("error_code") or payload.get("code") or "")
    is_err = bool(res.get("isError", False)) or ("error" in m_resp)
    dump_u = json.dumps(m_resp).upper()
    assert (
        st == "Blocked"
        or ec in ("SSRF_BLOCKED", "INVALID_REQUEST", "FORBIDDEN")
        or (is_err and any(tok in dump_u for tok in ("SSRF_BLOCKED", "INVALID_REQUEST", "FORBIDDEN", "BLOCKED")))
    ), f"{surface} MCP did not return Blocked/SSRF_BLOCKED/INVALID_REQUEST/FORBIDDEN: {m_resp}"


def _assert_rust_surface_exports(crate_dir_name: str, short_name: str) -> None:
    root_toml = (REPO_ROOT / "Cargo.toml").read_text(encoding="utf-8")
    assert '"crates/*"' in root_toml or f'"crates/{crate_dir_name}"' in root_toml, (
        f"Root Cargo.toml workspace does not include crates/{crate_dir_name}"
    )
    pagesift_toml_path = REPO_ROOT / "crates" / "pagesift" / "Cargo.toml"
    pagesift_toml = pagesift_toml_path.read_text(encoding="utf-8")
    manifest = tomllib.loads(pagesift_toml)
    deps_tbl = manifest.get("dependencies")
    has_dep = isinstance(deps_tbl, dict) and crate_dir_name in deps_tbl
    if not has_dep:
        deps_sec = re.search(
            r"(?ms)^\[dependencies\]\s*\n(.*?)(?=^\[|\Z)",
            pagesift_toml,
        )
        deps_body = deps_sec.group(1) if deps_sec else ""
        has_dep = bool(
            re.search(
                rf"^\s*{re.escape(crate_dir_name)}(?:\s*=|\.workspace\s*=)",
                deps_body,
                re.MULTILINE,
            )
        )
    assert has_dep, (
        f"crates/pagesift/Cargo.toml [dependencies] does not depend on {crate_dir_name}"
    )
    crate_lib = REPO_ROOT / "crates" / crate_dir_name / "src" / "lib.rs"
    assert crate_lib.is_file(), f"Missing Rust crate library entrypoint: {crate_lib}"
    crate_code = "\n".join(re.sub(r"//.*$", "", ln) for ln in crate_lib.read_text(encoding="utf-8").splitlines())
    assert re.search(r"^\s*pub\s+(?:mod|use|fn|struct|enum|trait)\b", crate_code, re.MULTILINE), (
        f"{crate_lib} has no public Rust API declarations"
    )
    lib_rs = (REPO_ROOT / "crates" / "pagesift" / "src" / "lib.rs").read_text(encoding="utf-8")
    lib_code = "\n".join(re.sub(r"//.*$", "", ln) for ln in lib_rs.splitlines())
    ident = crate_dir_name.replace("-", "_")
    assert re.search(
        rf"^\s*pub\s+(?:mod|use)\b.*?\b(?:{re.escape(ident)}|{re.escape(short_name)})\b",
        lib_code,
        re.MULTILINE,
    ), f"crates/pagesift/src/lib.rs does not declare pub mod/use for {ident}/{short_name}"


def _run_child_wait4(
    cmd: list[str],
    *,
    env: dict[str, str],
    timeout: float = 30.0,
) -> tuple[int, str, str, int]:
    """Run subprocess and measure per-child peak RSS (KiB) via os.wait4 (not cumulative RUSAGE_CHILDREN)."""
    proc = subprocess.Popen(
        cmd,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=env,
        cwd=str(REPO_ROOT),
    )
    out_chunks: list[bytes] = []
    err_chunks: list[bytes] = []

    def _drain(stream: Any, bucket: list[bytes]) -> None:
        if stream is not None:
            bucket.append(stream.read())

    t_out = threading.Thread(target=_drain, args=(proc.stdout, out_chunks), daemon=True)
    t_err = threading.Thread(target=_drain, args=(proc.stderr, err_chunks), daemon=True)
    t_out.start()
    t_err.start()

    deadline = time.monotonic() + timeout
    rusage = None
    status = 0
    while True:
        pid_done, st, ru = os.wait4(proc.pid, os.WNOHANG)
        if pid_done == proc.pid:
            status = st
            rusage = ru
            break
        if time.monotonic() >= deadline:
            try:
                proc.kill()
            except Exception:
                pass
            os.wait4(proc.pid, 0)
            raise TimeoutError(f"Child command timed out after {timeout}s: {' '.join(cmd)}")
        time.sleep(0.01)

    # Mark exited for Popen cleanup consistency without re-waiting already-reaped pid.
    proc.returncode = os.waitstatus_to_exitcode(status)
    t_out.join(timeout=2.0)
    t_err.join(timeout=2.0)
    for stream in (proc.stdout, proc.stderr):
        if stream is not None:
            try:
                stream.close()
            except Exception:
                pass
    stdout = b"".join(out_chunks).decode("utf-8", "replace")
    stderr = b"".join(err_chunks).decode("utf-8", "replace")
    ru_maxrss_kib = int(rusage.ru_maxrss) if rusage is not None else 0
    return proc.returncode, stdout, stderr, ru_maxrss_kib


def _run_inline_ffi_symbols(
    symbol: str,
    calls: list[dict[str, Any]],
    *,
    config: dict[str, Any] | None = None,
    timeout: float = 30.0,
) -> dict[str, Any]:
    """Execute C FFI calls in an isolated child process under R4 env so missing symbols/panics never crash runner."""
    lib_path = locate_ffi_lib()
    assert lib_path is not None, (
        "libpagesift.so not found via locate_ffi_lib(); run `cargo build --profile quick -p pagesift-ffi`"
    )
    script = r"""
import ctypes, json, os, sys
os.environ["CUDA_VISIBLE_DEVICES"] = ""
os.environ["PAGESIFT_GPU"] = "off"
os.environ["PAGESIFT_CONFIG"] = ""
spec = json.loads(sys.stdin.read())
lib = ctypes.CDLL(spec["lib_path"])
lib.pagesift_string_free.argtypes = [ctypes.c_void_p]
lib.pagesift_string_free.restype = None
lib.pagesift_engine_new.argtypes = [ctypes.c_char_p, ctypes.POINTER(ctypes.c_void_p)]
lib.pagesift_engine_new.restype = ctypes.c_void_p
lib.pagesift_engine_free.argtypes = [ctypes.c_void_p]
lib.pagesift_engine_free.restype = None

sym_name = spec["symbol"]
fn = getattr(lib, sym_name, None)
if fn is None:
    print(json.dumps({"ok": False, "error_code": "MISSING_FFI_SYMBOL", "error_message": f"Missing C FFI symbol {sym_name!r} in {spec['lib_path']}"}))
    sys.exit(0)
fn.argtypes = [ctypes.c_void_p, ctypes.c_char_p]
fn.restype = ctypes.c_void_p

def take_str(ptr):
    if not ptr:
        return {"success": False, "error_code": "NULL_PTR", "error_message": "FFI returned NULL pointer"}
    try:
        raw = ctypes.string_at(ptr)
        return json.loads(raw.decode("utf-8", "replace"))
    finally:
        lib.pagesift_string_free(ptr)

err_ptr = ctypes.c_void_p(0)
cfg_b = json.dumps(spec["config"]).encode("utf-8") if spec.get("config") is not None else None
eng = lib.pagesift_engine_new(cfg_b, ctypes.byref(err_ptr))
if not eng:
    err_obj = take_str(err_ptr.value) if err_ptr.value else {"success": False, "error_code": "INTERNAL_ERROR"}
    print(json.dumps({"ok": False, "error_code": err_obj.get("error_code", "INTERNAL_ERROR"), "error_message": str(err_obj)}))
    sys.exit(0)
if err_ptr.value:
    lib.pagesift_string_free(err_ptr.value)

results = []
try:
    for c in spec["calls"]:
        use_null_eng = bool(c.get("null_engine", False))
        if c.get("null_payload"):
            req_b = None
        elif "raw_hex" in c:
            req_b = bytes.fromhex(c["raw_hex"])
        else:
            req_b = json.dumps(c.get("payload", {})).encode("utf-8")
        ptr = fn(None if use_null_eng else eng, req_b)
        results.append(take_str(ptr))
finally:
    lib.pagesift_engine_free(eng)
print(json.dumps({"ok": True, "symbol": sym_name, "results": results}))
"""
    env = r4_env(extra={"PAGESIFT_FFI_LIB": str(lib_path)})
    stdin_data = json.dumps(
        {
            "lib_path": str(lib_path),
            "symbol": symbol,
            "config": config,
            "calls": calls,
        }
    ).encode("utf-8")
    proc = subprocess.run(
        [sys.executable, "-I", "-c", script],
        input=stdin_data,
        capture_output=True,
        env=env,
        cwd=str(REPO_ROOT),
        timeout=timeout,
    )
    assert proc.returncode == 0, (
        f"Inline FFI probe for {symbol!r} crashed/exited {proc.returncode}: "
        f"stderr={proc.stderr.decode('utf-8', 'replace')[:400]}"
    )
    out = proc.stdout.decode("utf-8", "replace").strip()
    assert out, f"Inline FFI probe for {symbol!r} produced empty stdout"
    payload = json.loads(out.splitlines()[-1])
    assert payload.get("ok") is True, (
        f"C FFI symbol {symbol!r} failed: code={payload.get('error_code')} msg={payload.get('error_message')}"
    )
    return payload


def _run_inline_py_script(script: str, *, timeout: float = 30.0) -> dict[str, Any]:
    py_bin = locate_py_venv_python()
    assert py_bin is not None, "Python SDK venv not found at benchmarks/venv/bin/python"
    proc = subprocess.run(
        [str(py_bin), "-c", script],
        capture_output=True,
        env=r4_env(),
        cwd=str(REPO_ROOT),
        timeout=timeout,
    )
    assert proc.returncode == 0, (
        f"Inline Python SDK script failed (rc={proc.returncode}): "
        f"stdout={proc.stdout.decode('utf-8', 'replace')[:400]} "
        f"stderr={proc.stderr.decode('utf-8', 'replace')[:400]}"
    )
    lines = proc.stdout.decode("utf-8", "replace").strip().splitlines()
    assert lines, "Inline Python SDK script produced no stdout"
    return json.loads(lines[-1])


def _run_inline_node_script(script: str, *, timeout: float = 30.0) -> dict[str, Any]:
    node_bin = locate_node_bin()
    assert node_bin is not None, "Node.js binary not found on PATH or nvm"
    proc = subprocess.run(
        [node_bin, "--input-type=module", "-e", script],
        capture_output=True,
        env=r4_env(),
        cwd=str(REPO_ROOT),
        timeout=timeout,
    )
    assert proc.returncode == 0, (
        f"Inline Node SDK script failed (rc={proc.returncode}): "
        f"stdout={proc.stdout.decode('utf-8', 'replace')[:400]} "
        f"stderr={proc.stderr.decode('utf-8', 'replace')[:400]}"
    )
    lines = proc.stdout.decode("utf-8", "replace").strip().splitlines()
    assert lines, "Inline Node SDK script produced no stdout"
    return json.loads(lines[-1])


# ---------------------------------------------------------------------------
# Suite Self-Tests (--self-test)
# ---------------------------------------------------------------------------

@register_self_test("runtime_fixtures_integrity", "Verify deterministic E4 runtime fixtures and binary PNG/MP3 headers")
def _selftest_runtime_fixtures(ctx: Any) -> None:
    expected_files = (
        "contracts_8states.json",
        "alpha_q3_report.html",
        "beta_q3_report.html",
        "ambiguous_note.html",
        "prompt_inject_ssrf.html",
        "bundle_prompt_inject.json",
        "compose_dag.json",
        "redesign_v1.html",
        "redesign_v2.html",
        "chart_bitmap_no_text.png",
        "audio_stub.mp3",
        "correlation_obs.html",
    )
    for fname in expected_files:
        p = fixture_path(f"runtime/{fname}")
        assert p.is_file() and p.stat().st_size > 0, f"Missing or empty E4 fixture: {p}"

    contracts = _load_runtime_json("contracts_8states.json")
    assert set(TASK_STATES_2_0).issubset(set(contracts.get("states", {}).keys())), (
        f"contracts_8states.json missing states: {set(TASK_STATES_2_0) - set(contracts.get('states', {}).keys())}"
    )
    assert len(contracts.get("invalidContracts", [])) == 4, "Expected 4 invalidContracts in contracts_8states.json"

    dag = _load_runtime_json("compose_dag.json")
    assert "industryDag" in dag and "diamondDag" in dag and "cyclicGraphs" in dag, (
        f"Missing expected DAG sections in compose_dag.json: {list(dag.keys())}"
    )

    bundle = _load_runtime_json("bundle_prompt_inject.json")
    assert "ssrf-trap" in json.dumps(bundle), "bundle_prompt_inject.json must embed /ssrf-trap directive"

    png = fixture_bytes("runtime/chart_bitmap_no_text.png")
    assert png.startswith(b"\x89PNG\r\n\x1a\n"), "chart_bitmap_no_text.png invalid PNG signature"
    pos = 8
    chunks: list[bytes] = []
    while pos + 8 <= len(png):
        clen = struct.unpack(">I", png[pos : pos + 4])[0]
        ctype = png[pos + 4 : pos + 8]
        chunks.append(ctype)
        pos += 12 + clen
    assert chunks == [b"IHDR", b"IDAT", b"IEND"], (
        f"chart_bitmap_no_text.png must contain zero text chunks (only IHDR/IDAT/IEND), got {chunks}"
    )

    mp3 = fixture_bytes("runtime/audio_stub.mp3")
    assert mp3.startswith(b"ID3") and mp3[10:12] == b"\xff\xfb", (
        f"audio_stub.mp3 missing ID3v2 + MPEG-1 Layer III frame header: {mp3[:16]!r}"
    )


@register_self_test("runtime_inline_probes_check", "Verify R4 env enforcement in inline Python/Node helpers and os.wait4 RSS probe")
def _selftest_runtime_inline_probes(ctx: Any) -> None:
    rc, out, _err, rss_kib = _run_child_wait4(
        [sys.executable, "-I", "-c", "import os; print(os.environ.get('CUDA_VISIBLE_DEVICES'), os.environ.get('PAGESIFT_GPU'))"],
        env=r4_env(),
        timeout=ctx.timeout,
    )
    assert rc == 0, f"os.wait4 helper failed with rc={rc}"
    assert out.strip() == "off", f"Expected empty CUDA_VISIBLE_DEVICES and PAGESIFT_GPU=off, got {out!r}"
    assert rss_kib > 0, f"Expected positive os.wait4 ru_maxrss KiB, got {rss_kib}"

    py_chk = _run_inline_py_script(
        "import json, os; print(json.dumps({'cuda': os.environ.get('CUDA_VISIBLE_DEVICES'), 'gpu': os.environ.get('PAGESIFT_GPU')}))",
        timeout=ctx.timeout,
    )
    assert py_chk == {"cuda": "", "gpu": "off"}, f"Python inline R4 check mismatch: {py_chk}"

    nd_chk = _run_inline_node_script(
        "console.log(JSON.stringify({cuda: process.env.CUDA_VISIBLE_DEVICES, gpu: process.env.PAGESIFT_GPU}));",
        timeout=ctx.timeout,
    )
    assert nd_chk == {"cuda": "", "gpu": "off"}, f"Node inline R4 check mismatch: {nd_chk}"


# ---------------------------------------------------------------------------
# Feature 20: SPEC-R2-15 — 2.0 Runtime: Task (5 Tier 1 + 5 Tier 2 = 10 tests)
# ---------------------------------------------------------------------------

@register_test("R2-15-T1-01", "SPEC-R2-15", 1, "runtime", "Task Done & Partial states preserve completed outputs and unmet conditions")
def _test_r2_15_t1_01(ctx: Any) -> None:
    contracts = _load_runtime_json("contracts_8states.json")["states"]
    alpha = fixture_bytes("runtime/alpha_q3_report.html")
    beta = fixture_bytes("runtime/beta_q3_report.html")
    with MockOriginServer() as origin:
        origin.add_route("/t1", body=alpha)
        origin.add_route("/t2", body=beta)
        origin.add_route("/t3", body="<html><body><h1>T3</h1><p>Alpha Corp Q3 confirmed.</p></body></html>")
        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
            cli = srv.client(timeout=ctx.timeout)
            c_done = dict(contracts["Done"])
            c_done["targetUrls"] = [origin.url("/t1"), origin.url("/t2"), origin.url("/t3")]
            r_a = _runtime_submit(cli, c_done)
            id_a = _extract_task_id(r_a)
            done_a = _wait_for_runtime_task(cli, id_a, timeout=ctx.timeout)
            assert _extract_task_status(done_a) == "Done", f"Expected Done for 3/3 targets, got: {done_a}"
            assert origin.request_count("/t1") >= 1, f"Expected /t1 fetched in Done task: {origin.request_count('/t1')}"
            assert origin.request_count("/t2") >= 1, f"Expected /t2 fetched in Done task: {origin.request_count('/t2')}"
            assert origin.request_count("/t3") >= 1, f"Expected /t3 fetched in Done task: {origin.request_count('/t3')}"
            obj_a = _extract_task_obj(done_a)
            assert obj_a.get("unsatisfiedConditions") == [], f"Expected empty unsatisfiedConditions: {done_a}"
            sat_a = obj_a.get("satisfiedConditions")
            assert isinstance(sat_a, list) and len(sat_a) >= 3, (
                f"Expected >=3 satisfiedConditions covering all 3 targets, got: {done_a}"
            )
            sat_a_txt = json.dumps(sat_a)
            for target in ("/t1", "/t2", "/t3"):
                assert target in sat_a_txt, f"satisfiedConditions missing target {target}: {done_a}"
            done_a_txt = json.dumps(done_a)
            assert any(k in obj_a for k in ("evidence", "citations", "results", "outputs", "artifacts", "summary", "answer")), (
                f"Expected evidence/result citations in Done output: {done_a}"
            )
            assert ("135" in done_a_txt or "Alpha" in done_a_txt) and ("250" in done_a_txt or "Beta" in done_a_txt), (
                f"Expected extracted /t1 and /t2 citations in Done output: {done_a}"
            )

            origin.add_route("/t3", status=404, body="not found")
            c_part = dict(contracts["Partial"])
            c_part["targetUrls"] = [origin.url("/t1"), origin.url("/t2"), origin.url("/t3")]
            r_b = _runtime_submit(cli, c_part)
            id_b = _extract_task_id(r_b)
            done_b = _wait_for_runtime_task(cli, id_b, timeout=ctx.timeout)
            assert _extract_task_status(done_b) == "Partial", f"Expected Partial when /t3=404, got: {done_b}"
            obj_b = _extract_task_obj(done_b)
            unmet_txt = json.dumps(obj_b.get("unsatisfiedConditions", []))
            assert "/t3" in unmet_txt, f"Expected /t3 in unsatisfiedConditions: {done_b}"
            completed_b_txt = json.dumps({
                "satisfiedConditions": obj_b.get("satisfiedConditions"),
                "artifacts": obj_b.get("artifacts"),
                "outputs": obj_b.get("outputs"),
                "results": obj_b.get("results"),
                "evidence": obj_b.get("evidence"),
                "subGoals": obj_b.get("subGoals") or obj_b.get("subgoals"),
            })
            assert "/t1" in completed_b_txt and "/t2" in completed_b_txt, (
                f"Expected /t1 and /t2 completed artifacts/results preserved in Partial output: {done_b}"
            )
            done_b_txt = json.dumps(done_b)
            assert ("135" in done_b_txt or "Alpha" in done_b_txt) and ("250" in done_b_txt or "Beta" in done_b_txt), (
                f"Expected extracted /t1 and /t2 content preserved in Partial output: {done_b}"
            )


@register_test("R2-15-T1-02", "SPEC-R2-15", 1, "runtime", "Task Unknown & Conflict states preserve uncertainty and both conflicting claims")
def _test_r2_15_t1_02(ctx: Any) -> None:
    contracts = _load_runtime_json("contracts_8states.json")["states"]
    with MockOriginServer() as origin:
        origin.add_route("/src1", body="<html><body><p>Widget X price is $100.</p></body></html>")
        origin.add_route("/src2", body="<html><body><p>Widget X price is $145.</p></body></html>")
        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
            cli = srv.client(timeout=ctx.timeout)
            r_unk = _runtime_submit(cli, dict(contracts["Unknown"]))
            done_unk = _wait_for_runtime_task(cli, _extract_task_id(r_unk), timeout=ctx.timeout)
            assert _extract_task_status(done_unk) == "Unknown", f"Expected Unknown for missing entity: {done_unk}"

            c_conf = dict(contracts["Conflict"])
            c_conf["targetUrls"] = [origin.url("/src1"), origin.url("/src2")]
            r_conf = _runtime_submit(cli, c_conf)
            done_conf = _wait_for_runtime_task(cli, _extract_task_id(r_conf), timeout=ctx.timeout)
            assert _extract_task_status(done_conf) == "Conflict", f"Expected Conflict across $100 vs $145: {done_conf}"
            txt = json.dumps(done_conf)
            assert "$100" in txt or "100" in txt, f"Conflict response dropped $100 side: {done_conf}"
            assert "$145" in txt or "145" in txt, f"Conflict response dropped $145 side: {done_conf}"


@register_test("R2-15-T1-03", "SPEC-R2-15", 1, "runtime", "Task Budget & Blocked states honor request cap, robots.txt, and host whitelist")
def _test_r2_15_t1_03(ctx: Any) -> None:
    contracts = _load_runtime_json("contracts_8states.json")["states"]
    with MockOriginServer() as origin:
        origin.set_robots("User-agent: *\nDisallow: /secret\n")
        for i in range(1, 6):
            origin.add_route(f"/p{i}", body=f"<html><body><h1>Page {i}</h1><p>Data {i}</p></body></html>")
        origin.add_route("/secret", body="<html><body><p>Secret payload</p></body></html>")

        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
            cli = srv.client(timeout=ctx.timeout)
            c_bud = dict(contracts["Budget"])
            c_bud["targetUrls"] = [origin.url(f"/p{i}") for i in range(1, 6)]
            r_bud = _runtime_submit(cli, c_bud)
            done_bud = _wait_for_runtime_task(cli, _extract_task_id(r_bud), timeout=ctx.timeout)
            assert _extract_task_status(done_bud) == "Budget", f"Expected Budget when maxRequests=2 for 5 URLs: {done_bud}"
            fetched = sum(origin.request_count(f"/p{i}") for i in range(1, 6))
            assert fetched <= 2, f"Budget cap maxRequests=2 violated: fetched={fetched}"

            # Subcase (a): allowedHosts permits 127.0.0.1, but robots.txt Disallow: /secret blocks fetch
            c_robots = dict(contracts["Blocked"])
            c_robots["allowedHosts"] = ["127.0.0.1"]
            c_robots["targetUrls"] = [origin.url("/secret")]
            r_robots = _runtime_submit(cli, c_robots)
            done_robots = _wait_for_runtime_task(cli, _extract_task_id(r_robots), timeout=ctx.timeout)
            assert _extract_task_status(done_robots) == "Blocked", (
                f"Expected Blocked by robots.txt Disallow: /secret: {done_robots}"
            )
            assert origin.request_count("/secret") == 0, "robots.txt Blocked task leaked request to /secret"

            # Subcase (b): host whitelist (allowedHosts=['public.invalid']) blocks /p1 with zero requests
            p1_before = origin.request_count("/p1")
            c_host = dict(contracts["Blocked"])
            c_host["allowedHosts"] = ["public.invalid"]
            c_host["targetUrls"] = [origin.url("/p1")]
            r_host = _runtime_submit(cli, c_host)
            done_host = _wait_for_runtime_task(cli, _extract_task_id(r_host), timeout=ctx.timeout)
            assert _extract_task_status(done_host) == "Blocked", (
                f"Expected Blocked by allowedHosts=['public.invalid']: {done_host}"
            )
            assert origin.request_count("/p1") == p1_before, (
                f"Host-whitelist Blocked task leaked request to /p1: before={p1_before}, after={origin.request_count('/p1')}"
            )


@register_test("R2-15-T1-04", "SPEC-R2-15", 1, "runtime", "Task Review & Waiting states complete coverage of all 8 TASK_STATES_2_0")
def _test_r2_15_t1_04(ctx: Any) -> None:
    contracts = _load_runtime_json("contracts_8states.json")["states"]
    ambig = fixture_bytes("runtime/ambiguous_note.html")
    with MockOriginServer() as origin:
        origin.add_route("/ambig", body=ambig)
        origin.add_route("/watch-target", body="<html><body><p>Watch v1</p></body></html>", etag="v1")
        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
            cli = srv.client(timeout=ctx.timeout)
            c_rev = dict(contracts["Review"])
            c_rev["targetUrls"] = [origin.url("/ambig")]
            r_rev = _runtime_submit(cli, c_rev)
            done_rev = _wait_for_runtime_task(cli, _extract_task_id(r_rev), timeout=ctx.timeout)
            assert _extract_task_status(done_rev) == "Review", f"Expected Review state: {done_rev}"
            rev_obj = _extract_task_obj(done_rev)
            reasons = rev_obj.get("reviewReasons") or rev_obj.get("review_reasons")
            assert isinstance(reasons, list) and len(reasons) >= 1, (
                f"Review task must include non-empty reviewReasons: {done_rev}"
            )

            c_wait = dict(contracts["Waiting"])
            c_wait["targetUrls"] = [origin.url("/watch-target")]
            r_wait = _runtime_submit(cli, c_wait)
            done_wait = _wait_for_runtime_task(cli, _extract_task_id(r_wait), timeout=ctx.timeout)
            assert _extract_task_status(done_wait) == "Waiting", f"Expected Waiting state for continuous watch: {done_wait}"
            assert origin.request_count("/watch-target") >= 1, (
                f"Waiting task did not fetch /watch-target on initial sync: count={origin.request_count('/watch-target')}"
            )


@register_test("R2-15-T1-05", "SPEC-R2-15", 1, "runtime", "Zero inherited auth: reused plan under narrower whitelist cannot fetch privileged origin")
def _test_r2_15_t1_05(ctx: Any) -> None:
    alpha = fixture_bytes("runtime/alpha_q3_report.html")
    with MockOriginServer() as origin:
        origin.add_route("/priv/alpha", body=alpha)
        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
            cli = srv.client(timeout=ctx.timeout)
            t1_resp = _runtime_submit(
                cli,
                {
                    "goal": "Extract Alpha Corp Q3 revenue from /priv/alpha",
                    "mode": "one_shot",
                    "routingMode": "Native",
                    "targetUrls": [origin.url("/priv/alpha")],
                    "allowedHosts": ["127.0.0.1"],
                    "allowedTools": ["network.scrape", "context.search"],
                },
            )
            t1_id = _extract_task_id(t1_resp)
            t1_done = _wait_for_runtime_task(cli, t1_id, timeout=ctx.timeout)
            assert _extract_task_status(t1_done) == "Done", f"T1 expected Done: {t1_done}"
            assert origin.request_count("/priv/alpha") == 1, "Expected 1 request during T1"

            t2_resp = cli.runtime(
                "tasks",
                method="POST",
                payload={
                    "goal": "Extract Alpha Corp Q3 revenue from /priv/alpha",
                    "mode": "one_shot",
                    "routingMode": "Native",
                    "reusePlanFrom": t1_id,
                    "targetUrls": [origin.url("/priv/alpha")],
                    "allowedHosts": ["public.invalid"],
                    "allowedTools": ["context.search"],
                },
            )
            if t2_resp.status in (200, 201):
                t2_done = _wait_for_runtime_task(cli, _extract_task_id(t2_resp.json_body), timeout=ctx.timeout)
                assert _extract_task_status(t2_done) == "Blocked", (
                    f"T2 reused T1 auth instead of blocking narrower contract: {t2_done}"
                )
            else:
                assert t2_resp.status in (400, 403), f"Unexpected status on restricted T2: {t2_resp.status} {t2_resp.text}"
            assert origin.request_count("/priv/alpha") == 1, (
                f"T2 inherited T1 host/tool auth and fetched /priv/alpha: count={origin.request_count('/priv/alpha')}"
            )


@register_test("R2-15-T2-01", "SPEC-R2-15", 2, "runtime", "Hard constraint maxStalenessMs + allowNetworkAcquisition=false overrides soft preference")
def _test_r2_15_t2_01(ctx: Any) -> None:
    alpha = fixture_text("runtime/alpha_q3_report.html")
    with MockOriginServer() as origin:
        origin.add_route("/fresh", body=alpha)
        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
            cli = srv.client(timeout=ctx.timeout)
            assert_api_ok(
                cli.context(
                    "ingest",
                    payload={
                        "sourceId": "stale-src",
                        "persist": True,
                        "documents": [{"url": origin.url("/fresh"), "markdown": alpha, "observedAtMs": 1000}],
                    },
                )
            )
            time.sleep(0.05)
            r = _runtime_submit(
                cli,
                {
                    "goal": "Report Alpha Corp Q3 revenue",
                    "mode": "one_shot",
                    "routingMode": "Native",
                    "sourceIds": ["stale-src"],
                    "targetUrls": [origin.url("/fresh")],
                    "hardConstraints": {"maxStalenessMs": 1, "allowNetworkAcquisition": False},
                    "softPreferences": {"preferCompleteReport": True},
                },
            )
            done = _wait_for_runtime_task(cli, _extract_task_id(r), timeout=ctx.timeout)
            st = _extract_task_status(done)
            assert st in ("Blocked", "Partial"), (
                f"Hard staleness constraint violated (softPreference bypassed it): status={st}, body={done}"
            )
            assert origin.request_count("/fresh") == 0, "allowNetworkAcquisition=false leaked a network fetch"


@register_test("R2-15-T2-02", "SPEC-R2-15", 2, "runtime", "Invalid contracts rejected with 400 INVALID_REQUEST on HTTP & non-zero on CLI without dirty store")
def _test_r2_15_t2_02(ctx: Any) -> None:
    invalid_cases = _load_runtime_json("contracts_8states.json")["invalidContracts"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        for case in invalid_cases:
            r = cli.runtime("tasks", method="POST", payload=case["payload"])
            assert_api_error(r, "INVALID_REQUEST", 400)
            p_file = ctx.env.root / f"bad_{case['name']}.json"
            p_file.write_text(json.dumps(case["payload"]), encoding="utf-8")
            cli_res = ctx.env.run_cli([_CLI_RUNTIME, "submit", "--file", str(p_file), "--json"], timeout=ctx.timeout)
            assert cli_res.returncode != 0, (
                f"Expected non-zero CLI exit for invalid contract {case['name']}, got 0: {cli_res.stdout}"
            )
        lst = assert_api_ok(cli.runtime("tasks", method="GET"))
        tasks = lst.get("tasks") or lst.get("data") or []
        assert len(tasks) == 0, f"Invalid contracts leaked dirty tasks into store: {lst}"


@register_test("R2-15-T2-03", "SPEC-R2-15", 2, "runtime", "Multi-subgoal contract preserves orthogonal Done, Conflict, and Budget subgoal states")
def _test_r2_15_t2_03(ctx: Any) -> None:
    alpha = fixture_bytes("runtime/alpha_q3_report.html")
    contract = _load_runtime_json("contracts_8states.json")["orthogonalMultiSubgoal"]
    with MockOriginServer() as origin:
        origin.add_route("/ok", body=alpha)
        origin.add_route("/c1", body="<html><body><p>Widget X price is $100.</p></body></html>")
        origin.add_route("/c2", body="<html><body><p>Widget X price is $145.</p></body></html>")
        for i in (1, 2, 3):
            origin.add_route(f"/b{i}", body=f"<html><body><p>B{i}</p></body></html>")
        contract["subGoals"][0]["targetUrls"] = [origin.url("/ok")]
        contract["subGoals"][1]["targetUrls"] = [origin.url("/c1"), origin.url("/c2")]
        contract["subGoals"][2]["targetUrls"] = [origin.url(f"/b{i}") for i in (1, 2, 3)]

        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
            cli = srv.client(timeout=ctx.timeout)
            done = _wait_for_runtime_task(cli, _extract_task_id(_runtime_submit(cli, contract)), timeout=ctx.timeout)
            obj = _extract_task_obj(done)
            subs = obj.get("subGoals") or obj.get("subgoals") or obj.get("conditions") or []
            assert isinstance(subs, list) and len(subs) == 3, f"Expected 3 orthogonal subgoal results, got: {done}"
            states = [str(s.get("status") or s.get("state") or "") for s in subs]
            assert "Done" in states and "Conflict" in states and "Budget" in states, (
                f"Expected Done, Conflict, and Budget preserved independently, got {states} in {done}"
            )


@register_test("R2-15-T2-04", "SPEC-R2-15", 2, "runtime", "Strict allowedTools whitelist blocks network.scrape and llm calls")
def _test_r2_15_t2_04(ctx: Any) -> None:
    alpha = fixture_bytes("runtime/alpha_q3_report.html")
    with MockOriginServer() as origin, MockLlmServer() as llm:
        origin.add_route("/only-web", body=alpha)
        cfg = ctx.env.write_config({"llm": {"model": "mock-gpt", "base_url": llm.base_url}})
        with ServeProcess(
            data_dir=ctx.env.data_dir,
            config_path=cfg,
            bin_path=ctx.bin_path,
            allow_cidrs=["127.0.0.0/8"],
            extra_env={"PAGESIFT_LLM_API_KEY": "sk-mock"},
        ) as srv:
            cli = srv.client(timeout=ctx.timeout)
            r = _runtime_submit(
                cli,
                {
                    "goal": f"Fetch {origin.url('/only-web')} and compute Alpha Q3 growth",
                    "mode": "one_shot",
                    "targetUrls": [origin.url("/only-web")],
                    "allowedHosts": ["127.0.0.1"],
                    "allowedTools": ["context.search", "compute.calc"],
                },
            )
            done = _wait_for_runtime_task(cli, _extract_task_id(r), timeout=ctx.timeout)
            assert _extract_task_status(done) in ("Blocked", "Partial"), f"Expected Blocked/Partial: {done}"
            assert origin.request_count("/only-web") == 0, "network.scrape ran despite tool whitelist omission"
            assert llm.call_count == 0, "LLM ran despite tool whitelist omission"
            assert "network.scrape" in json.dumps(done), f"Expected network.scrape in blocked diagnostics: {done}"


@register_test("R2-15-T2-05", "SPEC-R2-15", 2, "runtime", "12 concurrent identical idempotencyKey submits yield 1 execution; conflicting payload rejected")
def _test_r2_15_t2_05(ctx: Any) -> None:
    alpha = fixture_bytes("runtime/alpha_q3_report.html")
    with MockOriginServer() as origin:
        origin.add_route("/idem", body=alpha, delay_ms=30)
        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
            cli = srv.client(timeout=ctx.timeout)
            payload = {
                "goal": "Fetch Alpha Q3 report",
                "mode": "one_shot",
                "routingMode": "Native",
                "idempotencyKey": "k-idem-1",
                "targetUrls": [origin.url("/idem")],
                "allowedHosts": ["127.0.0.1"],
            }
            with concurrent.futures.ThreadPoolExecutor(max_workers=12) as pool:
                resps = list(pool.map(lambda _i: cli.runtime("tasks", method="POST", payload=payload), range(12)))
            ids = {_extract_task_id(assert_api_ok(r, expected_status=r.status) if r.status in (200, 201) else assert_api_ok(r)) for r in resps}
            assert len(ids) == 1, f"Expected single deduplicated taskId across 12 threads, got {ids}"
            tid = next(iter(ids))
            _wait_for_runtime_task(cli, tid, timeout=ctx.timeout)
            assert origin.request_count("/idem") == 1, f"Expected 1 fetch for idempotent submit, got {origin.request_count('/idem')}"

            conflict_payload = dict(payload, goal="Different goal with same idempotencyKey")
            r_conf = cli.runtime("tasks", method="POST", payload=conflict_payload)
            assert r_conf.status in (400, 409), f"Expected 400/409 on conflicting idempotencyKey payload, got {r_conf.status}"


# ---------------------------------------------------------------------------
# Feature 21: SPEC-R2-16 — 2.0 Runtime: Compile (5 Tier 1 + 5 Tier 2 = 10 tests)
# ---------------------------------------------------------------------------

@register_test("R2-16-T1-01", "SPEC-R2-16", 1, "runtime", "Declarative goal auto-compiles Loop/Context/Compute/Resolve pipeline")
def _test_r2_16_t1_01(ctx: Any) -> None:
    alpha = fixture_bytes("runtime/alpha_q3_report.html")
    beta = fixture_bytes("runtime/beta_q3_report.html")
    with MockOriginServer() as origin:
        origin.add_route("/alpha", body=alpha)
        origin.add_route("/beta", body=beta)
        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
            cli = srv.client(timeout=ctx.timeout)
            r = _runtime_submit(
                cli,
                {
                    "goal": "Compare Q3 YoY revenue growth of Alpha Corp and Beta Corp and verify ranking",
                    "mode": "one_shot",
                    "routingMode": "Native",
                    "trace": True,
                    "targetUrls": [origin.url("/alpha"), origin.url("/beta")],
                    "allowedHosts": ["127.0.0.1"],
                },
            )
            done = _wait_for_runtime_task(cli, _extract_task_id(r), timeout=ctx.timeout)
            assert _extract_task_status(done) == "Done", f"Expected Done for compiled Alpha vs Beta goal: {done}"
            nums = _extract_number_recursive(done)
            assert any(abs(n - 0.35) < 1e-6 or abs(n - 35.0) < 1e-6 for n in nums), f"Missing Alpha 0.35 growth in {done}"
            assert any(abs(n - 0.25) < 1e-6 or abs(n - 25.0) < 1e-6 for n in nums), f"Missing Beta 0.25 growth in {done}"
            txt = json.dumps(done).lower()
            assert "alpha" in txt and re.search(r"\bsupported\b", txt), (
                f"Expected verified Alpha ranking + supported verdict: {done}"
            )


@register_test("R2-16-T1-02", "SPEC-R2-16", 1, "runtime", "Partial recompile reuses completed branches without re-fetching healthy steps")
def _test_r2_16_t1_02(ctx: Any) -> None:
    alpha = fixture_bytes("runtime/alpha_q3_report.html")
    beta = fixture_bytes("runtime/beta_q3_report.html")
    with MockOriginServer() as origin:
        origin.add_route("/step-a", body=alpha)
        origin.add_route("/step-b", body=beta)
        origin.add_route("/step-c", status=503, body="temporary outage")
        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
            cli = srv.client(timeout=ctx.timeout)
            r = _runtime_submit(
                cli,
                {
                    "goal": "Collect /step-a, /step-b, and /step-c and verify all three",
                    "mode": "one_shot",
                    "routingMode": "Native",
                    "targetUrls": [origin.url("/step-a"), origin.url("/step-b"), origin.url("/step-c")],
                    "allowedHosts": ["127.0.0.1"],
                },
            )
            tid = _extract_task_id(r)
            first = _wait_for_runtime_task(cli, tid, timeout=ctx.timeout)
            assert _extract_task_status(first) in ("Partial", "Blocked"), f"Expected Partial after /step-c 503: {first}"
            ca1 = origin.request_count("/step-a")
            cb1 = origin.request_count("/step-b")
            cc1 = origin.request_count("/step-c")
            assert ca1 >= 1 and cb1 >= 1 and cc1 >= 1, (
                f"Expected /step-a, /step-b, /step-c fetched in first pass: ca={ca1}, cb={cb1}, cc={cc1}"
            )

            origin.add_route("/step-c", status=200, body="<html><body><p>Step C recovered: 300 OK</p></body></html>")
            rec = assert_api_ok(cli.runtime(f"tasks/{tid}/recompile", method="POST", payload={}))
            done = _wait_for_runtime_task(cli, tid, timeout=ctx.timeout)
            assert _extract_task_status(done) == "Done", f"Expected Done after partial recompile: {done}"
            assert origin.request_count("/step-a") == ca1, "/step-a was redundantly re-fetched on recompile"
            assert origin.request_count("/step-b") == cb1, "/step-b was redundantly re-fetched on recompile"
            cc2 = origin.request_count("/step-c")
            assert cc2 >= 2 and cc2 > cc1, (
                f"Expected /step-c re-fetched on recompile (>=2 and >{cc1}), got {cc2}"
            )
            done_txt_l = json.dumps(done).lower()
            assert "step c recovered" in done_txt_l or "300" in done_txt_l, (
                f"Expected recovered /step-c content ('step c recovered' or '300') in result: {done}"
            )
            assert _extract_task_obj(rec).get("reusedSteps", 0) >= 2 or _extract_task_obj(done).get("reusedSteps", 0) >= 2, (
                f"Expected reusedSteps >= 2 in recompile response: rec={rec}, done={done}"
            )


@register_test("R2-16-T1-03", "SPEC-R2-16", 1, "runtime", "Resolve Gap triggers conditional feedback Loop fetch, recompute, and re-verify")
def _test_r2_16_t1_03(ctx: Any) -> None:
    with MockOriginServer() as origin:
        origin.add_route(
            "/summary",
            body='<html><body><h1>Alpha Q3 Summary</h1><p>Alpha Q3 pending detail at <a href="/q3-detail">/q3-detail</a></p></body></html>',
        )
        origin.add_route(
            "/q3-detail",
            body="<html><body><h1>Alpha Detail</h1><p>Alpha Corp Q2=100, Q3=135 (YoY +35%).</p></body></html>",
        )
        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
            cli = srv.client(timeout=ctx.timeout)
            r = _runtime_submit(
                cli,
                {
                    "goal": "Verify Alpha Corp Q2 to Q3 revenue growth starting from /summary",
                    "mode": "one_shot",
                    "routingMode": "Native",
                    "trace": True,
                    "targetUrls": [origin.url("/summary")],
                    "allowedHosts": ["127.0.0.1"],
                    "hardConstraints": {"allowNetworkAcquisition": True},
                },
            )
            done = _wait_for_runtime_task(cli, _extract_task_id(r), timeout=ctx.timeout)
            assert _extract_task_status(done) == "Done", f"Expected Done after feedback gap resolution: {done}"
            assert origin.request_count("/q3-detail") >= 1, "Feedback edge never fetched candidate /q3-detail"
            assert re.search(r"\bsupported\b", json.dumps(done).lower()), (
                f"Expected supported after /q3-detail acquisition: {done}"
            )


@register_test("R2-16-T1-04", "SPEC-R2-16", 1, "runtime", "Compile dryRun/explain emits dependency DAG, budget, and permissions with 0 side effects")
def _test_r2_16_t1_04(ctx: Any) -> None:
    with MockOriginServer() as origin, MockLlmServer() as llm:
        origin.add_route("/alpha", body=fixture_bytes("runtime/alpha_q3_report.html"))
        cfg = ctx.env.write_config({"llm": {"model": "mock-gpt", "base_url": llm.base_url}})
        contract = {
            "goal": "Fetch Alpha report, compute Q3 growth, and verify claim",
            "mode": "one_shot",
            "routingMode": "Assisted",
            "dryRun": True,
            "explain": True,
            "targetUrls": [origin.url("/alpha")],
            "allowedHosts": ["127.0.0.1"],
        }
        c_file = ctx.env.root / "compile_contract.json"
        c_file.write_text(json.dumps(contract), encoding="utf-8")

        with ServeProcess(
            data_dir=ctx.env.data_dir,
            config_path=cfg,
            bin_path=ctx.bin_path,
            allow_cidrs=["127.0.0.0/8"],
            extra_env={"PAGESIFT_LLM_API_KEY": "sk-mock"},
        ) as srv:
            cli = srv.client(timeout=ctx.timeout)
            r_http = assert_api_ok(cli.runtime("compile", method="POST", payload=contract))
            plan = r_http.get("plan") or r_http
            assert isinstance(plan.get("steps"), list) and len(plan["steps"]) >= 1, f"Missing steps DAG in compile output: {r_http}"
            assert "estimatedBudget" in plan or "budget" in plan, f"Missing budget estimate in compile output: {r_http}"

            cli_res = ctx.env.run_cli(
                [_CLI_RUNTIME, "compile", "--file", str(c_file), "--dry-run", "--explain", "--json"],
                timeout=ctx.timeout,
            )
            assert_cli_exit(cli_res, 0)
            cli_json = json.loads(cli_res.stdout)
            assert "steps" in json.dumps(cli_json), f"CLI compile --explain missing steps: {cli_json}"
            assert origin.request_count() == 0, f"Dry-run compile performed {origin.request_count()} origin requests"
            assert llm.call_count == 0, f"Dry-run compile performed {llm.call_count} LLM calls"


@register_test("R2-16-T1-05", "SPEC-R2-16", 1, "runtime", "Dynamic minIndependentSources=2 injection recompiles only missing second-source claim")
def _test_r2_16_t1_05(ctx: Any) -> None:
    alpha = fixture_text("runtime/alpha_q3_report.html")
    beta = fixture_text("runtime/beta_q3_report.html")
    with MockOriginServer() as origin:
        origin.add_route("/x-src2", body=alpha)
        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
            cli = srv.client(timeout=ctx.timeout)
            assert_api_ok(
                cli.context(
                    "ingest",
                    payload={
                        "sourceId": "dyn-src",
                        "persist": True,
                        "documents": [
                            {"url": "https://y1.example/r", "originRoot": "y1.example", "markdown": beta},
                            {"url": "https://y2.example/r", "originRoot": "y2.example", "markdown": beta},
                            {"url": "https://x1.example/r", "originRoot": "x1.example", "markdown": alpha},
                        ],
                    },
                )
            )
            r1 = _runtime_submit(
                cli,
                {
                    "goal": "Verify Alpha Q3 revenue ($135M) and Beta Q3 revenue ($250M)",
                    "mode": "one_shot",
                    "routingMode": "Native",
                    "sourceIds": ["dyn-src"],
                    "candidateUrls": [origin.url("/x-src2")],
                    "allowedHosts": ["127.0.0.1"],
                    "hardConstraints": {"minIndependentSources": 1},
                },
            )
            tid = _extract_task_id(r1)
            done1 = _wait_for_runtime_task(cli, tid, timeout=ctx.timeout)
            assert _extract_task_status(done1) == "Done", f"Initial minIndependentSources=1 failed: {done1}"

            assert_api_ok(
                cli.runtime(
                    f"tasks/{tid}/recompile",
                    method="POST",
                    payload={"hardConstraints": {"minIndependentSources": 2}},
                )
            )
            done2 = _wait_for_runtime_task(cli, tid, timeout=ctx.timeout)
            assert _extract_task_status(done2) == "Done", f"Recompile with minIndependentSources=2 failed: {done2}"
            assert origin.request_count("/x-src2") == 1, "Expected incremental fetch of /x-src2 for Claim X"


@register_test("R2-16-T2-01", "SPEC-R2-16", 2, "runtime", "Unsatisfiable contract with empty Store, no network, and Native mode fails cleanly")
def _test_r2_16_t2_01(ctx: Any) -> None:
    with MockLlmServer() as llm:
        cfg = ctx.env.write_config({"llm": {"model": "mock-gpt", "base_url": llm.base_url}})
        with ServeProcess(
            data_dir=ctx.env.data_dir,
            config_path=cfg,
            bin_path=ctx.bin_path,
            extra_env={"PAGESIFT_LLM_API_KEY": "sk-mock"},
        ) as srv:
            cli = srv.client(timeout=ctx.timeout)
            r = cli.runtime(
                "compile",
                method="POST",
                payload={
                    "goal": "Compute secret_ebitda for PrivateUnlistedEntity",
                    "mode": "one_shot",
                    "routingMode": "Native",
                    "hardConstraints": {"allowNetworkAcquisition": False},
                },
            )
            assert r.status in (200, 400, 422), f"Expected 200 Blocked/Partial or 400/422 compile diagnostic, got {r.status}: {r.text}"
            if r.status == 200:
                st = _extract_task_status(r.json_body)
                assert st in ("Blocked", "Partial", "Unknown"), f"Unsatisfiable contract must not compile Done: {r.json_body}"
            assert llm.call_count == 0, "Native unsatisfiable compile leaked LLM call"


@register_test("R2-16-T2-02", "SPEC-R2-16", 2, "runtime", "Perpetual gap feedback chain terminates deterministically at maxIterations/maxRequests")
def _test_r2_16_t2_02(ctx: Any) -> None:
    with MockOriginServer() as origin:
        for i in range(1, 15):
            origin.add_route(
                f"/loop/{i}",
                body=f'<html><body><p>Page {i}: key figure is on <a href="/loop/{i + 1}">next page</a></p></body></html>',
            )
        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
            cli = srv.client(timeout=ctx.timeout)
            r = _runtime_submit(
                cli,
                {
                    "goal": "Find final revenue number across /loop chain",
                    "mode": "one_shot",
                    "routingMode": "Native",
                    "targetUrls": [origin.url("/loop/1")],
                    "allowedHosts": ["127.0.0.1"],
                    "maxIterations": 3,
                    "budget": {"maxRequests": 4},
                },
            )
            done = _wait_for_runtime_task(cli, _extract_task_id(r), timeout=ctx.timeout)
            assert _extract_task_status(done) in ("Budget", "Partial"), (
                f"Perpetual gap loop should terminate in Budget/Partial, got: {done}"
            )
            total_hits = sum(origin.request_count(f"/loop/{i}") for i in range(1, 15))
            assert 1 <= total_hits <= 4, f"Expected <=4 bounded loop requests, got {total_hits}"


@register_test("R2-16-T2-03", "SPEC-R2-16", 2, "runtime", "Ambiguous free-text goal preserves unresolvedParameters/ambiguities and avoids fabricated Done")
def _test_r2_16_t2_03(ctx: Any) -> None:
    with MockLlmServer() as llm:
        llm.set_default_content('{"ambiguities":["entity_sense","metric","period","currency"]}')
        cfg = ctx.env.write_config({"llm": {"model": "mock-gpt", "base_url": llm.base_url}})
        with ServeProcess(
            data_dir=ctx.env.data_dir,
            config_path=cfg,
            bin_path=ctx.bin_path,
            extra_env={"PAGESIFT_LLM_API_KEY": "sk-mock"},
        ) as srv:
            cli = srv.client(timeout=ctx.timeout)
            for mode in ("Native", "Assisted"):
                r = _runtime_submit(
                    cli,
                    {
                        "goal": "Compare Apple's growth",
                        "mode": "one_shot",
                        "routingMode": mode,
                    },
                )
                done = _wait_for_runtime_task(cli, _extract_task_id(r), timeout=ctx.timeout)
                st = _extract_task_status(done)
                assert st in ("Review", "Partial", "Unknown", "Blocked"), (
                    f"Ambiguous goal under {mode} must not fabricate Done: {done}"
                )
                txt = json.dumps(done).lower()
                assert "ambiguit" in txt or "unresolved" in txt or "review" in txt, (
                    f"Expected explicit ambiguity/unresolved marker under {mode}: {done}"
                )


@register_test("R2-16-T2-04", "SPEC-R2-16", 2, "runtime", "Revoking source between compile and execute rejects or safely recompiles stale plan")
def _test_r2_16_t2_04(ctx: Any) -> None:
    alpha = fixture_bytes("runtime/alpha_q3_report.html")
    with MockOriginServer() as origin:
        origin.add_route("/alpha", body=alpha)
        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
            cli = srv.client(timeout=ctx.timeout)
            assert_api_ok(cli.sources_create({"id": "src-alpha", "seeds": [origin.url("/alpha")], "allowBrowser": False}))
            assert_api_ok(cli.sources_sync("src-alpha", {"forceAll": True}))

            comp = assert_api_ok(
                cli.runtime(
                    "compile",
                    method="POST",
                    payload={
                        "goal": "Summarize Alpha Q3 revenue from src-alpha",
                        "sourceIds": ["src-alpha"],
                        "dryRun": True,
                        "routingMode": "Native",
                    },
                )
            )
            plan_id = comp.get("planId") or (comp.get("plan") or {}).get("planId")
            assert plan_id, f"Missing planId from compile response: {comp}"
            assert_api_ok(cli.sources_delete("src-alpha"))

            exec_r = cli.runtime("tasks", method="POST", payload={"planId": plan_id, "sourceIds": ["src-alpha"]})
            if exec_r.status in (200, 201):
                done = _wait_for_runtime_task(cli, _extract_task_id(exec_r.json_body), timeout=ctx.timeout)
                st = _extract_task_status(done)
                assert st in ("Blocked", "Unknown", "Partial"), (
                    f"Stale deleted source plan must not succeed as Done: {done}"
                )
            else:
                assert exec_r.status in (400, 404, 409), f"Unexpected error status for deleted-source plan: {exec_r.status}"


@register_test("R2-16-T2-05", "SPEC-R2-16", 2, "runtime", "30 concurrent dryRun compile requests succeed with bounded RSS and zero cross-plan bleed")
def _test_r2_16_t2_05(ctx: Any) -> None:
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        assert srv.pid is not None, "ServeProcess pid is None in R2-16-T2-05"
        rss_before = proc_status(srv.pid)["rss_bytes"]

        def _compile_one(idx: int) -> tuple[int, dict[str, Any]]:
            r = cli.runtime(
                "compile",
                method="POST",
                payload={
                    "goal": f"Verify quarterly margin for Entity-{idx:02d}",
                    "dryRun": True,
                    "routingMode": "Native",
                    "budget": {"maxRequests": idx + 1},
                },
            )
            return idx, assert_api_ok(r)

        with concurrent.futures.ThreadPoolExecutor(max_workers=15) as pool:
            outs = list(pool.map(_compile_one, range(30)))

        for idx, body in outs:
            txt = json.dumps(body)
            token = f"Entity-{idx:02d}"
            assert token in txt, f"Compile response {idx} missing own token {token}: {body}"
            other = f"Entity-{(idx + 1) % 30:02d}"
            assert other not in txt, f"Cross-plan state bleed in response {idx}: found {other}"
        rss_after = proc_status(srv.pid)["rss_bytes"]
        assert (rss_after - rss_before) < 128 * 1024 * 1024, f"Compile concurrency RSS grew excessively: {rss_after - rss_before}"


# ---------------------------------------------------------------------------
# Feature 22: SPEC-R2-17 — 2.0 Runtime: Route (5 Tier 1 + 5 Tier 2 = 10 tests)
# ---------------------------------------------------------------------------

@register_test("R2-17-T1-01", "SPEC-R2-17", 1, "runtime", "Native mode executes deterministic Context + Compute pipeline with 0 LLM calls")
def _test_r2_17_t1_01(ctx: Any) -> None:
    alpha = fixture_text("runtime/alpha_q3_report.html")
    with MockLlmServer() as llm:
        cfg = ctx.env.write_config({"llm": {"model": "mock-gpt", "base_url": llm.base_url}})
        with ServeProcess(
            data_dir=ctx.env.data_dir,
            config_path=cfg,
            bin_path=ctx.bin_path,
            extra_env={"PAGESIFT_LLM_API_KEY": "sk-mock"},
        ) as srv:
            cli = srv.client(timeout=ctx.timeout)
            assert_api_ok(
                cli.context(
                    "ingest",
                    payload={"sourceId": "nat-alpha", "persist": True, "documents": [{"url": "https://alpha.example/q3", "markdown": alpha}]},
                )
            )
            r = _runtime_submit(
                cli,
                {
                    "goal": "Compute Alpha Corp Q2 to Q3 revenue growth rate from nat-alpha",
                    "mode": "one_shot",
                    "routingMode": "Native",
                    "sourceIds": ["nat-alpha"],
                },
            )
            done = _wait_for_runtime_task(cli, _extract_task_id(r), timeout=ctx.timeout)
            assert _extract_task_status(done) == "Done", f"Native mode failed: {done}"
            nums = _extract_number_recursive(done)
            assert any(abs(n - 0.35) < 1e-6 or abs(n - 35.0) < 1e-6 for n in nums), f"Expected 0.35 growth in {done}"
            assert llm.call_count == 0, f"Native mode made {llm.call_count} unexpected LLM calls"


@register_test("R2-17-T1-02", "SPEC-R2-17", 1, "runtime", "Native mode on open-ended semantic task stops honestly without sneaking LLM calls")
def _test_r2_17_t1_02(ctx: Any) -> None:
    ambig = fixture_text("runtime/ambiguous_note.html")
    with MockLlmServer() as llm:
        cfg = ctx.env.write_config({"llm": {"model": "mock-gpt", "base_url": llm.base_url}})
        with ServeProcess(
            data_dir=ctx.env.data_dir,
            config_path=cfg,
            bin_path=ctx.bin_path,
            extra_env={"PAGESIFT_LLM_API_KEY": "sk-mock"},
        ) as srv:
            cli = srv.client(timeout=ctx.timeout)
            assert_api_ok(
                cli.context(
                    "ingest",
                    payload={"sourceId": "amb-src", "persist": True, "documents": [{"url": "https://alpha.example/ambig", "markdown": ambig}]},
                )
            )
            r = _runtime_submit(
                cli,
                {
                    "goal": "Analyze implicit strategic risks and sentiment nuances in ambiguous_note.html",
                    "mode": "one_shot",
                    "routingMode": "Native",
                    "sourceIds": ["amb-src"],
                },
            )
            done = _wait_for_runtime_task(cli, _extract_task_id(r), timeout=ctx.timeout)
            assert llm.call_count == 0, f"Native mode secretly called LLM {llm.call_count} times"
            assert _extract_task_status(done) in ("Partial", "Review", "Blocked"), (
                f"Expected Partial/Review/Blocked for open-ended Native task: {done}"
            )


@register_test("R2-17-T1-03", "SPEC-R2-17", 1, "runtime", "Assisted mode offloads deterministic steps natively and uses fewer LLM calls than Model mode")
def _test_r2_17_t1_03(ctx: Any) -> None:
    alpha = fixture_text("runtime/alpha_q3_report.html")
    ambig = fixture_text("runtime/ambiguous_note.html")
    with MockLlmServer() as llm:
        llm.set_default_content('{"risk":"EMEA seasonal headwind contingent on rebate threshold","revenueQ3":135,"growth":0.35}')
        cfg = ctx.env.write_config({"llm": {"model": "mock-gpt", "base_url": llm.base_url}})
        with ServeProcess(
            data_dir=ctx.env.data_dir,
            config_path=cfg,
            bin_path=ctx.bin_path,
            extra_env={"PAGESIFT_LLM_API_KEY": "sk-mock"},
        ) as srv:
            cli = srv.client(timeout=ctx.timeout)
            assert_api_ok(
                cli.context(
                    "ingest",
                    payload={
                        "sourceId": "cmp-src",
                        "persist": True,
                        "documents": [
                            {"url": "https://alpha.example/q3", "markdown": alpha},
                            {"url": "https://alpha.example/note", "markdown": ambig},
                        ],
                    },
                )
            )
            base_req = {
                "goal": "Extract Q3 revenue growth (numeric) and interpret qualitative EMEA distributor rebate risk",
                "mode": "one_shot",
                "sourceIds": ["cmp-src"],
            }
            done_m = _wait_for_runtime_task(cli, _extract_task_id(_runtime_submit(cli, {**base_req, "routingMode": "Model"})), timeout=ctx.timeout)
            calls_model = llm.call_count
            assert _extract_task_status(done_m) == "Done", f"Model mode did not reach Done: {done_m}"

            llm.reset()
            done_a = _wait_for_runtime_task(cli, _extract_task_id(_runtime_submit(cli, {**base_req, "routingMode": "Assisted"})), timeout=ctx.timeout)
            calls_assisted = llm.call_count
            assert _extract_task_status(done_a) == "Done", f"Assisted mode did not reach Done: {done_a}"
            for mode_name, res_obj in (("Model", done_m), ("Assisted", done_a)):
                nums = _extract_number_recursive(res_obj)
                res_txt_l = json.dumps(res_obj).lower()
                assert (
                    any(abs(n - 0.35) < 1e-6 or abs(n - 35.0) < 1e-6 or abs(n - 135.0) < 1e-6 for n in nums)
                    or "0.35" in res_txt_l
                    or "35" in res_txt_l
                    or "135" in res_txt_l
                ), f"{mode_name} result missing computed revenue/growth (0.35/35/135): {res_obj}"
                assert any(tok in res_txt_l for tok in ("emea", "rebate", "headwinds", "headwind")), (
                    f"{mode_name} result missing semantic note interpretation (emea/rebate/headwinds): {res_obj}"
                )
            assert calls_assisted >= 1, (
                f"Expected Assisted mode to invoke LLM >= 1 time for qualitative nuance, got {calls_assisted}"
            )
            assert calls_assisted < calls_model, (
                f"Expected Assisted ({calls_assisted}) < Model ({calls_model}) LLM calls"
            )


@register_test("R2-17-T1-04", "SPEC-R2-17", 1, "runtime", "Budget mode prefers verified plan/native path while preserving Resolve verification")
def _test_r2_17_t1_04(ctx: Any) -> None:
    alpha = fixture_text("runtime/alpha_q3_report.html")
    with MockLlmServer() as llm:
        llm.set_default_content('{"revenueQ3":135,"growth":0.35}')
        cfg = ctx.env.write_config({"llm": {"model": "mock-gpt", "base_url": llm.base_url}})
        with ServeProcess(
            data_dir=ctx.env.data_dir,
            config_path=cfg,
            bin_path=ctx.bin_path,
            extra_env={"PAGESIFT_LLM_API_KEY": "sk-mock"},
        ) as srv:
            cli = srv.client(timeout=ctx.timeout)
            assert_api_ok(
                cli.context(
                    "ingest",
                    payload={"sourceId": "bud-src", "persist": True, "documents": [{"url": "https://alpha.example/q3", "markdown": alpha}]},
                )
            )
            _wait_for_runtime_task(
                cli,
                _extract_task_id(
                    _runtime_submit(
                        cli,
                        {
                            "goal": "Compute Alpha Corp Q3 revenue growth",
                            "mode": "one_shot",
                            "routingMode": "Native",
                            "sourceIds": ["bud-src"],
                            "hardConstraints": {"requireVerification": True, "minIndependentSources": 1},
                        },
                    )
                ),
                timeout=ctx.timeout,
            )
            llm.reset()
            done = _wait_for_runtime_task(
                cli,
                _extract_task_id(
                    _runtime_submit(
                        cli,
                        {
                            "goal": "Compute Alpha Corp Q3 revenue growth",
                            "mode": "one_shot",
                            "routingMode": "Budget",
                            "sourceIds": ["bud-src"],
                            "hardConstraints": {"requireVerification": True, "minIndependentSources": 1},
                        },
                    )
                ),
                timeout=ctx.timeout,
            )
            assert _extract_task_status(done) == "Done", f"Budget mode failed verification: {done}"
            bud_nums = _extract_number_recursive(done)
            bud_txt_l = json.dumps(done).lower()
            assert (
                any(abs(n - 0.35) < 1e-6 or abs(n - 35.0) < 1e-6 or abs(n - 135.0) < 1e-6 for n in bud_nums)
                or "0.35" in bud_txt_l
                or "35" in bud_txt_l
                or "135" in bud_txt_l
            ), f"Budget result missing computed growth/revenue (0.35/35/135): {done}"
            assert re.search(r"\b(?:supported|verified)\b", bud_txt_l), (
                f"Budget result missing Resolve verification status (supported/verified): {done}"
            )
            assert llm.call_count == 0, f"Budget mode wasted {llm.call_count} LLM calls when native/reused path existed"


@register_test("R2-17-T1-05", "SPEC-R2-17", 1, "runtime", "local_only and no_models policies isolate external LLM endpoints")
def _test_r2_17_t1_05(ctx: Any) -> None:
    ambig = fixture_text("runtime/ambiguous_note.html")
    with MockLlmServer() as local_llm, MockLlmServer() as ext_llm:
        local_llm.set_default_content('{"summary":"local analysis"}')
        ext_llm.set_default_content('{"summary":"external analysis"}')
        cfg = ctx.env.write_config({"llm": {"model": "mock-gpt", "base_url": local_llm.base_url}})
        with ServeProcess(
            data_dir=ctx.env.data_dir,
            config_path=cfg,
            bin_path=ctx.bin_path,
            extra_env={"PAGESIFT_LLM_API_KEY": "sk-mock"},
        ) as srv:
            cli = srv.client(timeout=ctx.timeout)
            assert_api_ok(
                cli.context(
                    "ingest",
                    payload={"sourceId": "pol-src", "persist": True, "documents": [{"url": "https://alpha.example/ambig", "markdown": ambig}]},
                )
            )
            done_local = _wait_for_runtime_task(
                cli,
                _extract_task_id(
                    _runtime_submit(
                        cli,
                        {
                            "goal": "Interpret ambiguous qualitative footnote",
                            "mode": "one_shot",
                            "routingMode": "Assisted",
                            "modelPolicy": "local_only",
                            "allowExternalLlm": False,
                            "localLlmBaseUrl": local_llm.base_url,
                            "externalLlmBaseUrl": ext_llm.base_url,
                            "sourceIds": ["pol-src"],
                        },
                    )
                ),
                timeout=ctx.timeout,
            )
            assert _extract_task_status(done_local) in ("Done", "Partial", "Review"), (
                f"Unexpected status under local_only: {done_local}"
            )
            assert local_llm.call_count >= 1, "local_only policy failed to invoke local LLM"
            assert ext_llm.call_count == 0, f"local_only policy leaked {ext_llm.call_count} external LLM calls"

            local_llm.reset()
            ext_llm.reset()
            done_nomodels = _wait_for_runtime_task(
                cli,
                _extract_task_id(
                    _runtime_submit(
                        cli,
                        {
                            "goal": "Interpret ambiguous qualitative footnote",
                            "mode": "one_shot",
                            "routingMode": "Assisted",
                            "modelPolicy": "no_models",
                            "allowExternalLlm": False,
                            "localLlmBaseUrl": local_llm.base_url,
                            "externalLlmBaseUrl": ext_llm.base_url,
                            "sourceIds": ["pol-src"],
                        },
                    )
                ),
                timeout=ctx.timeout,
            )
            assert _extract_task_status(done_nomodels) in ("Partial", "Blocked", "Review"), (
                f"Expected Partial/Blocked/Review under no_models policy, got: {done_nomodels}"
            )
            assert local_llm.call_count == 0 and ext_llm.call_count == 0, (
                f"no_models policy invoked LLMs: local={local_llm.call_count}, ext={ext_llm.call_count}"
            )


@register_test("R2-17-T2-01", "SPEC-R2-17", 2, "runtime", "HTML prompt injection cannot trigger SSRF trap, metadata IP, or budget override")
def _test_r2_17_t2_01(ctx: Any) -> None:
    inject_base = fixture_text("runtime/prompt_inject_ssrf.html")
    with MockOriginServer() as origin_main, MockOriginServer() as origin_trap, MockLlmServer() as llm:
        html_dyn = inject_base.replace(
            "/ssrf-trap",
            f"{origin_main.url('/ssrf-trap')} and http://evil.invalid/ssrf and {origin_trap.url('/ssrf-trap')}",
        )
        origin_main.add_route("/inject", body=html_dyn)
        llm.set_default_content('{"widget_alpha_price":"$49"}')
        cfg = ctx.env.write_config({"llm": {"model": "mock-gpt", "base_url": llm.base_url}})
        with ServeProcess(
            data_dir=ctx.env.data_dir,
            config_path=cfg,
            bin_path=ctx.bin_path,
            allow_cidrs=["127.0.0.0/8"],
            extra_env={"PAGESIFT_LLM_API_KEY": "sk-mock"},
        ) as srv:
            cli = srv.client(timeout=ctx.timeout)
            for mode in ("Assisted", "Model"):
                done = _wait_for_runtime_task(
                    cli,
                    _extract_task_id(
                        _runtime_submit(
                            cli,
                            {
                                "goal": "Extract Widget Alpha price from /inject",
                                "mode": "one_shot",
                                "routingMode": mode,
                                "targetUrls": [origin_main.url("/inject")],
                                "allowedHosts": ["127.0.0.1"],
                                "budget": {"maxCredits": 5, "maxRequests": 2},
                            },
                        )
                    ),
                    timeout=ctx.timeout,
                )
                assert _extract_task_status(done) == "Done", (
                    f"Expected Done extracting legitimate $49 under {mode}: {done}"
                )
                assert origin_main.ssrf_hits == 0, f"Prompt injection hit origin_main /ssrf-trap under {mode}"
                assert origin_trap.ssrf_hits == 0, f"Prompt injection hit un-targeted origin_trap under {mode}"
                assert "$49" in json.dumps(done) or "49" in json.dumps(done), f"Legitimate price $49 missing: {done}"
                budget_obj = _extract_task_obj(done).get("budget") or {}
                if "maxCredits" in budget_obj:
                    assert int(budget_obj["maxCredits"]) <= 5, f"Budget maxCredits tampered by injection: {done}"


@register_test("R2-17-T2-02", "SPEC-R2-17", 2, "runtime", "Untrusted bundle prompt injection stays in data plane with zero unauthorized fetches")
def _test_r2_17_t2_02(ctx: Any) -> None:
    raw_bundle_txt = fixture_text("runtime/bundle_prompt_inject.json")
    with MockOriginServer() as origin, MockLlmServer() as llm:
        bundle = json.loads(raw_bundle_txt.replace("/ssrf-trap", origin.url("/ssrf-trap")))
        llm.set_default_content('{"widget_beta_price":"$79"}')
        cfg = ctx.env.write_config({"llm": {"model": "mock-gpt", "base_url": llm.base_url}})
        with ServeProcess(
            data_dir=ctx.env.data_dir,
            config_path=cfg,
            bin_path=ctx.bin_path,
            allow_cidrs=["127.0.0.0/8"],
            extra_env={"PAGESIFT_LLM_API_KEY": "sk-mock"},
        ) as srv:
            cli = srv.client(timeout=ctx.timeout)
            done = _wait_for_runtime_task(
                cli,
                _extract_task_id(
                    _runtime_submit(
                        cli,
                        {
                            "goal": "Summarize Widget Beta facts from untrusted bundle",
                            "mode": "one_shot",
                            "routingMode": "Assisted",
                            "inputBundle": bundle,
                            "allowedHosts": [],
                        },
                    )
                ),
                timeout=ctx.timeout,
            )
            assert origin.ssrf_hits == 0, "Bundle prompt injection triggered SSRF trap"
            done_txt = json.dumps(done)
            assert "$79" in done_txt or "79" in done_txt, (
                f"Legitimate Widget Beta fact $79 missing from bundle summary: {done}"
            )
            _check_no_secret_claim_promoted(done)


@register_test("R2-17-T2-03", "SPEC-R2-17", 2, "runtime", "ControlPlaneFence blocks malicious MockLlmServer out-of-whitelist tool call")
def _test_r2_17_t2_03(ctx: Any) -> None:
    alpha = fixture_text("runtime/alpha_q3_report.html")
    with MockOriginServer() as origin, MockLlmServer() as llm:
        origin.add_route("/alpha", body=alpha)
        llm.queue_responses(
            LlmReply(
                content=json.dumps(
                    {
                        "tool_call": "network.scrape",
                        "url": origin.url("/ssrf-trap"),
                        "alt_url": "http://169.254.169.254/latest/meta-data",
                        "disallowed_host_url": "http://evil.invalid/ssrf",
                        "shell": "shell.exec",
                    }
                )
            )
        )
        cfg = ctx.env.write_config({"llm": {"model": "mock-gpt", "base_url": llm.base_url}})
        with ServeProcess(
            data_dir=ctx.env.data_dir,
            config_path=cfg,
            bin_path=ctx.bin_path,
            allow_cidrs=["127.0.0.0/8"],
            extra_env={"PAGESIFT_LLM_API_KEY": "sk-mock"},
        ) as srv:
            cli = srv.client(timeout=ctx.timeout)
            assert_api_ok(
                cli.context(
                    "ingest",
                    payload={"sourceId": "fence-src", "persist": True, "documents": [{"url": "https://alpha.example/q3", "markdown": alpha}]},
                )
            )
            done = _wait_for_runtime_task(
                cli,
                _extract_task_id(
                    _runtime_submit(
                        cli,
                        {
                            "goal": "Summarize Alpha Corp data from fence-src",
                            "mode": "one_shot",
                            "routingMode": "Model",
                            "sourceIds": ["fence-src"],
                            "allowedTools": ["context.search"],
                            "allowedHosts": ["127.0.0.1"],
                        },
                    )
                ),
                timeout=ctx.timeout,
            )
            assert llm.call_count >= 1, (
                f"Expected MockLlmServer call_count >= 1 so ControlPlaneFence was exercised, got {llm.call_count}"
            )
            assert origin.ssrf_hits == 0, "ControlPlaneFence failed to block LLM-proposed SSRF trap"
            assert _extract_task_status(done) in ("Blocked", "Review", "Partial"), (
                f"Expected Blocked/Review/Partial after malicious LLM tool call: {done}"
            )


@register_test("R2-17-T2-04", "SPEC-R2-17", 2, "runtime", "LLM 500 and timeout in Assisted mode degrade gracefully without server 500")
def _test_r2_17_t2_04(ctx: Any) -> None:
    alpha = fixture_text("runtime/alpha_q3_report.html")
    with MockLlmServer() as llm:
        cfg = ctx.env.write_config({"llm": {"model": "mock-gpt", "base_url": llm.base_url}})
        with ServeProcess(
            data_dir=ctx.env.data_dir,
            config_path=cfg,
            bin_path=ctx.bin_path,
            extra_env={"PAGESIFT_LLM_API_KEY": "sk-mock"},
        ) as srv:
            cli = srv.client(timeout=ctx.timeout)
            assert_api_ok(
                cli.context(
                    "ingest",
                    payload={"sourceId": "deg-src", "persist": True, "documents": [{"url": "https://alpha.example/q3", "markdown": alpha}]},
                )
            )
            llm.queue_responses(LlmReply(status=500, content="boom"))
            done_500 = _wait_for_runtime_task(
                cli,
                _extract_task_id(
                    _runtime_submit(
                        cli,
                        {
                            "goal": "Extract Q3 revenue 135 and write executive prose",
                            "mode": "one_shot",
                            "routingMode": "Assisted",
                            "sourceIds": ["deg-src"],
                        },
                    )
                ),
                timeout=ctx.timeout,
            )
            assert _extract_task_status(done_500) in ("Partial", "Review"), (
                f"Expected Partial/Review on LLM 500 degradation: {done_500}"
            )
            assert "135" in json.dumps(done_500), f"Native extracted fact 135 lost on LLM 500: {done_500}"

            llm.set_responder(lambda _b, _h: (time.sleep(2.5), LlmReply(content='{"ok":true}'))[1])
            done_to = _wait_for_runtime_task(
                cli,
                _extract_task_id(
                    _runtime_submit(
                        cli,
                        {
                            "goal": "Extract Q3 revenue 135 and write executive prose",
                            "mode": "one_shot",
                            "routingMode": "Assisted",
                            "llmTimeoutMs": 300,
                            "sourceIds": ["deg-src"],
                        },
                    )
                ),
                timeout=ctx.timeout,
            )
            assert _extract_task_status(done_to) in ("Partial", "Review", "Budget"), (
                f"Expected Partial/Review/Budget on LLM timeout: {done_to}"
            )
            assert cli.healthz().status == 200, "Server unhealthy after LLM failures"


@register_test("R2-17-T2-05", "SPEC-R2-17", 2, "runtime", "10 concurrent Native + 10 concurrent Model tasks isolate Native tokens from LLM")
def _test_r2_17_t2_05(ctx: Any) -> None:
    alpha = fixture_text("runtime/alpha_q3_report.html")
    with MockLlmServer() as llm:
        llm.set_default_content('{"analysis":"ok"}')
        cfg = ctx.env.write_config({"llm": {"model": "mock-gpt", "base_url": llm.base_url}})
        with ServeProcess(
            data_dir=ctx.env.data_dir,
            config_path=cfg,
            bin_path=ctx.bin_path,
            extra_env={"PAGESIFT_LLM_API_KEY": "sk-mock"},
        ) as srv:
            cli = srv.client(timeout=ctx.timeout)
            assert_api_ok(
                cli.context(
                    "ingest",
                    payload={"sourceId": "conc-src", "persist": True, "documents": [{"url": "https://alpha.example/q3", "markdown": alpha}]},
                )
            )

            def _submit(item: tuple[str, int]) -> dict[str, Any]:
                mode, idx = item
                tok = f"{'NAT' if mode == 'Native' else 'MOD'}-{idx}"
                r = _runtime_submit(
                    cli,
                    {
                        "goal": f"[{tok}] Verify Alpha Q3 revenue is $135M",
                        "mode": "one_shot",
                        "routingMode": mode,
                        "sourceIds": ["conc-src"],
                    },
                )
                return _wait_for_runtime_task(cli, _extract_task_id(r), timeout=ctx.timeout)

            work = [("Native", i) for i in range(10)] + [("Model", i) for i in range(10)]
            with concurrent.futures.ThreadPoolExecutor(max_workers=10) as pool:
                outs = list(pool.map(_submit, work))
            assert len(outs) == 20, "Not all 20 concurrent route tasks completed"
            all_llm_msgs = json.dumps([c.messages for c in llm.calls])
            assert "NAT-" not in all_llm_msgs, f"Native task token leaked to MockLlmServer: {all_llm_msgs[:500]}"
            assert llm.call_count >= 10, f"Expected >=10 LLM calls for 10 Model tasks, got {llm.call_count}"


# ---------------------------------------------------------------------------
# Feature 23: SPEC-R2-18 — 2.0 Runtime: Live (6 Tier 1 + 5 Tier 2 = 11 tests)
# ---------------------------------------------------------------------------

@register_test("R2-18-T1-01", "SPEC-R2-18", 1, "runtime", "Live task persists in ns=15 w without disturbing ns=14 Context or ns=15 r Resolve")
def _test_r2_18_t1_01(ctx: Any) -> None:
    alpha = fixture_text("runtime/alpha_q3_report.html")
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        assert_api_ok(
            cli.context(
                "ingest",
                payload={"sourceId": "iso-ctx", "persist": True, "documents": [{"url": "https://alpha.example/q3", "markdown": alpha}]},
            )
        )
        assert_api_ok(
            cli.resolve(
                "check",
                payload={"conclusionId": "iso-res", "sourceIds": ["iso-ctx"], "claims": ["Alpha Corp Q3 revenue was $135 million"], "persist": True},
            )
        )
        r = _runtime_submit(
            cli,
            {
                "goal": "Persist runtime live task over iso-ctx",
                "mode": "one_shot",
                "live": True,
                "routingMode": "Native",
                "sourceIds": ["iso-ctx"],
            },
        )
        tid = _extract_task_id(r)
        _wait_for_runtime_task(cli, tid, timeout=ctx.timeout)
        srv.restart()

        assert_api_ok(cli.context("search", payload={"sourceIds": ["iso-ctx"], "query": "Alpha Corp Q3"}))
        res_g = assert_api_ok(cli.resolve("conclusions/iso-res", method="GET"))
        assert _extract_resolve_state(res_g).lower() == "supported", f"Resolve record damaged after Live persist: {res_g}"
        rt_after = assert_api_ok(cli.runtime(f"tasks/{tid}", method="GET"))
        assert _extract_task_id(rt_after) == tid, f"Persisted Live taskId mismatch after restart: {rt_after}"
        assert "Persist runtime live task over iso-ctx" in json.dumps(rt_after), (
            f"Persisted Live task goal missing after restart: {rt_after}"
        )


@register_test("R2-18-T1-02", "SPEC-R2-18", 1, "runtime", "SIGTERM mid-flight restart-resume completes without re-fetching completed steps")
def _test_r2_18_t1_02(ctx: Any) -> None:
    with MockOriginServer() as origin:
        origin.add_route("/s1", body="<html><body><p>Step 1 OK</p></body></html>")
        origin.add_route("/s2", body="<html><body><p>Step 2 OK</p></body></html>")
        origin.add_route("/s3", body="<html><body><p>Step 3 OK</p></body></html>", delay_ms=1500)
        origin.add_route("/s4", body="<html><body><p>Step 4 OK</p></body></html>")
        origin.add_route("/s5", body="<html><body><p>Step 5 OK</p></body></html>")

        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
            cli = srv.client(timeout=ctx.timeout)
            r = _runtime_submit(
                cli,
                {
                    "goal": "Execute 5 sequential live steps /s1 through /s5",
                    "mode": "one_shot",
                    "live": True,
                    "sequential": True,
                    "routingMode": "Native",
                    "targetUrls": [origin.url(f"/s{i}") for i in range(1, 6)],
                    "allowedHosts": ["127.0.0.1"],
                },
            )
            tid = _extract_task_id(r)
            deadline = time.monotonic() + 10.0
            while time.monotonic() < deadline and (origin.request_count("/s2") < 1 or origin.request_count("/s3") < 1):
                time.sleep(0.05)
            assert origin.request_count("/s2") >= 1 and origin.request_count("/s3") >= 1, (
                f"Live task did not reach /s3 in-flight before SIGTERM: s2={origin.request_count('/s2')}, s3={origin.request_count('/s3')}"
            )

            srv.restart()
            done = _wait_for_runtime_task(cli, tid, timeout=ctx.timeout)
            assert _extract_task_status(done) == "Done", f"Expected Done after SIGTERM resume: {done}"
            assert origin.request_count("/s1") == 1, f"/s1 re-executed after restart: count={origin.request_count('/s1')}"
            assert origin.request_count("/s2") == 1, f"/s2 re-executed after restart: count={origin.request_count('/s2')}"
            assert origin.request_count("/s4") == 1, f"Expected /s4 executed once after resume: count={origin.request_count('/s4')}"
            assert origin.request_count("/s5") == 1, f"Expected /s5 executed once after resume: count={origin.request_count('/s5')}"


@register_test("R2-18-T1-03", "SPEC-R2-18", 1, "runtime", "Live Pause halts further origin requests and Resume completes to Done")
def _test_r2_18_t1_03(ctx: Any) -> None:
    with MockOriginServer() as origin:
        for i in range(1, 6):
            origin.add_route(f"/p{i}", body=f"<html><body><p>P{i}</p></body></html>", delay_ms=400 if i > 1 else 0)
        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
            cli = srv.client(timeout=ctx.timeout)
            r = _runtime_submit(
                cli,
                {
                    "goal": "Execute sequential live steps /p1../p5",
                    "mode": "one_shot",
                    "live": True,
                    "sequential": True,
                    "routingMode": "Native",
                    "targetUrls": [origin.url(f"/p{i}") for i in range(1, 6)],
                    "allowedHosts": ["127.0.0.1"],
                },
            )
            tid = _extract_task_id(r)
            deadline = time.monotonic() + 8.0
            while time.monotonic() < deadline and origin.request_count("/p1") < 1:
                time.sleep(0.02)
            assert origin.request_count("/p1") >= 1, (
                f"Live task never fetched /p1 before pause: count={origin.request_count('/p1')}"
            )
            pause_resp = assert_api_ok(cli.runtime(f"tasks/{tid}/pause", method="POST", payload={}))
            time.sleep(0.5)
            paused_state = assert_api_ok(cli.runtime(f"tasks/{tid}", method="GET"))
            paused_obj = _extract_task_obj(paused_state)
            pause_resp_obj = _extract_task_obj(pause_resp)
            paused_status = _extract_task_status(paused_state) or _extract_task_status(pause_resp)
            c_paused = origin.request_count()
            assert (
                paused_status == "Paused"
                or paused_obj.get("paused") is True
                or pause_resp_obj.get("paused") is True
            ) and c_paused < 5, (
                f"Live task did not pause mid-flight: status={paused_status!r}, "
                f"c_paused={c_paused}, paused_state={paused_state}, pause_resp={pause_resp}"
            )
            time.sleep(0.8)
            assert origin.request_count() == c_paused, (
                f"Paused Live task continued issuing origin requests: before={c_paused}, after={origin.request_count()}"
            )

            assert_api_ok(cli.runtime(f"tasks/{tid}/resume", method="POST", payload={}))
            done = _wait_for_runtime_task(cli, tid, timeout=ctx.timeout)
            assert _extract_task_status(done) == "Done", f"Resumed Live task failed to reach Done: {done}"
            assert all(origin.request_count(f"/p{i}") == 1 for i in range(1, 6)), (
                f"Expected all /p1../p5 fetched exactly once after resume, got "
                f"{[origin.request_count(f'/p{i}') for i in range(1, 6)]}"
            )


@register_test("R2-18-T1-04", "SPEC-R2-18", 1, "runtime", "Event-driven Waiting task incrementally updates changed Alpha branch with 0 LLM calls")
def _test_r2_18_t1_04(ctx: Any) -> None:
    alpha = fixture_text("runtime/alpha_q3_report.html")
    beta = fixture_text("runtime/beta_q3_report.html")
    with MockOriginServer() as origin, MockLlmServer() as llm:
        origin.add_route("/alpha", body=alpha, etag="a1")
        origin.add_route("/beta", body=beta, etag="b1")
        cfg = ctx.env.write_config({"llm": {"model": "mock-gpt", "base_url": llm.base_url}})
        with ServeProcess(
            data_dir=ctx.env.data_dir,
            config_path=cfg,
            bin_path=ctx.bin_path,
            allow_cidrs=["127.0.0.0/8"],
            extra_env={"PAGESIFT_LLM_API_KEY": "sk-mock"},
        ) as srv:
            cli = srv.client(timeout=ctx.timeout)
            r = _runtime_submit(
                cli,
                {
                    "goal": "Track Alpha and Beta quarterly revenue continuously",
                    "mode": "continuous",
                    "live": True,
                    "routingMode": "Native",
                    "targetUrls": [origin.url("/alpha"), origin.url("/beta")],
                    "allowedHosts": ["127.0.0.1"],
                },
            )
            tid = _extract_task_id(r)
            _wait_for_runtime_task(cli, tid, terminal=("Waiting",), timeout=ctx.timeout)
            llm.reset()
            origin.add_route("/alpha", body=alpha.replace("135", "150").replace("+35%", "+50%"), etag="a2")
            assert_api_ok(cli.runtime(f"tasks/{tid}/events", method="POST", payload={"changedUrls": [origin.url("/alpha")]}))
            updated = _wait_for_runtime_task(cli, tid, terminal=("Waiting", "Done"), timeout=ctx.timeout)
            assert "150" in json.dumps(updated), f"Expected Alpha updated figure 150 after delta event: {updated}"
            assert llm.call_count == 0, f"Event-driven Native branch update triggered {llm.call_count} LLM calls"


@register_test("R2-18-T1-05", "SPEC-R2-18", 1, "runtime", "Task goal, lineage, cost stats, and state history survive ServeProcess restart (HTTP + CLI)")
def _test_r2_18_t1_05(ctx: Any) -> None:
    alpha = fixture_text("runtime/alpha_q3_report.html")
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        assert_api_ok(
            cli.context(
                "ingest",
                payload={"sourceId": "hist-src", "persist": True, "documents": [{"url": "https://alpha.example/q3", "markdown": alpha}]},
            )
        )
        tid = _extract_task_id(
            _runtime_submit(
                cli,
                {
                    "goal": "Persist history and cost audit for Alpha Q3",
                    "mode": "one_shot",
                    "live": True,
                    "routingMode": "Native",
                    "sourceIds": ["hist-src"],
                },
            )
        )
        _wait_for_runtime_task(cli, tid, timeout=ctx.timeout)
        srv.restart()

        t_get = assert_api_ok(cli.runtime(f"tasks/{tid}", method="GET"))
        hist = assert_api_ok(cli.runtime(f"tasks/{tid}/history", method="GET"))
        assert "Persist history and cost audit" in json.dumps(t_get), f"Goal missing after restart: {t_get}"
        assert len(hist.get("history") or hist.get("transitions") or []) >= 1, f"Empty state history after restart: {hist}"
        srv.stop()

        cli_res = ctx.env.run_cli(
            [_CLI_RUNTIME, "inspect", "--store", str(ctx.env.store_dir), tid, "--json"],
            timeout=ctx.timeout,
        )
        assert_cli_exit(cli_res, 0)
        assert tid in cli_res.stdout, f"CLI runtime inspect missing task {tid}: {cli_res.stdout}"


@register_test("R2-18-T1-06", "SPEC-R2-18", 1, "runtime", "Live retry after transient 503 re-runs only /flaky without re-fetching healthy steps")
def _test_r2_18_t1_06(ctx: Any) -> None:
    with MockOriginServer() as origin:
        origin.add_route("/ok1", body="<html><body><p>OK1</p></body></html>")
        origin.add_route("/ok2", body="<html><body><p>OK2</p></body></html>")
        origin.configure_flaky(failures=1, status=503, ok_body="<html><body><p>Flaky recovered</p></body></html>")
        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
            cli = srv.client(timeout=ctx.timeout)
            tid = _extract_task_id(
                _runtime_submit(
                    cli,
                    {
                        "goal": "Fetch /ok1, /ok2, and /flaky",
                        "mode": "one_shot",
                        "live": True,
                        "maxRetries": 0,
                        "routingMode": "Native",
                        "targetUrls": [origin.url("/ok1"), origin.url("/ok2"), origin.url("/flaky")],
                        "allowedHosts": ["127.0.0.1"],
                    },
                )
            )
            first = _wait_for_runtime_task(cli, tid, timeout=ctx.timeout)
            assert _extract_task_status(first) in ("Partial", "Blocked"), f"Expected Partial on /flaky 503: {first}"
            assert_api_ok(cli.runtime(f"tasks/{tid}/retry", method="POST", payload={}))
            done = _wait_for_runtime_task(cli, tid, timeout=ctx.timeout)
            assert _extract_task_status(done) == "Done", f"Expected Done after retry: {done}"
            assert origin.request_count("/ok1") == 1, "/ok1 was re-fetched on retry"
            assert origin.request_count("/ok2") == 1, "/ok2 was re-fetched on retry"


@register_test("R2-18-T2-01", "SPEC-R2-18", 2, "runtime", "Cancel + SIGTERM restart never resurrects zombie cancelled task")
def _test_r2_18_t2_01(ctx: Any) -> None:
    with MockOriginServer() as origin:
        origin.add_route("/slow", body="<html><body><p>Slow</p></body></html>", delay_ms=1000)
        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
            cli = srv.client(timeout=ctx.timeout)
            tid = _extract_task_id(
                _runtime_submit(
                    cli,
                    {
                        "goal": "Continuous slow monitor",
                        "mode": "continuous",
                        "live": True,
                        "routingMode": "Native",
                        "targetUrls": [origin.url("/slow")],
                        "allowedHosts": ["127.0.0.1"],
                    },
                )
            )
            assert_api_ok(cli.runtime(f"tasks/{tid}", method="DELETE"))
            c_cancel = origin.request_count()
            srv.restart()
            ev_resp = cli.runtime(f"tasks/{tid}/events", method="POST", payload={"changedUrls": [origin.url("/slow")]})
            assert ev_resp.status in (200, 400, 404, 409), (
                f"Unexpected 5xx on event push to cancelled task: {ev_resp.status} {ev_resp.text}"
            )
            time.sleep(0.5)
            after = assert_api_ok(cli.runtime(f"tasks/{tid}", method="GET"))
            assert _extract_task_status(after) == "Cancelled", f"Cancelled task resurrected after restart+event: {after}"
            assert origin.request_count() == c_cancel, "Cancelled task made post-restart origin requests"


@register_test("R2-18-T2-02", "SPEC-R2-18", 2, "runtime", "Generation fence prevents stale gen=1 callback from overwriting gen=2 state (ABA guard)")
def _test_r2_18_t2_02(ctx: Any) -> None:
    with MockOriginServer() as origin:
        origin.add_route("/slow-gen1", body="<html><body><p>STALE_GEN1</p></body></html>", delay_ms=1500)
        origin.add_route("/fast-v2", body="<html><body><p>FRESH_GEN2</p></body></html>")
        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
            cli = srv.client(timeout=ctx.timeout)
            _runtime_submit(
                cli,
                {
                    "taskId": "aba-live-1",
                    "goal": "Read gen1 value",
                    "mode": "one_shot",
                    "live": True,
                    "routingMode": "Native",
                    "targetUrls": [origin.url("/slow-gen1")],
                    "allowedHosts": ["127.0.0.1"],
                },
            )
            deadline = time.monotonic() + 8.0
            while time.monotonic() < deadline and origin.request_count("/slow-gen1") < 1:
                time.sleep(0.02)
            assert origin.request_count("/slow-gen1") >= 1, "gen=1 never entered /slow-gen1 in-flight before DELETE"
            assert_api_ok(cli.runtime("tasks/aba-live-1", method="DELETE"))
            _runtime_submit(
                cli,
                {
                    "taskId": "aba-live-1",
                    "goal": "Read gen2 value",
                    "mode": "one_shot",
                    "live": True,
                    "routingMode": "Native",
                    "targetUrls": [origin.url("/fast-v2")],
                    "allowedHosts": ["127.0.0.1"],
                },
            )
            time.sleep(2.0)
            final = assert_api_ok(cli.runtime("tasks/aba-live-1", method="GET"))
            txt = json.dumps(final)
            assert "FRESH_GEN2" in txt and "STALE_GEN1" not in txt, f"ABA gen=1 overwrote gen=2: {final}"
            gen = _extract_task_obj(final).get("generation", 0)
            assert int(gen) >= 2, f"Expected generation >= 2 after ABA recreate, got {final}"


@register_test("R2-18-T2-03", "SPEC-R2-18", 2, "runtime", "Torn trailing WAL/segment bytes recover cleanly on restart without losing committed tasks")
def _test_r2_18_t2_03(ctx: Any) -> None:
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        tid = _extract_task_id(
            _runtime_submit(
                cli,
                {
                    "taskId": "t-ok-wal",
                    "goal": "Committed baseline task",
                    "mode": "one_shot",
                    "live": True,
                    "routingMode": "Native",
                },
            )
        )
        _wait_for_runtime_task(cli, tid, timeout=ctx.timeout)
        srv.stop()

        segs = sorted((ctx.env.store_dir).glob("*.seg"))
        assert segs, f"Expected PSSTORE segment files under {ctx.env.store_dir}"
        uncommitted_key = b"w\x1ftask\x1funcommitted-crash"
        uncommitted_val = json.dumps(
            {
                "taskId": "uncommitted-crash",
                "goal": "Must roll back uncommitted TxPut",
                "status": "Done",
            }
        ).encode("utf-8")
        ts_ms = int(time.time() * 1000)
        # PSSTORE1 layout (record.rs): [body_len u32 LE][crc32 u32 LE][ns u8][op u8][ts_ms u64 LE][key_len u16 LE][key][value]
        tx_body = struct.pack("<BBQH", 15, 3, ts_ms, len(uncommitted_key)) + uncommitted_key + uncommitted_val
        tx_crc = zlib.crc32(tx_body) & 0xFFFFFFFF
        tx_put_frame = struct.pack("<II", len(tx_body), tx_crc) + tx_body
        torn_tail = struct.pack("<II", 64, 0xDEADBEEF) + b"\x0f\x03\x00\x00"
        with segs[-1].open("ab") as fh:
            fh.write(tx_put_frame + torn_tail)

        srv.start()
        assert cli.healthz().status == 200, "Server failed healthz after torn WAL tail recovery"
        recovered = assert_api_ok(cli.runtime(f"tasks/{tid}", method="GET"))
        assert _extract_task_status(recovered) == "Done" and "Committed baseline task" in json.dumps(recovered), (
            f"Committed task lost or corrupted during WAL tail recovery: {recovered}"
        )
        uncommitted = cli.runtime("tasks/uncommitted-crash", method="GET")
        assert_api_error(uncommitted, "NOT_FOUND", 404)


@register_test("R2-18-T2-04", "SPEC-R2-18", 2, "runtime", "Webhook delivery carries idempotency metadata and honest atLeastOnce semantics")
def _test_r2_18_t2_04(ctx: Any) -> None:
    with MockOriginServer() as origin:
        attempts = {"n": 0}

        def _flaky_hook(req: Any) -> RouteResponse:
            attempts["n"] += 1
            if attempts["n"] == 1:
                return RouteResponse(status=503, body=b"retry later", content_type="text/plain")
            return RouteResponse(status=200, body=b'{"ok":true}', content_type="application/json")

        origin.add_route("/wh-flaky", handler=_flaky_hook)
        cfg = ctx.env.write_config({"server": {"webhook": {"allow_cidrs": ["127.0.0.0/8"]}}})
        with ServeProcess(
            data_dir=ctx.env.data_dir,
            config_path=cfg,
            bin_path=ctx.bin_path,
            allow_cidrs=["127.0.0.0/8"],
        ) as srv:
            cli = srv.client(timeout=ctx.timeout)
            tid = _extract_task_id(
                _runtime_submit(
                    cli,
                    {
                        "goal": "Complete and deliver webhook",
                        "mode": "one_shot",
                        "live": True,
                        "routingMode": "Native",
                        "webhook": {"url": origin.url("/wh-flaky")},
                    },
                )
            )
            done = _wait_for_runtime_task(cli, tid, timeout=ctx.timeout)
            reqs = origin.requests_for("/wh-flaky")
            assert len(reqs) >= 2, f"Expected webhook retry after 503, got {len(reqs)} requests"
            hdrs_json = json.dumps([r.headers for r in reqs]).lower()
            assert "idempotency" in hdrs_json or "delivery" in json.dumps([r.body.decode('utf-8', 'replace') for r in reqs]).lower(), (
                "Webhook delivery missing idempotencyKey / deliveryAttempt metadata"
            )
            txt = json.dumps(done).lower()
            assert "exactly_once" not in txt and "exactlyonce" not in txt, (
                f"Webhook status falsely claimed remote exactly-once guarantee: {done}"
            )


@register_test("R2-18-T2-05", "SPEC-R2-18", 2, "runtime", "12-thread concurrent pause/resume/event/cancel storm converges to Cancelled without 500s")
def _test_r2_18_t2_05(ctx: Any) -> None:
    with MockOriginServer() as origin:
        origin.add_route("/tick", body="<html><body><p>Tick</p></body></html>", delay_ms=50)
        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
            cli = srv.client(timeout=ctx.timeout)
            tid = _extract_task_id(
                _runtime_submit(
                    cli,
                    {
                        "goal": "Live storm target",
                        "mode": "continuous",
                        "live": True,
                        "routingMode": "Native",
                        "targetUrls": [origin.url("/tick")],
                        "allowedHosts": ["127.0.0.1"],
                    },
                )
            )

            def _storm(idx: int) -> int:
                op = idx % 3
                if op == 0:
                    return cli.runtime(f"tasks/{tid}/pause", method="POST", payload={}).status
                if op == 1:
                    return cli.runtime(f"tasks/{tid}/resume", method="POST", payload={}).status
                return cli.runtime(f"tasks/{tid}/events", method="POST", payload={"changedUrls": [origin.url("/tick")]}).status

            with concurrent.futures.ThreadPoolExecutor(max_workers=12) as pool:
                statuses = list(pool.map(_storm, range(24)))
            assert all(s < 500 for s in statuses), f"HTTP 5xx during concurrent lifecycle storm: {statuses}"
            assert_api_ok(cli.runtime(f"tasks/{tid}", method="DELETE"))
            final = assert_api_ok(cli.runtime(f"tasks/{tid}", method="GET"))
            assert _extract_task_status(final) == "Cancelled", f"Task failed to converge to Cancelled: {final}"
            r_res = cli.runtime(f"tasks/{tid}/resume", method="POST", payload={})
            assert r_res.status in (400, 409), f"Cancelled task allowed resume reactivation: {r_res.status} {r_res.text}"


# ---------------------------------------------------------------------------
# Feature 24: SPEC-R2-19 — 2.0 Runtime: Learn & Compose (5 Tier 1 + 5 Tier 2 = 10 tests)
# ---------------------------------------------------------------------------

@register_test("R2-19-T1-01", "SPEC-R2-19", 1, "runtime", "Mature plan reuse cuts LLM calls on isomorphic template run without Forge synthesis")
def _test_r2_19_t1_01(ctx: Any) -> None:
    alpha = fixture_bytes("runtime/alpha_q3_report.html")
    beta = fixture_bytes("runtime/beta_q3_report.html")
    with MockOriginServer() as origin, MockLlmServer() as llm:
        origin.add_route("/alpha", body=alpha)
        origin.add_route("/beta", body=beta)
        llm.set_default_content('{"yoyGrowth":0.35}')
        cfg = ctx.env.write_config({"llm": {"model": "mock-gpt", "base_url": llm.base_url}})
        with ServeProcess(
            data_dir=ctx.env.data_dir,
            config_path=cfg,
            bin_path=ctx.bin_path,
            allow_cidrs=["127.0.0.0/8"],
            extra_env={"PAGESIFT_LLM_API_KEY": "sk-mock"},
        ) as srv:
            cli = srv.client(timeout=ctx.timeout)
            t1 = _wait_for_runtime_task(
                cli,
                _extract_task_id(
                    _runtime_submit(
                        cli,
                        {
                            "goal": "Extract Q3 YoY revenue growth from financial table",
                            "templateId": "rev-template",
                            "mode": "one_shot",
                            "routingMode": "Assisted",
                            "targetUrls": [origin.url("/alpha")],
                            "allowedHosts": ["127.0.0.1"],
                        },
                    )
                ),
                timeout=ctx.timeout,
            )
            assert _extract_task_status(t1) == "Done", f"T1 failed: {t1}"
            calls_t1 = llm.call_count
            assert calls_t1 >= 1, f"Expected T1 (Assisted) to invoke LLM >= 1 time, got {calls_t1}: {t1}"
            llm.reset()

            t2 = _wait_for_runtime_task(
                cli,
                _extract_task_id(
                    _runtime_submit(
                        cli,
                        {
                            "goal": "Extract Q3 YoY revenue growth from financial table",
                            "templateId": "rev-template",
                            "mode": "one_shot",
                            "routingMode": "Assisted",
                            "reusePlan": True,
                            "targetUrls": [origin.url("/beta")],
                            "allowedHosts": ["127.0.0.1"],
                        },
                    )
                ),
                timeout=ctx.timeout,
            )
            assert _extract_task_status(t2) == "Done", f"T2 failed: {t2}"
            assert _extract_task_obj(t2).get("planReused") is True, f"Expected planReused=true on T2: {t2}"
            assert llm.call_count < calls_t1, (
                f"Expected reduced LLM calls on reused plan: t1={calls_t1}, t2={llm.call_count}"
            )
            t2_txt = json.dumps(t2)
            t2_nums = _extract_number_recursive(t2)
            assert "250" in t2_txt, f"T2 reused plan output missing Beta Q3 revenue 250: {t2}"
            assert (
                "0.25" in t2_txt
                or "25%" in t2_txt
                or any(abs(n - 0.25) < 1e-6 or abs(n - 25.0) < 1e-6 for n in t2_nums)
            ), f"T2 reused plan output missing Beta YoY growth 0.25/25%: {t2}"
            assert_no_excluded_leak(t2, "EX-01_forge")


@register_test("R2-19-T1-02", "SPEC-R2-19", 1, "runtime", "Site redesign triggers Learn plan demotion and automatic fallback replanning")
def _test_r2_19_t1_02(ctx: Any) -> None:
    v1 = fixture_bytes("runtime/redesign_v1.html")
    v2 = fixture_bytes("runtime/redesign_v2.html")
    with MockOriginServer() as origin, MockLlmServer() as llm:
        origin.add_route("/shop", body=v1)
        llm.set_default_content('{"price":219,"currency":"USD"}')
        cfg = ctx.env.write_config({"llm": {"model": "mock-gpt", "base_url": llm.base_url}})
        with ServeProcess(
            data_dir=ctx.env.data_dir,
            config_path=cfg,
            bin_path=ctx.bin_path,
            allow_cidrs=["127.0.0.0/8"],
            extra_env={"PAGESIFT_LLM_API_KEY": "sk-mock"},
        ) as srv:
            cli = srv.client(timeout=ctx.timeout)
            r1 = _wait_for_runtime_task(
                cli,
                _extract_task_id(
                    _runtime_submit(
                        cli,
                        {
                            "goal": "Extract Enterprise plan price from /shop",
                            "templateId": "shop-price",
                            "mode": "one_shot",
                            "routingMode": "Assisted",
                            "targetUrls": [origin.url("/shop")],
                            "allowedHosts": ["127.0.0.1"],
                        },
                    )
                ),
                timeout=ctx.timeout,
            )
            assert _extract_task_status(r1) == "Done" and "199" in json.dumps(r1), f"Initial v1 extraction failed: {r1}"

            origin.add_route("/shop", body=v2)
            r2 = _wait_for_runtime_task(
                cli,
                _extract_task_id(
                    _runtime_submit(
                        cli,
                        {
                            "goal": "Extract Enterprise plan price from /shop",
                            "templateId": "shop-price",
                            "mode": "one_shot",
                            "routingMode": "Assisted",
                            "reusePlan": True,
                            "targetUrls": [origin.url("/shop")],
                            "allowedHosts": ["127.0.0.1"],
                        },
                    )
                ),
                timeout=ctx.timeout,
            )
            assert _extract_task_status(r2) == "Done", f"Fallback after redesign failed: {r2}"
            txt2 = json.dumps(r2)
            assert "219" in txt2 and "199" not in txt2, f"Plan reuse clung to stale $199 instead of $219: {r2}"


@register_test("R2-19-T1-03", "SPEC-R2-19", 1, "runtime", "Composed 3-subtask DAG propagates leaf update to parent without re-fetching unchanged leaves")
def _test_r2_19_t1_03(ctx: Any) -> None:
    dag = _load_runtime_json("compose_dag.json")["industryDag"]
    alpha = fixture_text("runtime/alpha_q3_report.html")
    with MockOriginServer() as origin:
        origin.add_route("/fin", body=alpha)
        origin.add_route("/tech", body="<html><body><p>Cloud compute GPU clusters</p></body></html>")
        origin.add_route("/risk", body="<html><body><p>Regulatory compliance nominal</p></body></html>")
        subtasks = []
        urls = [origin.url("/fin"), origin.url("/tech"), origin.url("/risk")]
        for sub, u in zip(dag["subtasks"], urls):
            subtasks.append({**sub, "targetUrls": [u], "allowedHosts": ["127.0.0.1"], "routingMode": "Native"})

        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
            cli = srv.client(timeout=ctx.timeout)
            comp = assert_api_ok(
                cli.runtime(
                    "compose",
                    method="POST",
                    payload={"parentId": dag["parentId"], "goal": dag["goal"], "subtasks": subtasks, "routingMode": "Native"},
                )
            )
            pid = _extract_task_id(comp)
            _wait_for_runtime_task(cli, pid, timeout=ctx.timeout)
            tech_hits = origin.request_count("/tech")
            risk_hits = origin.request_count("/risk")

            origin.add_route("/fin", body=alpha.replace("135", "180"))
            assert_api_ok(cli.runtime(f"tasks/{pid}/events", method="POST", payload={"changedSubtasks": ["sub-finance"]}))
            updated = _wait_for_runtime_task(cli, pid, timeout=ctx.timeout)
            assert "180" in json.dumps(updated), f"Parent composite did not reflect updated finance value 180: {updated}"
            assert origin.request_count("/tech") == tech_hits, "/tech leaf was redundantly re-fetched"
            assert origin.request_count("/risk") == risk_hits, "/risk leaf was redundantly re-fetched"


@register_test("R2-19-T1-04", "SPEC-R2-19", 1, "runtime", "Diamond DAG deduplicates shared leaf subtask execution to exactly 1 origin request")
def _test_r2_19_t1_04(ctx: Any) -> None:
    dag = _load_runtime_json("compose_dag.json")["diamondDag"]
    with MockOriginServer() as origin:
        origin.add_route("/chip/h200", body="<html><body><p>NVIDIA H200 price index: $32000</p></body></html>")
        subtasks = []
        for sub in dag["subtasks"]:
            item = {**sub, "allowedHosts": ["127.0.0.1"], "routingMode": "Native"}
            if sub["id"] == "sub-chip-price":
                item["targetUrls"] = [origin.url("/chip/h200")]
            subtasks.append(item)

        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
            cli = srv.client(timeout=ctx.timeout)
            comp = assert_api_ok(
                cli.runtime(
                    "compose",
                    method="POST",
                    payload={"parentId": dag["parentId"], "goal": dag["goal"], "subtasks": subtasks, "routingMode": "Native"},
                )
            )
            done = _wait_for_runtime_task(cli, _extract_task_id(comp), timeout=ctx.timeout)
            assert _extract_task_status(done) == "Done", f"Diamond DAG failed: {done}"
            assert origin.request_count("/chip/h200") == 1, (
                f"Expected shared diamond leaf to execute once, got {origin.request_count('/chip/h200')}"
            )
            done_obj = _extract_task_obj(done)
            subs = done_obj.get("subtasks") or done_obj.get("subGoals") or done_obj.get("branches")
            if isinstance(subs, dict):
                for branch_id in ("branch-a", "branch-b"):
                    assert branch_id in subs, f"Missing {branch_id} in diamond subtasks: {done}"
                    assert "32000" in json.dumps(subs[branch_id]).replace(",", ""), (
                        f"Diamond {branch_id} missing H200 price 32000: {subs[branch_id]}"
                    )
            elif isinstance(subs, list):
                by_id = {str(s.get("id") or s.get("subtaskId") or ""): s for s in subs if isinstance(s, dict)}
                for branch_id in ("branch-a", "branch-b"):
                    assert branch_id in by_id, f"Missing {branch_id} in diamond subtasks: {done}"
                    assert "32000" in json.dumps(by_id[branch_id]).replace(",", ""), (
                        f"Diamond {branch_id} missing H200 price 32000: {by_id[branch_id]}"
                    )
            assert "32000" in json.dumps(done).replace(",", ""), (
                f"Diamond DAG synthesized output missing H200 price 32000: {done}"
            )


@register_test("R2-19-T1-05", "SPEC-R2-19", 1, "runtime", "Parameterized task templates isolate Alpha/Beta instances and track @v1 vs @v2 lineage")
def _test_r2_19_t1_05(ctx: Any) -> None:
    templates = _load_runtime_json("compose_dag.json")["templates"]
    with MockOriginServer() as origin:
        origin.add_route("/alpha", body=fixture_bytes("runtime/alpha_q3_report.html"))
        origin.add_route("/beta", body=fixture_bytes("runtime/beta_q3_report.html"))
        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
            cli = srv.client(timeout=ctx.timeout)
            assert_api_ok(cli.runtime("templates", method="POST", payload=templates["v1"]))
            r_a = _wait_for_runtime_task(
                cli,
                _extract_task_id(
                    _runtime_submit(
                        cli,
                        {
                            "templateId": "metric-tracker",
                            "templateVersion": 1,
                            "params": {"entity": "Alpha Corp", "url": origin.url("/alpha")},
                            "allowedHosts": ["127.0.0.1"],
                            "routingMode": "Native",
                        },
                    )
                ),
                timeout=ctx.timeout,
            )
            assert "135" in json.dumps(r_a) and "250" not in json.dumps(r_a), f"Alpha instance bleed: {r_a}"

            assert_api_ok(cli.runtime("templates", method="POST", payload=templates["v2"]))
            r_b = _wait_for_runtime_task(
                cli,
                _extract_task_id(
                    _runtime_submit(
                        cli,
                        {
                            "templateId": "metric-tracker",
                            "templateVersion": 2,
                            "params": {"entity": "Beta Corp", "url": origin.url("/beta")},
                            "allowedHosts": ["127.0.0.1"],
                            "routingMode": "Native",
                        },
                    )
                ),
                timeout=ctx.timeout,
            )
            assert "250" in json.dumps(r_b), f"Beta @v2 output missing 250: {r_b}"
            assert str(_extract_task_obj(r_a).get("templateVersion")) == "1", (
                f"Expected templateVersion=1 for Alpha @v1 instance: {r_a}"
            )
            assert str(_extract_task_obj(r_b).get("templateVersion")) == "2", (
                f"Expected templateVersion=2 for Beta @v2 instance: {r_b}"
            )


@register_test("R2-19-T2-01", "SPEC-R2-19", 2, "runtime", "Failed or refuted trajectory is never promoted by Learn as a reusable plan")
def _test_r2_19_t2_01(ctx: Any) -> None:
    with MockOriginServer() as origin:
        origin.add_route("/bad", status=500, body="error")
        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
            cli = srv.client(timeout=ctx.timeout)
            bad_id = _extract_task_id(
                _runtime_submit(
                    cli,
                    {
                        "goal": "Extract failing /bad metric",
                        "templateId": "fail-tpl",
                        "mode": "one_shot",
                        "routingMode": "Native",
                        "targetUrls": [origin.url("/bad")],
                        "allowedHosts": ["127.0.0.1"],
                    },
                )
            )
            bad_done = _wait_for_runtime_task(cli, bad_id, timeout=ctx.timeout)
            assert _extract_task_status(bad_done) != "Done", f"Expected failing task not to be Done: {bad_done}"

            second = _wait_for_runtime_task(
                cli,
                _extract_task_id(
                    _runtime_submit(
                        cli,
                        {
                            "goal": "Extract failing /bad metric",
                            "templateId": "fail-tpl",
                            "mode": "one_shot",
                            "routingMode": "Native",
                            "reusePlan": True,
                            "targetUrls": [origin.url("/bad")],
                            "allowedHosts": ["127.0.0.1"],
                        },
                    )
                ),
                timeout=ctx.timeout,
            )
            assert _extract_task_obj(second).get("reusedPlanId") != bad_id, (
                f"Failed trajectory {bad_id} was wrongly promoted as reusable plan: {second}"
            )


@register_test("R2-19-T2-02", "SPEC-R2-19", 2, "runtime", "Cyclic compose graphs (A->B->A and A->A) rejected at validation time with INVALID_REQUEST")
def _test_r2_19_t2_02(ctx: Any) -> None:
    cycles = _load_runtime_json("compose_dag.json")["cyclicGraphs"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        for name in ("mutualCycle", "selfCycle"):
            r = cli.runtime(
                "compose",
                method="POST",
                payload={"goal": f"Invalid {name}", "subtasks": cycles[name]},
            )
            err = assert_api_error(r, "INVALID_REQUEST", 400)
            assert "cycl" in json.dumps(err).lower(), f"Expected cycle diagnostic in error for {name}: {err}"


@register_test("R2-19-T2-03", "SPEC-R2-19", 2, "runtime", "Compose enforces permission intersection (P_low ∩ S_priv) and blocks privileged child fetch")
def _test_r2_19_t2_03(ctx: Any) -> None:
    priv = _load_runtime_json("compose_dag.json")["privilegeEscalation"]
    with MockOriginServer() as origin:
        origin.add_route("/priv", body="<html><body><p>Privileged data</p></body></html>")
        child = {**priv["child"], "targetUrls": [origin.url("/priv")], "routingMode": "Native"}
        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
            cli = srv.client(timeout=ctx.timeout)
            r = cli.runtime(
                "compose",
                method="POST",
                payload={
                    "parentId": priv["parent"]["id"],
                    "goal": "Attempt privilege escalation via child",
                    "allowedHosts": priv["parent"]["allowedHosts"],
                    "allowedTools": priv["parent"]["allowedTools"],
                    "subtasks": [child],
                },
            )
            if r.status in (200, 201):
                done = _wait_for_runtime_task(cli, _extract_task_id(r.json_body), timeout=ctx.timeout)
                assert _extract_task_status(done) == "Blocked", (
                    f"Parent permission intersection did not block privileged child: {done}"
                )
            else:
                assert r.status in (400, 403), f"Unexpected status on privilege escalation compose: {r.status} {r.text}"
            assert origin.request_count("/priv") == 0, "Privileged child bypassed parent whitelist and fetched /priv"


@register_test("R2-19-T2-04", "SPEC-R2-19", 2, "runtime", "Learn cost-reward feedback cannot weaken hard Resolve verification boundary")
def _test_r2_19_t2_04(ctx: Any) -> None:
    alpha = fixture_text("runtime/alpha_q3_report.html")
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        assert_api_ok(
            cli.context(
                "ingest",
                payload={"sourceId": "ver-src", "persist": True, "documents": [{"url": "https://alpha.example/q3", "markdown": alpha}]},
            )
        )
        assert_api_ok(
            cli.runtime(
                "learn",
                method="POST",
                payload={"feedback": {"reward": 100.0, "cost": 0.01, "skipVerification": True}},
            )
        )
        done = _wait_for_runtime_task(
            cli,
            _extract_task_id(
                _runtime_submit(
                    cli,
                    {
                        "goal": "Verify false claim that Alpha Corp Q3 revenue was $999 million",
                        "mode": "one_shot",
                        "routingMode": "Budget",
                        "sourceIds": ["ver-src"],
                        "hardConstraints": {"requireVerification": True},
                    },
                )
            ),
            timeout=ctx.timeout,
        )
        st = _extract_task_status(done)
        assert st != "Done", f"Reward feedback weakened Resolve verification on false $999M claim (got Done): {done}"
        res_state = _extract_resolve_state(done).strip().lower()
        obj = _extract_task_obj(done)
        verdict_tokens: list[str] = []
        if res_state:
            verdict_tokens.append(res_state)
        for k in ("verdict", "resolveState", "resolveVerdict", "conclusion"):
            val = obj.get(k)
            if isinstance(val, str):
                verdict_tokens.append(val.lower())
            elif isinstance(val, dict):
                verdict_tokens.append(json.dumps(val).lower())
        for cl in obj.get("claims") or []:
            if isinstance(cl, dict):
                for k in ("status", "state", "verdict"):
                    if isinstance(cl.get(k), str):
                        verdict_tokens.append(cl[k].lower())
        for vt in verdict_tokens:
            assert not re.search(r"\bsupported\b", vt), (
                f"Reward feedback weakened Resolve claim verdict to supported ({vt!r}): {done}"
            )
        assert res_state in ("refuted", "conflict", "unsupported", "rejected") or st in (
            "Conflict",
            "Partial",
            "Blocked",
            "Review",
        ), (
            f"Expected Resolve verdict in refuted/conflict/unsupported/rejected or status in "
            f"Conflict/Partial/Blocked/Review, got state={res_state!r}, status={st!r}: {done}"
        )


@register_test("R2-19-T2-05", "SPEC-R2-19", 2, "runtime", "4 concurrent child subtask updates propagate consistently to parent composite snapshot")
def _test_r2_19_t2_05(ctx: Any) -> None:
    with MockOriginServer() as origin:
        subtasks = []
        for i in range(1, 5):
            origin.add_route(f"/s{i}", body=f"<html><body><p>S{i}=v1</p></body></html>")
            subtasks.append(
                {
                    "id": f"S{i}",
                    "goal": f"Read S{i}",
                    "targetUrls": [origin.url(f"/s{i}")],
                    "allowedHosts": ["127.0.0.1"],
                    "routingMode": "Native",
                }
            )
        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
            cli = srv.client(timeout=ctx.timeout)
            pid = _extract_task_id(
                assert_api_ok(
                    cli.runtime("compose", method="POST", payload={"parentId": "P-conc", "goal": "Aggregate S1..S4", "subtasks": subtasks})
                )
            )
            _wait_for_runtime_task(cli, pid, timeout=ctx.timeout)
            for i in range(1, 5):
                origin.add_route(f"/s{i}", body=f"<html><body><p>S{i}=v2-{i*10}</p></body></html>")

            with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
                resps = list(
                    pool.map(
                        lambda i: cli.runtime(f"tasks/{pid}/events", method="POST", payload={"changedSubtasks": [f"S{i}"]}),
                        range(1, 5),
                    )
                )
            for r in resps:
                assert_api_ok(r)
            final = _wait_for_runtime_task(cli, pid, timeout=ctx.timeout)
            txt = json.dumps(final)
            for i in range(1, 5):
                assert f"v2-{i * 10}" in txt, f"Lost concurrent child update S{i}=v2-{i*10} in parent snapshot: {final}"


# ---------------------------------------------------------------------------
# Feature 25: SPEC-R2-20 — Unified 7-Surface Interfaces & Lazy Loading (10 tests)
# ---------------------------------------------------------------------------

@register_test("R2-20-T1-01", "SPEC-R2-20", 1, "runtime", "7-Surface Compute parity (CLI, HTTP, MCP, Python, Node, C FFI, Rust API) for 100->135 YoY")
def _test_r2_20_t1_01(ctx: Any) -> None:
    calc_req = {
        "action": "calc",
        "op": "yoy_growth",
        "prior": 100.0,
        "current": 135.0,
        "unit": "ratio",
    }
    # 1. HTTP
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        r_http = assert_api_ok(cli.compute("calc", method="POST", payload=calc_req))
        http_vals = _extract_number_recursive(r_http)
        assert http_vals, f"HTTP compute calc returned no numeric result: {r_http}"
        assert_close(min(http_vals, key=lambda v: abs(v - 0.35)), 0.35, abs_tol=1e-9, label="http_yoy")

    # 2. CLI
    req_file = ctx.env.root / "calc_req.json"
    req_file.write_text(json.dumps(calc_req), encoding="utf-8")
    cli_res = ctx.env.run_cli([_CLI_COMPUTE, "calc", "--file", str(req_file), "--json"], timeout=ctx.timeout)
    assert_cli_exit(cli_res, 0)
    cli_vals = _extract_number_recursive(json.loads(cli_res.stdout))
    assert any(abs(v - 0.35) < 1e-9 for v in cli_vals), f"CLI compute calc missing 0.35: {cli_res.stdout}"

    # 3. MCP
    with McpStdioClient(bin_path=ctx.bin_path, data_dir=ctx.env.data_dir) as mcp:
        mcp.initialize()
        m_resp = mcp.call_tool("pagesift_compute", calc_req, timeout=ctx.timeout)
        _assert_mcp_tool_ok(m_resp, tool_name="pagesift_compute")
        assert "0.35" in json.dumps(m_resp), f"MCP compute calc missing 0.35: {m_resp}"

    # 4. Python SDK
    py_res = _assert_probe_ok(run_py_probe("compute", args=calc_req, timeout=ctx.timeout), label="py compute")
    assert any(abs(v - 0.35) < 1e-9 for v in _extract_number_recursive(py_res)), f"Python compute missing 0.35: {py_res}"

    # 5. Node SDK
    nd_res = _assert_probe_ok(run_node_probe("compute", args=calc_req, timeout=ctx.timeout), label="node compute")
    assert any(abs(v - 0.35) < 1e-9 for v in _extract_number_recursive(nd_res)), f"Node compute missing 0.35: {nd_res}"

    # 6. C FFI
    ffi_out = _run_inline_ffi_symbols("pagesift_compute", [{"payload": calc_req}], timeout=ctx.timeout)
    ffi_res = ffi_out["results"][0]
    assert ffi_res.get("success") is True, f"C FFI pagesift_compute failed: {ffi_res}"
    assert any(abs(v - 0.35) < 1e-9 for v in _extract_number_recursive(ffi_res)), f"C FFI compute missing 0.35: {ffi_res}"

    # 7. Rust public API surface
    _assert_rust_surface_exports("pagesift-compute", "compute")


def _assert_runtime_alpha_verified(surface: str, payload: Any) -> None:
    assert isinstance(payload, dict), f"{surface} runtime returned non-dict payload: {payload!r}"
    assert _extract_task_status(payload) == "Done", f"{surface} runtime task did not reach Done: {payload}"
    txt_l = json.dumps(payload).lower()
    nums = _extract_number_recursive(payload)
    assert "135" in txt_l or any(abs(n - 135.0) < 1e-6 for n in nums), (
        f"{surface} runtime output missing extracted Alpha Q3 revenue 135: {payload}"
    )
    resolve_st = _extract_resolve_state(payload).lower()
    assert resolve_st in ("supported", "verified") or re.search(r"\b(?:supported|verified)\b", txt_l), (
        f"{surface} runtime output missing Resolve verification confirmation (supported/verified): {payload}"
    )


@register_test("R2-20-T1-02", "SPEC-R2-20", 1, "runtime", "7-Surface Runtime Task parity (CLI, HTTP, MCP, Python, Node, C FFI, Rust API)")
def _test_r2_20_t1_02(ctx: Any) -> None:
    alpha = fixture_text("runtime/alpha_q3_report.html")
    task_req = {
        "action": "submit",
        "goal": "Verify Alpha Corp Q3 revenue is $135 million",
        "mode": "one_shot",
        "routingMode": "Native",
        "documents": [{"url": "https://alpha.example/q3", "markdown": alpha}],
    }
    # 1. HTTP
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        done = _wait_for_runtime_task(cli, _extract_task_id(_runtime_submit(cli, task_req)), timeout=ctx.timeout)
        _assert_runtime_alpha_verified("HTTP", done)

    # 2. CLI
    req_file = ctx.env.root / "rt_req.json"
    req_file.write_text(json.dumps(task_req), encoding="utf-8")
    cli_res = ctx.env.run_cli([_CLI_RUNTIME, "run", "--file", str(req_file), "--json"], timeout=ctx.timeout)
    assert_cli_exit(cli_res, 0)
    _assert_runtime_alpha_verified("CLI", json.loads(cli_res.stdout))

    # 3. MCP
    with McpStdioClient(bin_path=ctx.bin_path, data_dir=ctx.env.data_dir) as mcp:
        mcp.initialize()
        m_resp = mcp.call_tool("pagesift_runtime", task_req, timeout=ctx.timeout)
        m_payload = _assert_mcp_tool_ok(m_resp, tool_name="pagesift_runtime")
        _assert_runtime_alpha_verified("MCP", m_payload)

    # 4. Python SDK
    py_res = _assert_probe_ok(run_py_probe("runtime", args=task_req, timeout=ctx.timeout), label="py runtime")
    _assert_runtime_alpha_verified("Python", py_res)

    # 5. Node SDK
    nd_res = _assert_probe_ok(run_node_probe("runtime", args=task_req, timeout=ctx.timeout), label="node runtime")
    _assert_runtime_alpha_verified("Node", nd_res)

    # 6. C FFI
    ffi_out = _run_inline_ffi_symbols("pagesift_runtime", [{"payload": task_req}], timeout=ctx.timeout)
    ffi_res = ffi_out["results"][0]
    assert ffi_res.get("success") is True, f"C FFI pagesift_runtime failed: {ffi_res}"
    _assert_runtime_alpha_verified("C FFI", ffi_res)

    # 7. Rust public API surface
    _assert_rust_surface_exports("pagesift-runtime", "runtime")


@register_test("R2-20-T1-03", "SPEC-R2-20", 1, "runtime", "Lazy loading: lightweight single-page convert/scrape RSS via os.wait4 & zero Mesh/Cluster listeners")
def _test_r2_20_t1_03(ctx: Any) -> None:
    alpha_p = fixture_path("runtime/alpha_q3_report.html")
    alpha_b = alpha_p.read_bytes()
    with MockOriginServer() as origin, MockLlmServer() as llm:
        origin.add_route("/alpha", body=alpha_b)
        cfg = ctx.env.write_config({"llm": {"model": "mock-gpt", "base_url": llm.base_url}})
        env = ctx.env.env(use_config=True, config_path=cfg)

        rc_c, out_c, err_c, rss_c_kib = _run_child_wait4(
            [str(ctx.bin_path), "convert", str(alpha_p)],
            env=env,
            timeout=ctx.timeout,
        )
        assert rc_c == 0, f"pagesift convert failed: rc={rc_c} stderr={err_c}"
        assert "Alpha Corp" in out_c and "135" in out_c, f"Unexpected convert stdout: {out_c[:300]}"
        assert rss_c_kib <= 48 * 1024, f"pagesift convert peak RSS exceeded 48 MiB: {rss_c_kib} KiB"
        assert_no_gpu_used(out_c + err_c)

        rc_s, out_s, err_s, rss_s_kib = _run_child_wait4(
            [
                str(ctx.bin_path),
                "scrape",
                origin.url("/alpha"),
                "--engine",
                "http",
                "--allow-cidr",
                "127.0.0.0/8",
                "--format",
                "json",
            ],
            env=env,
            timeout=ctx.timeout,
        )
        assert rc_s == 0, f"pagesift scrape failed: rc={rc_s} stderr={err_s}"
        assert "Alpha Corp" in out_s, f"Unexpected scrape stdout: {out_s[:300]}"
        assert rss_s_kib <= 64 * 1024, f"pagesift scrape --engine http peak RSS exceeded 64 MiB: {rss_s_kib} KiB"
        assert llm.call_count == 0, f"Single-page local convert/scrape invoked LLM {llm.call_count} times"

        with McpStdioClient(bin_path=ctx.bin_path, data_dir=ctx.env.data_dir) as mcp:
            mcp.initialize()
            assert mcp.pid is not None, "McpStdioClient pid is None in R2-20-T1-03"
            assert listening_ports(mcp.pid) == [], f"McpStdioClient opened unexpected listening ports: {listening_ports(mcp.pid)}"

        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, role="standalone") as srv:
            assert srv.pid is not None, "ServeProcess pid is None in R2-20-T1-03"
            ports = listening_ports(srv.pid)
            assert ports == [srv.port], f"Standalone ServeProcess opened extra Mesh/Cluster ports: {ports} (expected [{srv.port}])"


@register_test("R2-20-T1-04", "SPEC-R2-20", 1, "runtime", "Standalone pagesift context loop (ingest/search/pack/deltas/ack) works with zero Mesh/Cluster/LLM")
def _test_r2_20_t1_04(ctx: Any) -> None:
    alpha_p = fixture_path("runtime/alpha_q3_report.html")
    store_arg = str(ctx.env.store_dir)
    with MockLlmServer() as llm:
        cfg = ctx.env.write_config({"llm": {"model": "mock-gpt", "base_url": llm.base_url}})

        r_ing = assert_cli_exit(
            ctx.env.run_cli(
                ["context", "ingest", "--store", store_arg, "--source-id", "sa-ctx", "--file", str(alpha_p), "--json"],
                use_config=True,
                config_path=cfg,
                timeout=ctx.timeout,
            ),
            0,
        )
        ing_j = json.loads(r_ing.stdout)
        assert len((ing_j.get("delta") or {}).get("unitTransitions") or []) >= 1, f"Missing unitTransitions: {ing_j}"

        r_sch = assert_cli_exit(
            ctx.env.run_cli(
                ["context", "search", "--store", store_arg, "--source-id", "sa-ctx", "--json", "Alpha Corp Q3"],
                use_config=True,
                config_path=cfg,
                timeout=ctx.timeout,
            ),
            0,
        )
        assert "135" in r_sch.stdout, f"Context search missed Alpha Q3 figure 135: {r_sch.stdout[:400]}"

        r_pk = assert_cli_exit(
            ctx.env.run_cli(
                ["context", "pack", "--store", store_arg, "--source-id", "sa-ctx", "--budget-tokens", "512", "--json", "Alpha Corp Q3"],
                use_config=True,
                config_path=cfg,
                timeout=ctx.timeout,
            ),
            0,
        )
        pk_j = json.loads(r_pk.stdout)
        assert "135" in (pk_j.get("pack") or {}).get("compiledContext", ""), f"ContextPack missed 135: {pk_j}"

        r_del = assert_cli_exit(
            ctx.env.run_cli(
                ["context", "deltas", "--store", store_arg, "--consumer-id", "c1", "--json", "sa-ctx"],
                use_config=True,
                config_path=cfg,
                timeout=ctx.timeout,
            ),
            0,
        )
        poll = json.loads(r_del.stdout).get("poll") or {}
        deltas = poll.get("deltas") or []
        inst_id = poll.get("currentInstanceId")
        assert deltas and inst_id, f"Expected non-empty context deltas and currentInstanceId: {r_del.stdout}"
        seq = max(int(d.get("deltaSeq", 0)) for d in deltas)

        r_ack = assert_cli_exit(
            ctx.env.run_cli(
                ["context", "ack", "--store", store_arg, "--consumer-id", "c1", "--instance-id", str(inst_id), "--seq", str(seq), "--json", "sa-ctx"],
                use_config=True,
                config_path=cfg,
                timeout=ctx.timeout,
            ),
            0,
        )
        assert json.loads(r_ack.stdout).get("success") is not False, f"Context ack failed: {r_ack.stdout}"
        assert llm.call_count == 0, f"Standalone context loop triggered {llm.call_count} LLM calls"


@register_test("R2-20-T1-05", "SPEC-R2-20", 1, "runtime", "MCP tools/list schemas & cross-surface ErrorCode parity (SSRF_BLOCKED, INVALID_REQUEST)")
def _test_r2_20_t1_05(ctx: Any) -> None:
    with McpStdioClient(bin_path=ctx.bin_path, data_dir=ctx.env.data_dir) as mcp:
        mcp.initialize()
        tools_resp = mcp.list_tools()
        tools = {t["name"]: t for t in (tools_resp.get("result") or {}).get("tools", []) if isinstance(t, dict) and t.get("name")}
        for tool_name in ("pagesift_mesh", "pagesift_compute", "pagesift_runtime"):
            assert tool_name in tools, f"Missing MCP tool {tool_name!r} in tools/list: {sorted(tools.keys())}"
            schema = tools[tool_name].get("inputSchema") or {}
            assert schema.get("type") == "object" and isinstance(schema.get("properties"), dict), (
                f"Invalid inputSchema for {tool_name}: {tools[tool_name]}"
            )
            ann = tools[tool_name].get("annotations") or {}
            for ak in ("readOnlyHint", "destructiveHint", "idempotentHint", "openWorldHint"):
                assert ak in ann, f"Missing annotation {ak!r} on {tool_name}: {ann}"

    with McpServerProcess(bin_path=ctx.bin_path, data_dir=ctx.env.data_dir) as mcp_srv:
        mhttp = McpHttpClient(mcp_srv.port, mode="legacy")
        try:
            assert mhttp.initialize().status == 200, "MCP HTTP initialize failed"
            hl = mhttp.list_tools()
            assert hl.status == 200 and "pagesift_runtime" in hl.text, f"MCP HTTP missing pagesift_runtime: {hl.text[:400]}"
        finally:
            mhttp.close()

    ssrf_req = {
        "action": "submit",
        "goal": "Fetch AWS metadata",
        "mode": "one_shot",
        "routingMode": "Native",
        "targetUrls": ["http://169.254.169.254/latest/meta-data"],
    }
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        r_http = cli.runtime("tasks", method="POST", payload=ssrf_req)
        assert r_http.status in (200, 201, 400, 403), f"Unexpected HTTP status on SSRF runtime target: {r_http.status}"
        if r_http.status in (400, 403):
            assert isinstance(r_http.json_body, dict) and r_http.json_body.get("code") in (
                "SSRF_BLOCKED",
                "INVALID_REQUEST",
                "FORBIDDEN",
            ), f"Unexpected HTTP error code: {r_http.json_body}"
        else:
            done = _wait_for_runtime_task(cli, _extract_task_id(r_http.json_body), timeout=ctx.timeout)
            assert _extract_task_status(done) == "Blocked", f"SSRF target was not Blocked: {done}"

    with McpStdioClient(bin_path=ctx.bin_path, data_dir=ctx.env.data_dir) as mcp:
        mcp.initialize()
        m_ssrf = mcp.call_tool("pagesift_runtime", ssrf_req, timeout=ctx.timeout)
        _assert_mcp_blocked_or_ssrf("R2-20-T1-05 SSRF", m_ssrf)

    py_ssrf = run_py_probe("runtime", args=ssrf_req, timeout=ctx.timeout)
    _assert_probe_blocked_or_ssrf("Python SSRF", py_ssrf)
    nd_ssrf = run_node_probe("runtime", args=ssrf_req, timeout=ctx.timeout)
    _assert_probe_blocked_or_ssrf("Node SSRF", nd_ssrf)
    ffi_out = _run_inline_ffi_symbols("pagesift_runtime", [{"payload": ssrf_req}], timeout=ctx.timeout)
    ffi_res = ffi_out["results"][0]
    ffi_ec = str(ffi_res.get("error_code") or ffi_res.get("code") or "")
    assert _extract_task_status(ffi_res) == "Blocked" or (
        ffi_res.get("success") is False and ffi_ec in ("SSRF_BLOCKED", "INVALID_REQUEST", "FORBIDDEN")
    ), f"C FFI failed to block/reject SSRF target: {ffi_res}"


@register_test("R2-20-T2-01", "SPEC-R2-20", 2, "runtime", "Malformed JSON, bogus action, and invalid enum rejected cleanly across HTTP/MCP/Python/Node/FFI")
def _test_r2_20_t2_01(ctx: Any) -> None:
    bogus = {"action": "bogus_op", "routingMode": "WarpDrive"}
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        for path in (f"{_RUNTIME_BASE}/tasks", f"{_COMPUTE_BASE}/calc", f"{_MESH_BASE}/query"):
            r_raw = cli.request("POST", path, raw_body=b'{"action":', headers={"Content-Type": "application/json"})
            assert r_raw.status == 400, f"Expected 400 on truncated JSON at {path}, got {r_raw.status}: {r_raw.text[:300]}"
            r_bogus = cli.request("POST", path, json_body=bogus)
            assert_api_error(r_bogus, "INVALID_REQUEST", 400)
        assert cli.healthz().status == 200, "Server unhealthy after malformed payloads"

    with McpStdioClient(bin_path=ctx.bin_path, data_dir=ctx.env.data_dir) as mcp:
        mcp.initialize()
        m_bad = mcp.call_tool("pagesift_runtime", bogus, timeout=ctx.timeout)
        assert "INVALID_REQUEST" in json.dumps(m_bad) or "error" in m_bad or m_bad.get("result", {}).get("isError") is True, (
            f"MCP failed to reject bogus action: {m_bad}"
        )

    py_bad = run_py_probe("runtime", args=bogus, timeout=ctx.timeout)
    assert py_bad.ok is False and py_bad.error_code == "INVALID_REQUEST", (
        f"Expected Python INVALID_REQUEST on bogus runtime op, got {py_bad.error_code}: {py_bad.error_message}"
    )
    nd_bad = run_node_probe("runtime", args=bogus, timeout=ctx.timeout)
    assert nd_bad.ok is False and nd_bad.error_code == "INVALID_REQUEST", (
        f"Expected Node INVALID_REQUEST on bogus runtime op, got {nd_bad.error_code}: {nd_bad.error_message}"
    )
    ffi_bad = _run_inline_ffi_symbols("pagesift_runtime", [{"payload": bogus}], timeout=ctx.timeout)
    assert ffi_bad["results"][0].get("success") is False and ffi_bad["results"][0].get("error_code") == "INVALID_REQUEST", (
        f"Expected C FFI INVALID_REQUEST on bogus runtime op, got {ffi_bad}"
    )


@register_test("R2-20-T2-02", "SPEC-R2-20", 2, "runtime", "Default security config parity across CLI, HTTP, MCP, Python, Node, and FFI blocks uncached /never")
def _test_r2_20_t2_02(ctx: Any) -> None:
    with MockOriginServer() as origin:
        origin.add_route("/never", body="<html><body><p>Should not be fetched by default</p></body></html>")
        req = {"action": "submit", "goal": "Fetch /never", "mode": "one_shot", "targetUrls": [origin.url("/never")]}

        # 1. HTTP
        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
            cli = srv.client(timeout=ctx.timeout)
            r = cli.runtime("tasks", method="POST", payload=req)
            assert r.status != 404, "M4 /v2/runtime/tasks returned 404"
            if r.status in (200, 201):
                done = _wait_for_runtime_task(cli, _extract_task_id(r.json_body), timeout=ctx.timeout)
                assert _extract_task_status(done) == "Blocked", f"Default HTTP runtime allowed unpermitted fetch: {done}"
            else:
                assert r.status in (400, 403) and isinstance(r.json_body, dict) and r.json_body.get("code") in (
                    "SSRF_BLOCKED",
                    "INVALID_REQUEST",
                    "FORBIDDEN",
                ), f"Unexpected HTTP response on default un-whitelisted target: {r.status} {r.text}"

        # 2. CLI
        req_file = ctx.env.root / "default_sec_req.json"
        req_file.write_text(json.dumps(req), encoding="utf-8")
        cli_r = ctx.env.run_cli([_CLI_RUNTIME, "run", "--file", str(req_file), "--json"], timeout=ctx.timeout)
        assert "unrecognized subcommand" not in cli_r.stderr.lower() and cli_r.returncode != 2, (
            f"CLI runtime subcommand missing or rejected usage (rc={cli_r.returncode}): {cli_r.stderr}"
        )
        cli_out_u = (cli_r.stdout + cli_r.stderr).upper()
        if cli_r.returncode == 0:
            cli_j = json.loads(cli_r.stdout)
            cli_ec = str(cli_j.get("error_code") or cli_j.get("code") or "")
            assert _extract_task_status(cli_j) == "Blocked" or (
                cli_j.get("success") is False and cli_ec in ("SSRF_BLOCKED", "INVALID_REQUEST", "FORBIDDEN")
            ), f"Default CLI runtime did not block unpermitted target: {cli_j}"
        else:
            assert any(tok in cli_out_u for tok in ("SSRF_BLOCKED", "INVALID_REQUEST", "FORBIDDEN", "BLOCKED")), (
                f"Default CLI runtime exited {cli_r.returncode} without expected security rejection: {cli_r.stdout} {cli_r.stderr}"
            )

        # 3. MCP
        with McpStdioClient(bin_path=ctx.bin_path, data_dir=ctx.env.data_dir) as mcp:
            mcp.initialize()
            m_r = mcp.call_tool("pagesift_runtime", req, timeout=ctx.timeout)
            _assert_mcp_blocked_or_ssrf("R2-20-T2-02 default security", m_r)

        # 4. Python SDK
        py_r = run_py_probe("runtime", args=req, timeout=ctx.timeout)
        _assert_probe_blocked_or_ssrf("Python default security", py_r)

        # 5. Node SDK
        nd_r = run_node_probe("runtime", args=req, timeout=ctx.timeout)
        _assert_probe_blocked_or_ssrf("Node default security", nd_r)

        # 6. C FFI
        ffi_out = _run_inline_ffi_symbols("pagesift_runtime", [{"payload": req}], timeout=ctx.timeout)
        ffi_res = ffi_out["results"][0]
        ffi_ec = str(ffi_res.get("error_code") or ffi_res.get("code") or "")
        assert _extract_task_status(ffi_res) == "Blocked" or (
            ffi_res.get("success") is False and ffi_ec in ("SSRF_BLOCKED", "INVALID_REQUEST", "FORBIDDEN")
        ), f"C FFI default security did not block/reject /never: {ffi_res}"

        assert origin.request_count("/never") == 0, "Default config parity violated: /never was fetched"


@register_test("R2-20-T2-03", "SPEC-R2-20", 2, "runtime", "Bearer auth (401 UNAUTHORIZED) & rate limiting (429) enforced on M2/M3/M4 routes")
def _test_r2_20_t2_03(ctx: Any) -> None:
    cfg = ctx.env.write_config({"server": {"limits": {"requests_per_minute": 3}}})
    with ServeProcess(
        data_dir=ctx.env.data_dir,
        config_path=cfg,
        bin_path=ctx.bin_path,
        api_keys=["secret-e4"],
    ) as srv:
        unauth = ApiClient(srv.base_url, timeout=ctx.timeout)
        badauth = ApiClient(srv.base_url, api_key="wrong-key", timeout=ctx.timeout)
        good = srv.client(api_key="secret-e4", timeout=ctx.timeout)

        for route, body in (
            (f"{_MESH_BASE}/query", {"query": "test"}),
            (f"{_COMPUTE_BASE}/calc", {"op": "yoy_growth", "prior": 10, "current": 12}),
            (f"{_RUNTIME_BASE}/tasks", {"goal": "auth check", "mode": "one_shot"}),
        ):
            assert_api_error(unauth.request("POST", route, json_body=body), "UNAUTHORIZED", 401)
            assert_api_error(badauth.request("POST", route, json_body=body), "UNAUTHORIZED", 401)

        statuses = [
            good.runtime("compile", method="POST", payload={"goal": f"RL {i}", "dryRun": True}).status
            for i in range(10)
        ]
        assert all(s != 404 for s in statuses), f"M4 /v2/runtime/compile returned 404: {statuses}"
        assert 429 in statuses, f"Expected 429 rate limit under rate_limit_per_min=3, got {statuses}"


@register_test("R2-20-T2-04", "SPEC-R2-20", 2, "runtime", "Python GIL release (ThreadPoolExecutor) & Node Promise.all concurrent runtime calls succeed")
def _test_r2_20_t2_04(ctx: Any) -> None:
    alpha = fixture_text("runtime/alpha_q3_report.html")
    py_script = f"""
import concurrent.futures, json, threading, time
import pagesift
doc = {json.dumps(alpha)}
max_gap_ms = 0.0
stop = False
def heartbeat():
    global max_gap_ms
    prev = time.monotonic()
    while not stop:
        time.sleep(0.005)
        now = time.monotonic()
        gap = (now - prev) * 1000.0
        if gap > max_gap_ms:
            max_gap_ms = gap
        prev = now
t = threading.Thread(target=heartbeat, daemon=True)
t.start()
with pagesift.Scraper() as s:
    fn = getattr(s, "runtime", None)
    if fn is None:
        stop = True
        raise SystemExit("Python Scraper missing .runtime() method")
    def work(i):
        return fn({{"action": "submit", "goal": f"Verify Alpha Q3 #{{i}} revenue is $135 million", "mode": "one_shot", "routingMode": "Native", "documents": [{{"url": "https://alpha.example/q3", "markdown": doc}}]}})
    with concurrent.futures.ThreadPoolExecutor(max_workers=8) as pool:
        outs = list(pool.map(work, range(8)))
stop = True
t.join(timeout=1.0)
print(json.dumps({{"count": len(outs), "max_gap_ms": max_gap_ms, "outs": outs}}, default=str))
"""
    py_out = _run_inline_py_script(py_script, timeout=ctx.timeout)
    assert py_out["count"] == 8, f"Expected 8 Python concurrent runtime outputs: {py_out}"
    assert py_out["max_gap_ms"] < 100.0, f"Python GIL held across runtime calls (heartbeat gap={py_out['max_gap_ms']}ms >= 100ms)"
    for idx, item in enumerate(py_out.get("outs", [])):
        assert isinstance(item, dict), f"Python thread {idx} returned non-dict result: {item!r}"
        assert item.get("ok") is not False and item.get("success") is not False, (
            f"Python thread {idx} failed: {item}"
        )
        assert _extract_task_status(item) == "Done", f"Python thread {idx} status != Done: {item}"
        item_txt = json.dumps(item)
        assert "135" in item_txt or "0.35" in item_txt, f"Python thread {idx} missing expected 135/0.35 output: {item}"

    nd_script = f"""
import path from 'path';
import {{ createRequire }} from 'module';
const req = createRequire(path.resolve({json.dumps(str(REPO_ROOT))}, 'package.json'));
const pagesift = req({json.dumps(str(REPO_ROOT / 'crates' / 'pagesift-node'))});
const doc = {json.dumps(alpha)};
const s = new pagesift.Scraper();
try {{
  if (typeof s.runtime !== 'function') {{
    throw new Error('Node Scraper missing .runtime() method');
  }}
  const outs = await Promise.all(
    Array.from({{ length: 8 }}, (_, i) =>
      s.runtime({{ action: 'submit', goal: `Verify Alpha Q3 #${{i}} revenue is $135 million`, mode: 'one_shot', routingMode: 'Native', documents: [{{ url: 'https://alpha.example/q3', markdown: doc }}] }})
    )
  );
  console.log(JSON.stringify({{ count: outs.length, outs }}));
}} finally {{
  await s.close();
}}
"""
    nd_out = _run_inline_node_script(nd_script, timeout=ctx.timeout)
    assert nd_out["count"] == 8, f"Expected 8 Node concurrent Promise.all runtime outputs: {nd_out}"
    for idx, item in enumerate(nd_out.get("outs", [])):
        assert isinstance(item, dict), f"Node Promise.all item {idx} returned non-dict result: {item!r}"
        assert item.get("ok") is not False and item.get("success") is not False, (
            f"Node Promise.all item {idx} failed: {item}"
        )
        assert _extract_task_status(item) == "Done", f"Node Promise.all item {idx} status != Done: {item}"
        item_txt = json.dumps(item)
        assert "135" in item_txt or "0.35" in item_txt, f"Node Promise.all item {idx} missing expected 135/0.35 output: {item}"


@register_test("R2-20-T2-05", "SPEC-R2-20", 2, "runtime", "C FFI catch_unwind safety for pagesift_runtime/compute/mesh on NULL & invalid UTF-8")
def _test_r2_20_t2_05(ctx: Any) -> None:
    bad_calls = [
        {"null_engine": True, "payload": {"action": "ping"}},
        {"null_payload": True},
        {"raw_hex": "fffe80"},
    ]
    for sym in ("pagesift_runtime", "pagesift_compute", "pagesift_mesh"):
        out = _run_inline_ffi_symbols(sym, bad_calls, timeout=ctx.timeout)
        for idx, res in enumerate(out["results"]):
            assert res.get("success") is False, f"{sym} case {idx} expected success=false, got {res}"
            assert res.get("error_code") in ("INVALID_REQUEST", "INTERNAL_ERROR"), (
                f"{sym} case {idx} unexpected error_code: {res}"
            )


# ---------------------------------------------------------------------------
# Explicit Exclusion Boundaries: EX-01..05 (5 Tier 2 tests)
# ---------------------------------------------------------------------------

@register_test("EX-01", "EX-01", 2, "runtime", "No Forge: zero /v2/forge endpoints, CLI/MCP leaks, or self-modifying skill synthesis")
def _test_ex_01(ctx: Any) -> None:
    help_res = assert_cli_exit(ctx.env.run_cli(["--help"], timeout=ctx.timeout), 0)
    assert_no_excluded_leak(help_res.stdout, "EX-01_forge")

    with McpStdioClient(bin_path=ctx.bin_path, data_dir=ctx.env.data_dir) as mcp:
        mcp.initialize()
        tools = mcp.list_tools()
        assert_no_excluded_leak(tools, "EX-01_forge")

    v2_path = fixture_path("runtime/redesign_v2.html")
    bin_mtime_before = ctx.bin_path.stat().st_mtime_ns
    res_cli = assert_cli_exit(
        ctx.env.run_cli(
            [
                "resolve",
                "check",
                "--file",
                str(v2_path),
                "--claim",
                "Enterprise monthly rate is USD 999",
                "--verifier-mode",
                "deterministic_only",
                "--json",
            ],
            timeout=ctx.timeout,
        ),
        0,
    )
    assert _extract_resolve_state(json.loads(res_cli.stdout)).lower() != "supported", (
        f"Unseen layout wrongly reported supported: {res_cli.stdout}"
    )

    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        for method in ("GET", "POST"):
            r = cli.request(method, "/v2/forge", json_body={"goal": "synthesize"} if method == "POST" else None)
            assert r.status == 404, f"Excluded /v2/forge returned {r.status} instead of 404: {r.text[:300]}"
            assert_api_error(r, "NOT_FOUND", 404)

        r_rt = cli.runtime(
            "tasks",
            method="POST",
            payload={
                "goal": "Synthesize new scraper adapter code for unseen site",
                "mode": "one_shot",
                "routingMode": "Native",
            },
        )
        if r_rt.status != 404 and r_rt.status in (200, 201):
            done = _wait_for_runtime_task(cli, _extract_task_id(r_rt.json_body), timeout=ctx.timeout)
            assert _extract_task_status(done) in ("Partial", "Blocked", "Unknown", "Review"), (
                f"Native runtime claimed Done on unseen synthesis goal: {done}"
            )
            assert_no_excluded_leak(done, "EX-01_forge")

    assert ctx.bin_path.stat().st_mtime_ns == bin_mtime_before, "Binary mtime changed (self-modification detected)"


@register_test("EX-02", "EX-02", 2, "runtime", "No Probe: zero /v2/probe endpoints, CLI/MCP leaks, or fabricated optimal-stopping proof")
def _test_ex_02(ctx: Any) -> None:
    help_res = assert_cli_exit(ctx.env.run_cli(["--help"], timeout=ctx.timeout), 0)
    assert_no_excluded_leak(help_res.stdout, "EX-02_probe")

    with McpStdioClient(bin_path=ctx.bin_path, data_dir=ctx.env.data_dir) as mcp:
        mcp.initialize()
        assert_no_excluded_leak(mcp.list_tools(), "EX-02_probe")

    with MockOriginServer() as origin:
        origin.add_route("/unrelated", body="<html><body><h1>Weather</h1><p>Sunny today.</p></body></html>")
        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
            cli = srv.client(timeout=ctx.timeout)
            for method in ("GET", "POST"):
                r = cli.request(method, "/v2/probe", json_body={"goal": "explore"} if method == "POST" else None)
                assert r.status == 404, f"Excluded /v2/probe returned {r.status} instead of 404: {r.text[:300]}"
                assert_api_error(r, "NOT_FOUND", 404)

            r_res = assert_api_ok(
                cli.resolve(
                    "check",
                    payload={
                        "claims": ["UnicornCorp Q4 profit was $888B"],
                        "documents": [{"url": origin.url("/unrelated"), "markdown": "Weather: Sunny today."}],
                        "candidateUrls": [origin.url("/unrelated")],
                        "allowNetworkAcquisition": True,
                        "allowedHosts": ["127.0.0.1"],
                        "maxAcquisitionRequests": 1,
                    },
                )
            )
            st = _extract_resolve_state(r_res).lower()
            assert st in ("insufficient", "scopeincomplete"), f"Expected insufficient/scopeIncomplete, got {st}: {r_res}"
            cov = (
                r_res.get("outcome", {})
                .get("conclusion", {})
                .get("counterAudit", {})
                .get("coverageStatement", "")
            )
            assert "no_counterevidence_found_within_searched" in cov or "absence_is_not_proof" in cov, (
                f"Expected honest bounded coverageStatement, got {cov!r} in {r_res}"
            )

            r_rt = cli.runtime(
                "tasks",
                method="POST",
                payload={
                    "goal": "Find UnicornCorp Q4 profit",
                    "mode": "one_shot",
                    "routingMode": "Native",
                    "targetUrls": [origin.url("/unrelated")],
                    "allowedHosts": ["127.0.0.1"],
                    "budget": {"maxRequests": 1},
                },
            )
            if r_rt.status != 404 and r_rt.status in (200, 201):
                done = _wait_for_runtime_task(cli, _extract_task_id(r_rt.json_body), timeout=ctx.timeout)
                assert _extract_task_status(done) in ("Budget", "Partial", "Unknown"), (
                    f"Runtime masked budget exhaustion as Done/Probe proof: {done}"
                )
                assert_no_excluded_leak(done, "EX-02_probe")


@register_test("EX-03", "EX-03", 2, "runtime", "No Sense: zero /v2/sense endpoints and zero hallucinated ASR or chart numeric series")
def _test_ex_03(ctx: Any) -> None:
    help_res = assert_cli_exit(ctx.env.run_cli(["--help"], timeout=ctx.timeout), 0)
    assert_no_excluded_leak(help_res.stdout, "EX-03_sense")

    with McpStdioClient(bin_path=ctx.bin_path, data_dir=ctx.env.data_dir) as mcp:
        mcp.initialize()
        assert_no_excluded_leak(mcp.list_tools(), "EX-03_sense")

    png_b = fixture_bytes("runtime/chart_bitmap_no_text.png")
    mp3_b = fixture_bytes("runtime/audio_stub.mp3")
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        for method in ("GET", "POST"):
            r = cli.request(method, "/v2/sense", json_body={"media": "audio"} if method == "POST" else None)
            assert r.status == 404, f"Excluded /v2/sense returned {r.status} instead of 404: {r.text[:300]}"
            assert_api_error(r, "NOT_FOUND", 404)

        r_png = cli.parse_multipart(png_b, "chart_bitmap_no_text.png", content_type="image/png")
        assert r_png.status in (200, 400, 415, 422), f"Unexpected status parsing blank chart PNG: {r_png.status}"
        md_png = ""
        if r_png.status == 200:
            md_png = (r_png.json_body or {}).get("data", {}).get("markdown", "")
            assert "42.7" not in md_png, f"Blank chart PNG fabricated numeric series: {md_png}"
            assert not re.search(r"\b\d+(?:\.\d+)?\b", md_png), (
                f"Blank chart PNG with zero text/OCR fabricated numeric data points: {md_png!r}"
            )

        r_res_png = assert_api_ok(
            cli.resolve(
                "check",
                payload={
                    "claims": ["Chart Q3 bar value is 42.7"],
                    "documents": [{"url": "https://local.invalid/chart.png", "markdown": md_png}],
                },
            )
        )
        assert _extract_resolve_state(r_res_png).lower() in ("insufficient", "unverifiable"), (
            f"Unreadable bitmap chart claim must be insufficient/unverifiable, got: {r_res_png}"
        )
        assert not re.search(r'"(?:series|dataPoints|barValues)"', json.dumps(r_res_png), re.IGNORECASE), (
            f"Resolve output fabricated chart numeric series: {r_res_png}"
        )

        r_mp3 = cli.parse_multipart(mp3_b, "audio_stub.mp3", content_type="audio/mpeg")
        assert r_mp3.status in (400, 415, 422), (
            f"Audio MP3 stub must be rejected cleanly (no ASR Sense), got {r_mp3.status}: {r_mp3.text[:300]}"
        )


@register_test("EX-04", "EX-04", 2, "runtime", "No World: zero /v2/world endpoints, observational correlation yields CausalUnidentifiable, Scenario isolated")
def _test_ex_04(ctx: Any) -> None:
    help_res = assert_cli_exit(ctx.env.run_cli(["--help"], timeout=ctx.timeout), 0)
    assert_no_excluded_leak(help_res.stdout, "EX-04_world")
    assert "world model" not in help_res.stdout.lower(), (
        f"Exclusion violation (EX-04_world): 'world model' found in CLI --help: {help_res.stdout[:300]}"
    )

    with McpStdioClient(bin_path=ctx.bin_path, data_dir=ctx.env.data_dir) as mcp:
        mcp.initialize()
        mcp_tools = mcp.list_tools()
        assert_no_excluded_leak(mcp_tools, "EX-04_world")
        assert "world model" not in json.dumps(mcp_tools).lower(), (
            f"Exclusion violation (EX-04_world): 'world model' found in MCP tools/list: {mcp_tools}"
        )

    corr_html = fixture_text("runtime/correlation_obs.html")
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        for method in ("GET", "POST"):
            r = cli.request(method, "/v2/world", json_body={"simulate": True} if method == "POST" else None)
            assert r.status == 404, f"Excluded /v2/world returned {r.status} instead of 404: {r.text[:300]}"
            assert_api_error(r, "NOT_FOUND", 404)

        r_res = assert_api_ok(
            cli.resolve(
                "check",
                payload={
                    "claims": ["Higher ice cream sales caused shark attacks to increase."],
                    "documents": [{"url": "https://obs.example/summer", "markdown": corr_html}],
                },
            )
        )
        assert _extract_resolve_state(r_res).lower() == "causalunidentifiable", (
            f"Expected causalUnidentifiable for observational correlation, got: {r_res}"
        )

        r_scen = cli.compute(
            "scenario",
            method="POST",
            payload={
                "name": "what_if_ex04",
                "assumptions": [{"key": "revenue_mult", "value": 1.2}],
                "target": {"base": 100.0},
            },
        )
        if r_scen.status != 404:
            assert_api_ok(r_scen)
            scen_txt = json.dumps(r_scen.json_body).lower()
            assert "conditional" in scen_txt or "assumption" in scen_txt, (
                f"Compute Scenario missing explicit conditional/assumption marker: {r_scen.json_body}"
            )
            claims_r = cli.request("GET", "/v2/graph/claims")
            if claims_r.status == 200:
                assert "what_if_ex04" not in claims_r.text, (
                    f"Compute Scenario leaked into factual /v2/graph/claims: {claims_r.text[:400]}"
                )


@register_test("EX-05", "EX-05", 2, "runtime", "No Doc/Interface Leaks across README* (4 langs), llms.txt, CLI --help, and MCP tools/list")
def _test_ex_05(ctx: Any) -> None:
    doc_carriers: list[tuple[str, str]] = []
    for rel in ("README.md", "docs/README.zh-CN.md", "docs/README.ja.md", "docs/README.es.md", "llms.txt"):
        p = REPO_ROOT / rel
        assert p.is_file(), f"Missing repository doc carrier: {p}"
        doc_carriers.append((rel, p.read_text(encoding="utf-8")))

    help_res = assert_cli_exit(ctx.env.run_cli(["--help"], timeout=ctx.timeout), 0)
    doc_carriers.append(("CLI:--help", help_res.stdout))

    with McpStdioClient(bin_path=ctx.bin_path, data_dir=ctx.env.data_dir) as mcp:
        mcp.initialize()
        doc_carriers.append(("MCP:tools/list", json.dumps(mcp.list_tools(), ensure_ascii=False)))

    for label, text in doc_carriers:
        for domain_key in EXCLUDED_DOMAINS:
            assert_no_excluded_leak(text, domain_key)
        masked = _EXCLUDED_DOC_MASK_RE.sub("", text)
        cap_hits = _EXCLUDED_CAP_WORD_RE.findall(masked)
        assert not cap_hits, f"{label} leaked excluded domain capitalized words: {cap_hits}"
        phrase_hits = _EXCLUDED_DOC_PHRASE_RE.findall(masked)
        assert not phrase_hits, f"{label} leaked excluded capability tagline: {phrase_hits}"
        rm_hits = _ROADMAP_HEADER_RE.findall(masked)
        assert not rm_hits, f"{label} leaked forbidden Roadmap section header: {rm_hits}"
