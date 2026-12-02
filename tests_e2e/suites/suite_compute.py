"""Milestone E3 opaque-box E2E suite: SPEC-R2-09..14 (1.9 Compute, 66 tests + 3 self-tests)."""

from __future__ import annotations

import concurrent.futures
import json
import math
import random
import statistics
import time
from decimal import Decimal
from pathlib import Path
from typing import Any

from fixtures.compute import (
    EXPECTED_COMPUTE_SHA256,
    IncompatibleCurrencyError,
    NegativeBaseError,
    compute_fixture_path,
    compute_fixture_text,
    load_compute_csv,
    load_compute_json,
    oracle_50_entity_graph,
    oracle_cagr,
    oracle_fx_unit_sum,
    oracle_graph_metrics,
    oracle_growth_rate,
    oracle_lp_2d_exact,
    oracle_ols_diagnostics,
    oracle_pebay_merge,
    oracle_portfolio,
    oracle_quantiles_iqr,
    oracle_rolling_ts,
    oracle_sensitivity_grid,
    oracle_uncertainty_prop,
    oracle_ytd_to_qtd,
    verify_compute_fixtures,
    verify_compute_oracles,
)
from harness.api_client import ApiClient, HttpResponse, ServeProcess
from harness.assertions import (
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
    ERROR_CODES,
    EXCLUDED_DOMAINS,
    HTTP_ROUTES_1_8,
    ExecutionBudget,
)
from harness.env import CliResult, proc_status
from harness.mcp_client import McpStdioClient

COMPUTE_CMD = CLI_SUBCOMMANDS_1_8["compute"]
COMPUTE_HTTP_BASE = HTTP_ROUTES_1_8["compute"]
MCP_COMPUTE_TOOL = "pagesift_compute"

_UNIMPLEMENTED_HTTP_STATUSES = frozenset({404, 405, 501, 500})
_UNIMPLEMENTED_CODES = frozenset({"NOT_FOUND", "METHOD_NOT_ALLOWED", "INTERNAL_ERROR"})
_VALID_REJECTION_HTTP_STATUSES = frozenset({400, 403, 408, 413, 422, 429, 503})
_DOMAIN_REFUSAL_STATES = frozenset(
    {
        "undefined",
        "rejected",
        "infeasible",
        "align_failed",
        "incompatible_currency",
        "insufficient_data",
        "blocked",
        "division_by_zero",
        "cyclic_dependency",
        "domain_mismatch",
        "accuracy_unsatisfiable",
        "derived_leak_blocked",
    }
)
_CLAP_UNIMPLEMENTED_MARKERS = (
    "unrecognized subcommand",
    "unexpected argument",
    "unknown command",
    "unknown argument",
    "not yet implemented",
    "required arguments were not provided",
    "the following required arguments",
    "usage:",
    "panicked at",
    "thread '",
)

_FORBIDDEN_NUMERIC_RESULT_KEYS = frozenset(
    {
        "value",
        "values",
        "result",
        "results",
        "mean",
        "median",
        "stdev",
        "variance",
        "total",
        "sum",
        "growthrate",
        "growth_rate",
        "cagr",
        "objective",
        "objectivevalue",
        "objective_value",
        "alignedvalue",
        "aligned_value",
        "expectedreturn",
        "expected_return",
        "p5",
        "p50",
        "p95",
        "q50",
        "q95",
        "iqr",
        "x1",
        "x2",
        "zscore",
        "z_score",
        "zscores",
        "z_scores",
        "rank",
        "ranking",
        "data",
        "output",
        "outputs",
        "series",
        "matrix",
        "metrics",
        "forecast",
        "prediction",
        "center",
        "location",
        "margin",
        "margins",
        "marketmean",
        "market_mean",
        "marketstd",
        "market_std",
        "projectedrevenue",
        "projected_revenue",
        "operatingprofit",
        "operating_profit",
        "grossmargin",
        "gross_margin",
        "slacks",
        "solution",
    }
)

_DIAGNOSTIC_TEXT_KEYS = frozenset(
    {
        "error",
        "reason",
        "reasons",
        "message",
        "detail",
        "details",
        "diagnostics",
        "status",
        "state",
        "code",
        "warning",
        "warnings",
    }
)


# ---------------------------------------------------------------------------
# Local Compute Helpers & Zero-Fake-Pass Guards
# ---------------------------------------------------------------------------


def _all_numbers_finite(obj: Any, path: str = "root") -> None:
    if isinstance(obj, float):
        if math.isnan(obj) or math.isinf(obj):
            raise AssertionError(f"Non-finite float at {path}: {obj}")
    elif isinstance(obj, dict):
        for k, v in obj.items():
            _all_numbers_finite(v, f"{path}.{k}")
    elif isinstance(obj, list):
        for idx, v in enumerate(obj):
            _all_numbers_finite(v, f"{path}[{idx}]")


def _contains_numeric_value(obj: Any) -> bool:
    if isinstance(obj, (int, float)) and not isinstance(obj, bool):
        return True
    if isinstance(obj, dict):
        return any(_contains_numeric_value(v) for v in obj.values())
    if isinstance(obj, list):
        return any(_contains_numeric_value(v) for v in obj)
    return False


def _assert_no_numeric_result(
    obj: Any,
    *,
    keys: frozenset[str] = _FORBIDDEN_NUMERIC_RESULT_KEYS,
    path: str = "root",
    label: str = "domain refusal",
) -> None:
    if isinstance(obj, dict):
        for k, v in obj.items():
            if str(k).lower() in keys and _contains_numeric_value(v):
                raise AssertionError(
                    f"{label}: leaked fake numeric result at {path}.{k}={v!r}: {obj!r}"
                )
            _assert_no_numeric_result(v, keys=keys, path=f"{path}.{k}", label=label)
    elif isinstance(obj, list):
        for idx, item in enumerate(obj):
            _assert_no_numeric_result(item, keys=keys, path=f"{path}[{idx}]", label=label)


def _collect_diagnostic_text(obj: Any) -> str:
    parts: list[str] = []

    def _walk(node: Any, in_diag: bool) -> None:
        if isinstance(node, str):
            if in_diag:
                parts.append(node)
        elif isinstance(node, dict):
            for k, v in node.items():
                is_diag = in_diag or (str(k).lower() in _DIAGNOSTIC_TEXT_KEYS)
                _walk(v, is_diag)
        elif isinstance(node, list):
            for item in node:
                _walk(item, in_diag)

    _walk(obj, False)
    return " ".join(parts).lower()


def _extract_conclusion_states(obj: Any) -> list[str]:
    states: list[str] = []

    def _walk(node: Any) -> None:
        if isinstance(node, dict):
            for key in ("state", "status", "verdict", "conclusionState"):
                val = node.get(key)
                if isinstance(val, str) and val.strip():
                    states.append(val.strip())
            for k, v in node.items():
                if k in ("outcome", "conclusion", "claim", "claims", "outcomes", "results", "items") or isinstance(
                    v, (dict, list)
                ):
                    if isinstance(v, (dict, list)):
                        _walk(v)
        elif isinstance(node, list):
            for item in node:
                _walk(item)

    _walk(obj)
    return states


def _find_number_excluding(
    obj: Any,
    keys: tuple[str, ...],
    *,
    exclude_keys: tuple[str, ...] = (),
) -> float | None:
    if isinstance(obj, dict):
        for k in keys:
            v = obj.get(k)
            if isinstance(v, (int, float)) and not isinstance(v, bool):
                return float(v)
        for k, v in obj.items():
            if k in exclude_keys:
                continue
            if isinstance(v, (dict, list)):
                found = _find_number_excluding(v, keys, exclude_keys=exclude_keys)
                if found is not None:
                    return found
    elif isinstance(obj, list):
        for item in obj:
            found = _find_number_excluding(item, keys, exclude_keys=exclude_keys)
            if found is not None:
                return found
    return None


def _require_number_excluding(
    obj: Any,
    keys: tuple[str, ...],
    *,
    exclude_keys: tuple[str, ...] = (),
    label: str,
) -> float:
    _all_numbers_finite(obj)
    val = _find_number_excluding(obj, keys, exclude_keys=exclude_keys)
    if val is None:
        raise AssertionError(f"Missing numeric field {keys} (excluding {exclude_keys}) for {label} in {obj!r}")
    return val


def _find_number(obj: Any, keys: tuple[str, ...]) -> float | None:
    if isinstance(obj, dict):
        for k in keys:
            v = obj.get(k)
            if isinstance(v, (int, float)) and not isinstance(v, bool):
                return float(v)
        for v in obj.values():
            if isinstance(v, (dict, list)):
                found = _find_number(v, keys)
                if found is not None:
                    return found
    elif isinstance(obj, list):
        for item in obj:
            found = _find_number(item, keys)
            if found is not None:
                return found
    return None


def _require_number(obj: Any, keys: tuple[str, ...], *, label: str) -> float:
    _all_numbers_finite(obj)
    val = _find_number(obj, keys)
    if val is None:
        raise AssertionError(f"Missing numeric field {keys} for {label} in {obj!r}")
    return val


def _find_key(obj: Any, keys: tuple[str, ...]) -> Any:
    if isinstance(obj, dict):
        for k in keys:
            if k in obj:
                return obj[k]
        for v in obj.values():
            if isinstance(v, (dict, list)):
                found = _find_key(v, keys)
                if found is not None:
                    return found
    elif isinstance(obj, list):
        for item in obj:
            found = _find_key(item, keys)
            if found is not None:
                return found
    return None


def _parse_cli_json(res: CliResult) -> dict[str, Any]:
    assert_cli_exit(res, 0)
    raw = res.stdout.strip()
    if not raw:
        raise AssertionError(f"Expected JSON on CLI stdout, got empty stdout; stderr={res.stderr[:400]}")
    try:
        parsed = json.loads(raw)
    except json.JSONDecodeError:
        parsed = json.loads(raw.splitlines()[-1])
    if not isinstance(parsed, dict):
        raise AssertionError(f"Expected JSON dict from CLI, got {type(parsed).__name__}: {raw[:400]}")
    _all_numbers_finite(parsed)
    return parsed


def assert_compute_rejected(
    resp: HttpResponse,
    *,
    allowed_codes: tuple[str, ...] = (
        "INVALID_REQUEST",
        "UNSUPPORTED_OPTION",
        "ASSERTION_FAILED",
        "TOO_LARGE",
        "FORBIDDEN",
        "UNAUTHORIZED",
        "TIMEOUT",
        "RATE_LIMITED",
        "QUOTA_EXCEEDED",
        "BUSY",
    ),
    expected_keywords: tuple[str, ...] = (),
    allow_domain_refusal: bool = True,
    label: str = "compute rejection",
) -> dict[str, Any]:
    """Verify HTTP Compute rejection without allowing 404/405/501/500 fake passes."""
    body = resp.json_body
    if resp.status in _UNIMPLEMENTED_HTTP_STATUSES:
        raise AssertionError(
            f"{label}: endpoint returned HTTP {resp.status} (unimplemented/internal error, never fake-pass): "
            f"{resp.text[:400]}"
        )
    if isinstance(body, dict) and str(body.get("code", "")) in _UNIMPLEMENTED_CODES:
        raise AssertionError(
            f"{label}: received unimplemented/internal code {body.get('code')!r}: {body}"
        )

    if resp.status in _VALID_REJECTION_HTTP_STATUSES:
        if not isinstance(body, dict) or body.get("success") is not False:
            raise AssertionError(f"{label}: expected {{success:false, code, error}}, got {resp.text[:400]}")
        code = str(body.get("code", ""))
        if code not in ERROR_CODES:
            raise AssertionError(f"{label}: unknown error code {code!r} in {body}")
        if allowed_codes and code not in allowed_codes:
            raise AssertionError(f"{label}: expected code in {allowed_codes}, got {code!r}: {body}")
        err_msg = body.get("error")
        if not isinstance(err_msg, str) or not err_msg.strip():
            raise AssertionError(f"{label}: missing non-empty error string in {body}")
        if expected_keywords:
            low = json.dumps(body, ensure_ascii=False).lower()
            if not any(kw.lower() in low for kw in expected_keywords):
                raise AssertionError(f"{label}: expected one of {expected_keywords} in {body}")
        return body

    if allow_domain_refusal and resp.status == 200 and isinstance(body, dict):
        _all_numbers_finite(body)
        status_str = str(body.get("status", body.get("state", ""))).strip().lower()
        refused_flag = (
            status_str in _DOMAIN_REFUSAL_STATES
            or body.get("aligned") is False
            or body.get("feasible") is False
            or body.get("applicable") is False
            or body.get("rejected") is True
        )
        if not refused_flag:
            raise AssertionError(
                f"{label}: HTTP 200 did not indicate explicit domain refusal (bare success=false is disallowed): {body}"
            )
        _assert_no_numeric_result(body, label=label)
        if expected_keywords:
            diag_txt = _collect_diagnostic_text(body)
            if not any(kw.lower() in diag_txt for kw in expected_keywords):
                raise AssertionError(
                    f"{label}: expected one of {expected_keywords} in diagnostics text {diag_txt!r}: {body}"
                )
        return body

    raise AssertionError(f"{label}: unexpected HTTP {resp.status} response: {resp.text[:400]}")


def assert_cli_compute_rejected(
    res: CliResult,
    *,
    expected_keywords: tuple[str, ...] = (),
    label: str = "cli compute rejection",
) -> None:
    """Verify CLI Compute rejection without allowing clap/panic/empty-stdout/numeric fake passes."""
    if not expected_keywords:
        raise AssertionError(f"{label}: assert_cli_compute_rejected requires non-empty expected_keywords")
    combined = f"{res.stdout}\n{res.stderr}".lower()
    for marker in _CLAP_UNIMPLEMENTED_MARKERS:
        if marker in combined:
            raise AssertionError(
                f"{label}: CLI returned unimplemented clap/panic error ({marker!r}): stderr={res.stderr[:400]}"
            )
    if res.returncode != 0:
        if not any(kw.lower() in combined for kw in expected_keywords):
            raise AssertionError(f"{label}: expected one of {expected_keywords} in output: {combined[:400]}")
        return

    # If rc==0, must emit explicit non-empty structured JSON refusal with no numeric fake value.
    lines = [ln for ln in res.stdout.strip().splitlines() if ln.strip()]
    if not lines:
        raise AssertionError(
            f"{label}: CLI rc=0 with empty stdout (missing structured refusal): stderr={res.stderr[:400]}"
        )
    try:
        parsed = json.loads(lines[-1])
    except json.JSONDecodeError as exc:
        raise AssertionError(f"{label}: CLI rc=0 with non-JSON stdout: {res.stdout[:400]}") from exc
    if not isinstance(parsed, dict):
        raise AssertionError(f"{label}: CLI rc=0 expected JSON dict refusal, got {type(parsed).__name__}: {parsed!r}")
    _all_numbers_finite(parsed)
    status_str = str(parsed.get("status", parsed.get("state", ""))).strip().lower()
    refused = (
        status_str in _DOMAIN_REFUSAL_STATES
        or parsed.get("aligned") is False
        or parsed.get("feasible") is False
        or parsed.get("applicable") is False
        or parsed.get("rejected") is True
    )
    if not refused:
        raise AssertionError(f"{label}: CLI rc=0 without explicit domain refusal: {parsed}")
    _assert_no_numeric_result(parsed, label=label)
    diag_txt = _collect_diagnostic_text(parsed)
    if not any(kw.lower() in diag_txt for kw in expected_keywords):
        raise AssertionError(
            f"{label}: CLI rc=0 refusal missing expected keywords {expected_keywords} in {diag_txt!r}: {parsed}"
        )


def _assert_mcp_compute_call(
    mcp: McpStdioClient,
    arguments: dict[str, Any],
    *,
    expect_ok: bool = True,
    timeout: float = 20.0,
) -> dict[str, Any]:
    tools_resp = mcp.list_tools()
    if "error" in tools_resp:
        raise AssertionError(f"MCP tools/list failed: {tools_resp}")
    tools = (tools_resp.get("result") or {}).get("tools") or []
    tool_map = {t.get("name"): t for t in tools if isinstance(t, dict)}
    if MCP_COMPUTE_TOOL not in tool_map:
        raise AssertionError(
            f"MCP tool {MCP_COMPUTE_TOOL!r} not registered in tools/list: {sorted(k for k in tool_map if k)}"
        )
    tool_def = tool_map[MCP_COMPUTE_TOOL]
    schema = tool_def.get("inputSchema") or {}
    if not isinstance(schema, dict) or schema.get("type") != "object":
        raise AssertionError(f"Invalid inputSchema for {MCP_COMPUTE_TOOL}: {tool_def}")

    call_resp = mcp.call_tool(MCP_COMPUTE_TOOL, arguments, timeout=timeout)
    if "error" in call_resp:
        err = call_resp["error"]
        code = err.get("code") if isinstance(err, dict) else None
        msg = str(err)
        if code == -32601 or "unknown tool" in msg.lower() or "method not found" in msg.lower():
            raise AssertionError(f"MCP {MCP_COMPUTE_TOOL} unimplemented (-32601): {call_resp}")
        if expect_ok:
            raise AssertionError(f"MCP {MCP_COMPUTE_TOOL} returned error: {call_resp}")
        return call_resp

    result = call_resp.get("result") or {}
    is_err = bool(result.get("isError"))
    if expect_ok and is_err:
        raise AssertionError(f"MCP {MCP_COMPUTE_TOOL} returned isError=True: {result}")

    parsed_payload: dict[str, Any] | None = None
    content = result.get("content") or []
    for item in content:
        if isinstance(item, dict) and item.get("type") == "text":
            txt = str(item.get("text", "")).strip()
            if txt.startswith("{"):
                parsed_payload = json.loads(txt)
                _all_numbers_finite(parsed_payload)
                break
    if parsed_payload is None and isinstance(result.get("structuredContent"), dict):
        parsed_payload = result["structuredContent"]
        _all_numbers_finite(parsed_payload)

    if not expect_ok:
        result_txt = json.dumps(result, ensure_ascii=False).lower()
        for bad_marker in ("unknown tool", "method not found", "not yet implemented", "unimplemented"):
            if bad_marker in result_txt:
                raise AssertionError(f"MCP {MCP_COMPUTE_TOOL} returned unimplemented marker {bad_marker!r}: {result}")
        if is_err:
            return result
        if isinstance(parsed_payload, dict):
            status_str = str(parsed_payload.get("status", parsed_payload.get("state", ""))).strip().lower()
            refused = (
                status_str in _DOMAIN_REFUSAL_STATES
                or parsed_payload.get("aligned") is False
                or parsed_payload.get("feasible") is False
                or parsed_payload.get("applicable") is False
                or parsed_payload.get("rejected") is True
            )
            if refused:
                _assert_no_numeric_result(parsed_payload, label="MCP domain refusal")
                return parsed_payload
        raise AssertionError(
            f"MCP {MCP_COMPUTE_TOOL} expected rejection (expect_ok=False), got success with isError=False: {result}"
        )

    if parsed_payload is not None:
        return parsed_payload
    raise AssertionError(f"MCP {MCP_COMPUTE_TOOL} returned non-JSON content: {result}")


def _ingest_compute_docs(cli: ApiClient, source_id: str, docs: list[dict[str, Any]]) -> dict[str, Any]:
    return assert_api_ok(
        cli.context(
            "ingest",
            payload={"sourceId": source_id, "persist": True, "documents": docs},
        )
    )


def _store_cli_args(ctx: Any) -> list[str]:
    return ["--store", str(ctx.env.store_dir), "--json"]


# ---------------------------------------------------------------------------
# Suite Self-Tests (--self-test, 3 checks — zero calls to unimplemented M3)
# ---------------------------------------------------------------------------


@register_self_test("compute_fixtures_integrity", "Verify all 15 Compute fixtures exist, match SHA-256, and parse cleanly")
def _selftest_compute_fixtures(ctx: Any) -> None:
    digests = verify_compute_fixtures()
    assert len(digests) == 15 and set(digests.keys()) == set(EXPECTED_COMPUTE_SHA256.keys())
    csv_rows = load_compute_csv("fin_metrics.csv")
    assert any(r["entity"] == "SEMI_A" and r["period"] == "2025Q3" for r in csv_rows)
    assert "CapEx" in compute_fixture_text("fin_q2_2025.md")
    assert "135.0" in compute_fixture_text("fin_q3_2025.md")


@register_self_test("compute_oracles_accuracy", "Verify all pure-stdlib Python Compute reference oracles")
def _selftest_compute_oracles(ctx: Any) -> None:
    verify_compute_oracles()
    fx = load_compute_json("align_fx_multicurrency.json")
    same_u = oracle_fx_unit_sum(fx["same_currency_multi_unit"]["items"], {}, "USD", "M")
    assert_close(same_u, 102.5, abs_tol=1e-12, label="same_currency_multi_unit")
    multi_fx = oracle_fx_unit_sum(
        fx["multi_currency_fx"]["items"],
        fx["multi_currency_fx"]["fxTable"],
        "USD",
        "M",
    )
    assert_close(multi_fx, 308.0, abs_tol=1e-12, label="multi_currency_fx")
    try:
        oracle_fx_unit_sum(fx["missing_fx_trap"]["items"], {}, "USD", "unit")
        raise AssertionError("Expected IncompatibleCurrencyError")
    except IncompatibleCurrencyError:
        pass
    try:
        oracle_growth_rate(-100.0, 50.0)
        raise AssertionError("Expected NegativeBaseError")
    except NegativeBaseError:
        pass


@register_self_test("compute_contracts_guard", "Verify zero-fake-pass guards reject 404/405/501/500, adversarial 200 stubs, clap/panic, and MCP")
def _selftest_compute_contracts_guard(ctx: Any) -> None:
    def _must_raise_assertion(fn: Any, desc: str) -> None:
        try:
            fn()
        except AssertionError:
            return
        raise AssertionError(f"Zero-fake-pass guard failed to reject: {desc}")

    for bad_status, bad_code in ((404, "NOT_FOUND"), (405, "METHOD_NOT_ALLOWED"), (501, "INTERNAL_ERROR"), (500, "INTERNAL_ERROR")):
        fake_resp = HttpResponse(
            status=bad_status,
            headers={"content-type": "application/json"},
            raw_bytes=b"{}",
            json_body={"success": False, "code": bad_code, "error": "no such endpoint"},
            text=f'{{"success":false,"code":"{bad_code}"}}',
        )
        _must_raise_assertion(lambda r=fake_resp: assert_compute_rejected(r), f"HTTP {bad_status}/{bad_code}")

    # Adversarial HTTP 200 stubs that MUST be rejected
    adversarial_http_stubs = (
        ({"status": "rejected", "result": 0.0}, {}, "200 status=rejected with numeric result=0.0"),
        ({"status": "rejected", "mean": 15.0}, {}, "200 status=rejected with numeric mean=15.0"),
        ({"status": "rejected", "metrics": {"p50": 1.0}}, {}, "200 status=rejected with nested numeric metrics.p50"),
        ({"success": False}, {}, "200 bare success=false without domain refusal signal"),
        ({"rejected": True}, {"allowed_codes": ("FORBIDDEN",), "allow_domain_refusal": False}, "200 rejected=True when allow_domain_refusal=False"),
        ({"status": "rejected", "aligned": False, "reason": "other"}, {"expected_keywords": ("infeasible",)}, "200 missing expected_keywords"),
        ({"status": "rejected", "aligned": False, "feasible": False, "applicable": False, "conditional": True, "assumptions": {}}, {"allow_domain_refusal": False}, "stub_reject_200 under allow_domain_refusal=False"),
    )
    for body_stub, kwargs, desc in adversarial_http_stubs:
        resp_stub = HttpResponse(
            status=200,
            headers={"content-type": "application/json"},
            raw_bytes=b"{}",
            json_body=body_stub,
            text=json.dumps(body_stub),
        )
        _must_raise_assertion(lambda r=resp_stub, kw=kwargs: assert_compute_rejected(r, **kw), desc)

    # Adversarial CLI stubs that MUST be rejected
    adversarial_cli_stubs = (
        CliResult(returncode=2, stdout="", stderr="error: unrecognized subcommand 'compute'", duration_ms=1.0),
        CliResult(returncode=2, stdout="", stderr="error: the following required arguments were not provided:\n  <URL>", duration_ms=1.0),
        CliResult(returncode=2, stdout="", stderr="Usage: pagesift [OPTIONS] <COMMAND>", duration_ms=1.0),
        CliResult(returncode=101, stdout="", stderr="thread 'main' panicked at 'not implemented'", duration_ms=1.0),
        CliResult(returncode=0, stdout="", stderr="", duration_ms=1.0),
        CliResult(returncode=0, stdout='{"status":"rejected","result":0.0}', stderr="", duration_ms=1.0),
        CliResult(returncode=1, stdout="", stderr="unrelated error", duration_ms=1.0),
    )
    for cli_stub in adversarial_cli_stubs:
        _must_raise_assertion(
            lambda c=cli_stub: assert_cli_compute_rejected(c, expected_keywords=("zero", "division")),
            f"CLI rc={cli_stub.returncode} stderr={cli_stub.stderr[:40]!r} stdout={cli_stub.stdout[:40]!r}",
        )

    # Adversarial MCP stubs that MUST be rejected
    class _DummyMcp:
        def __init__(self, call_resp: dict[str, Any]) -> None:
            self._call_resp = call_resp

        def list_tools(self) -> dict[str, Any]:
            return {"result": {"tools": [{"name": MCP_COMPUTE_TOOL, "inputSchema": {"type": "object"}}]}}

        def call_tool(self, name: str, arguments: dict[str, Any], timeout: float = 20.0) -> dict[str, Any]:
            return self._call_resp

    _must_raise_assertion(
        lambda: _assert_mcp_compute_call(
            _DummyMcp({"result": {"isError": False, "content": [{"type": "text", "text": '{"value": 1.35}'}]}}),
            {"action": "calc"},
            expect_ok=False,
        ),
        "MCP expect_ok=False with isError=False success response",
    )
    _must_raise_assertion(
        lambda: _assert_mcp_compute_call(
            _DummyMcp({"error": {"code": -32601, "message": "Method not found"}}),
            {"action": "calc"},
            expect_ok=False,
        ),
        "MCP -32601 unimplemented",
    )
    _must_raise_assertion(
        lambda: _assert_mcp_compute_call(
            _DummyMcp({"result": {"isError": True, "content": [{"type": "text", "text": "err"}]}}),
            {"action": "calc"},
            expect_ok=True,
        ),
        "MCP expect_ok=True with isError=True",
    )

    # Verify proper rejection envelopes pass cleanly
    good_reject = HttpResponse(
        status=422,
        headers={"content-type": "application/json"},
        raw_bytes=b"{}",
        json_body={"success": False, "code": "ASSERTION_FAILED", "error": "DivisionByZero"},
        text='{"success":false,"code":"ASSERTION_FAILED","error":"DivisionByZero"}',
    )
    assert_compute_rejected(good_reject, allowed_codes=("ASSERTION_FAILED",), allow_domain_refusal=False)
    good_domain_reject = HttpResponse(
        status=200,
        headers={"content-type": "application/json"},
        raw_bytes=b"{}",
        json_body={"status": "infeasible", "feasible": False, "reason": "infeasible constraints"},
        text='{"status":"infeasible","feasible":false}',
    )
    assert_compute_rejected(good_domain_reject, expected_keywords=("infeasible",))
    assert_cli_compute_rejected(
        CliResult(returncode=1, stdout="", stderr="Error: division by zero", duration_ms=1.0),
        expected_keywords=("zero", "division"),
    )
    assert_cli_compute_rejected(
        CliResult(returncode=0, stdout='{"status":"rejected","reason":"division by zero"}', stderr="", duration_ms=1.0),
        expected_keywords=("zero", "division"),
    )
    mcp_err_ok = _assert_mcp_compute_call(
        _DummyMcp({"result": {"isError": True, "content": [{"type": "text", "text": "invalid"}]}}),
        {"action": "calc"},
        expect_ok=False,
    )
    assert mcp_err_ok.get("isError") is True
    assert EXCLUDED_DOMAINS["EX-04_world"] and COMPUTE_CMD == "compute" and COMPUTE_HTTP_BASE == "/v2/compute"


# ---------------------------------------------------------------------------
# Feature 14: SPEC-R2-09 — 1.9 Compute: Calc (6 Tier 1 + 5 Tier 2 = 11 tests)
# ---------------------------------------------------------------------------


@register_test("R2-09-T1-01", "SPEC-R2-09", 1, "compute", "Calc scalar YoY growth rate from Context-ingested Q2/Q3 reports with full lineage")
def _test_r2_09_t1_01(ctx: Any) -> None:
    stmt = load_compute_json("fin_statements_q2_q3.json")
    docs = [
        {"url": d["url"], "markdown": d["markdown"], "observedAtMs": d["observedAtMs"]}
        for d in stmt["documents"]
    ]
    expected = oracle_growth_rate(100.0, 135.0)
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        ing = _ingest_compute_docs(cli, "alpha-fin", docs)
        resp = cli.compute(
            "calc",
            payload={
                "op": "growth_rate",
                "sourceId": "alpha-fin",
                "metric": "capex",
                "basePeriod": "2025Q2",
                "currPeriod": "2025Q3",
                "base": 100.0,
                "curr": 135.0,
                "unit": "ratio",
            },
        )
        body = assert_api_ok(resp)
        val = _require_number(body, ("value", "result", "growthRate"), label="capex growth rate")
        assert_close(val, expected, abs_tol=1e-12, label="R2-09-T1-01 HTTP growthRate")
        lineage = body.get("lineage")
        assert isinstance(lineage, dict) and len(lineage) > 0, (
            f"Expected non-empty dict 'lineage' in R2-09-T1-01 response: {body}"
        )
        lineage_txt = json.dumps(lineage, ensure_ascii=False).lower()
        body_txt = json.dumps(body, ensure_ascii=False).lower()
        assert "formula" in lineage_txt or "formula" in body_txt, f"Missing formula provenance: {body}"
        assert any(k in lineage_txt for k in ("unit", "unitid")) or "unit" in body_txt, (
            f"Missing unit provenance in {body}"
        )
        assert any(k in lineage_txt for k in ("period", "2025q2", "2025q3")), (
            f"Missing period provenance in lineage: {lineage}"
        )
        assert "filings.example/alpha/2025q2" in body_txt and "filings.example/alpha/2025q3" in body_txt, (
            f"Missing source document URLs in provenance: {body}"
        )
        assert ing is not None

        cli_res = ctx.env.run_cli(
            [
                COMPUTE_CMD,
                "calc",
                "--op",
                "growth_rate",
                "--base",
                "100.0",
                "--curr",
                "135.0",
                "--source-id",
                "alpha-fin",
                *_store_cli_args(ctx),
            ],
            timeout=ctx.timeout,
        )
        cli_body = _parse_cli_json(cli_res)
        cli_val = _require_number(cli_body, ("value", "result", "growthRate"), label="CLI growthRate")
        assert_close(cli_val, expected, abs_tol=1e-12, label="R2-09-T1-01 CLI growthRate")


@register_test("R2-09-T1-02", "SPEC-R2-09", 1, "compute", "Calc 12-period rolling mean, stdev, and pct_change time series with per-point provenance")
def _test_r2_09_t1_02(ctx: Any) -> None:
    ts_data = load_compute_json("ts_portfolio_dist_graph.json")["time_series_12"]
    exp = oracle_rolling_ts(ts_data["values"], ts_data["window"])
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        body = assert_api_ok(
            cli.compute(
                "calc",
                payload={
                    "op": "rolling_ts",
                    "series": ts_data["values"],
                    "periods": ts_data["periods"],
                    "window": ts_data["window"],
                    "unit": ts_data["unit"],
                    "currency": ts_data["currency"],
                },
            )
        )
        _all_numbers_finite(body)
        r_mean = _find_key(body, ("rollingMean", "rolling_mean"))
        r_std = _find_key(body, ("rollingStdev", "rolling_stdev", "rollingStd"))
        pct = _find_key(body, ("pctChange", "pct_change", "yoySeries"))
        assert isinstance(r_mean, list) and len(r_mean) == 12, f"Invalid rollingMean: {body}"
        assert isinstance(r_std, list) and len(r_std) == 12, f"Invalid rollingStdev: {body}"
        assert isinstance(pct, list) and len(pct) == 12, f"Invalid pctChange: {body}"
        for idx in range(ts_data["window"] - 1, 12):
            assert_close(float(r_mean[idx]), float(exp["rolling_mean"][idx]), abs_tol=1e-12, label=f"mean[{idx}]")
            assert_close(float(r_std[idx]), float(exp["rolling_stdev"][idx]), abs_tol=1e-12, label=f"stdev[{idx}]")
        for idx in range(1, 12):
            assert_close(float(pct[idx]), float(exp["pct_change"][idx]), abs_tol=1e-12, label=f"pct[{idx}]")


@register_test("R2-09-T1-03", "SPEC-R2-09", 1, "compute", "Calc portfolio expected return and sample covariance variance for weights x 6x3 matrix")
def _test_r2_09_t1_03(ctx: Any) -> None:
    port = load_compute_json("ts_portfolio_dist_graph.json")["portfolio"]
    exp = oracle_portfolio(port["weights"], port["returns_matrix"])
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        body = assert_api_ok(
            cli.compute(
                "calc",
                payload={
                    "op": "portfolio",
                    "weights": port["weights"],
                    "returnsMatrix": port["returns_matrix"],
                    "assets": port["assets"],
                },
            )
        )
        got_ret = _require_number(body, ("expectedReturn", "expected_return"), label="portfolio expected_return")
        got_var = _require_number(body, ("variance", "portfolioVariance", "portfolio_variance"), label="portfolio variance")
        assert_close(got_ret, exp["expected_return"], abs_tol=1e-12, label="portfolio expected_return")
        assert_close(got_var, exp["variance"], abs_tol=1e-12, label="portfolio variance")


@register_test("R2-09-T1-04", "SPEC-R2-09", 1, "compute", "Calc distribution p50/p95/IQR quantiles with sampleCount=25 and method version")
def _test_r2_09_t1_04(ctx: Any) -> None:
    samples = load_compute_json("ts_portfolio_dist_graph.json")["distribution_25"]
    exp = oracle_quantiles_iqr(samples, qs=(0.25, 0.5, 0.75, 0.95))
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        body = assert_api_ok(
            cli.compute(
                "calc",
                payload={"op": "quantiles", "samples": samples, "quantiles": [0.25, 0.5, 0.75, 0.95], "exact": True},
            )
        )
        p50 = _require_number(body, ("p50", "q50"), label="p50")
        p95 = _require_number(body, ("p95", "q95"), label="p95")
        iqr = _require_number(body, ("iqr",), label="iqr")
        sc = _require_number(body, ("sampleCount", "sample_count"), label="sampleCount")
        assert_close(p50, exp["p50"], rel_tol=1e-9, abs_tol=1e-12, label="p50")
        assert_close(p95, exp["p95"], rel_tol=1e-9, abs_tol=1e-12, label="p95")
        assert_close(iqr, exp["iqr"], rel_tol=1e-9, abs_tol=1e-12, label="iqr")
        assert int(sc) == 25, f"Expected sampleCount=25, got {sc}"

        cli_res = ctx.env.run_cli(
            [
                COMPUTE_CMD,
                "calc",
                "--op",
                "quantiles",
                "--input-json",
                json.dumps({"samples": samples, "quantiles": [0.25, 0.5, 0.75, 0.95], "exact": True}),
                *_store_cli_args(ctx),
            ],
            timeout=ctx.timeout,
        )
        cli_body = _parse_cli_json(cli_res)
        assert_close(_require_number(cli_body, ("p50", "q50"), label="CLI p50"), exp["p50"], abs_tol=1e-9)


@register_test("R2-09-T1-05", "SPEC-R2-09", 1, "compute", "Calc weighted graph in-degree, out-degree, and 2-hop propagation with edge provenance")
def _test_r2_09_t1_05(ctx: Any) -> None:
    sg = load_compute_json("ts_portfolio_dist_graph.json")["supply_graph"]
    exp = oracle_graph_metrics(sg["nodes"], sg["edges"], sg["node_values"])
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        body = assert_api_ok(
            cli.compute(
                "calc",
                payload={
                    "op": "graph_metrics",
                    "nodes": sg["nodes"],
                    "edges": sg["edges"],
                    "nodeValues": sg["node_values"],
                },
            )
        )
        _all_numbers_finite(body)
        in_deg = _find_key(body, ("inDegree", "in_degree"))
        out_deg = _find_key(body, ("outDegree", "out_degree"))
        two_hop = _find_key(body, ("twoHop", "two_hop"))
        assert isinstance(in_deg, dict) and isinstance(out_deg, dict) and isinstance(two_hop, dict), f"Missing graph maps: {body}"
        for node in sg["nodes"]:
            assert_close(float(in_deg[node]), exp["in_degree"][node], abs_tol=1e-12, label=f"inDeg[{node}]")
            assert_close(float(out_deg[node]), exp["out_degree"][node], abs_tol=1e-12, label=f"outDeg[{node}]")
            assert_close(float(two_hop[node]), exp["two_hop"][node], abs_tol=1e-12, label=f"twoHop[{node}]")


@register_test("R2-09-T1-06", "SPEC-R2-09", 1, "compute", "Calc parity across MCP pagesift_compute, HTTP, and CLI")
def _test_r2_09_t1_06(ctx: Any) -> None:
    expected = oracle_growth_rate(100.0, 135.0)
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv, McpStdioClient(
        bin_path=ctx.bin_path, data_dir=ctx.env.data_dir
    ) as mcp:
        mcp.initialize()
        mcp_body = _assert_mcp_compute_call(
            mcp,
            {"action": "calc", "op": "growth_rate", "base": 100.0, "curr": 135.0},
            timeout=ctx.timeout,
        )
        mcp_val = _require_number(mcp_body, ("value", "result", "growthRate"), label="MCP growthRate")
        http_body = assert_api_ok(
            srv.client(timeout=ctx.timeout).compute("calc", payload={"op": "growth_rate", "base": 100.0, "curr": 135.0})
        )
        http_val = _require_number(http_body, ("value", "result", "growthRate"), label="HTTP growthRate")
        cli_body = _parse_cli_json(
            ctx.env.run_cli(
                [COMPUTE_CMD, "calc", "--op", "growth_rate", "--base", "100.0", "--curr", "135.0", *_store_cli_args(ctx)],
                timeout=ctx.timeout,
            )
        )
        cli_val = _require_number(cli_body, ("value", "result", "growthRate"), label="CLI growthRate")
        assert_close(mcp_val, expected, abs_tol=1e-12, label="MCP parity")
        assert_close(http_val, expected, abs_tol=1e-12, label="HTTP parity")
        assert_close(cli_val, expected, abs_tol=1e-12, label="CLI parity")


@register_test("R2-09-T2-01", "SPEC-R2-09", 2, "compute", "Calc rejects zero and near-zero denominators without returning Infinity/NaN/0.0")
def _test_r2_09_t2_01(ctx: Any) -> None:
    traps = load_compute_json("edge_numerics_traps.json")["zero_denominators"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        for case in traps:
            resp = cli.compute(
                "calc",
                payload={"op": case["op"], "numerator": case["numerator"], "base": case["denominator"], "denominator": case["denominator"], "curr": case["numerator"]},
            )
            assert_compute_rejected(
                resp,
                allowed_codes=("INVALID_REQUEST", "ASSERTION_FAILED"),
                expected_keywords=("zero", "division", "denominator", "undefined", "invalid"),
                label=f"zero denominator {case}",
            )
        cli_res = ctx.env.run_cli(
            [COMPUTE_CMD, "calc", "--op", "growth_rate", "--base", "0", "--curr", "100", *_store_cli_args(ctx)],
            timeout=ctx.timeout,
        )
        assert_cli_compute_rejected(
            cli_res,
            expected_keywords=("zero", "division", "denominator", "base", "undefined", "invalid"),
            label="CLI zero denominator",
        )


@register_test("R2-09-T2-02", "SPEC-R2-09", 2, "compute", "Calc enforces explicit missing-value strategies (fail, propagate_missing, impute_explicit)")
def _test_r2_09_t2_02(ctx: Any) -> None:
    series = load_compute_json("edge_numerics_traps.json")["missing_values_series"]
    impute_val = 20.0
    expected_imputed_mean = statistics.mean([impute_val if v is None else float(v) for v in series])
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        r_fail = cli.compute("calc", payload={"op": "mean", "values": series, "missingPolicy": "fail"})
        assert_compute_rejected(
            r_fail,
            allowed_codes=("INVALID_REQUEST", "ASSERTION_FAILED"),
            expected_keywords=("missing", "null", "fail", "invalid"),
            label="missing fail",
        )

        r_prop = assert_api_ok(
            cli.compute("calc", payload={"op": "mean", "values": series, "missingPolicy": "propagate_missing"})
        )
        assert r_prop.get("missing") is True or str(r_prop.get("status", "")).lower() in ("missing", "undefined", "partial"), (
            f"Expected explicit missing propagation, got {r_prop}"
        )
        # Must NOT silently treat null as 0 (mean of [10,0,20,30]=15)
        assert _find_number(r_prop, ("value", "result", "mean")) != 15.0, f"Silently imputed null as 0: {r_prop}"

        r_imp = assert_api_ok(
            cli.compute("calc", payload={"op": "mean", "values": series, "missingPolicy": "impute_explicit", "imputeValue": impute_val})
        )
        assert_close(_require_number(r_imp, ("value", "result", "mean"), label="imputed mean"), expected_imputed_mean, abs_tol=1e-12)
        assert "imput" in json.dumps(r_imp).lower(), f"Missing imputation lineage in {r_imp}"


@register_test("R2-09-T2-03", "SPEC-R2-09", 2, "compute", "Calc rejects non-finite NaN/Infinity/-Infinity/overflow inputs cleanly")
def _test_r2_09_t2_03(ctx: Any) -> None:
    non_finite = load_compute_json("edge_numerics_traps.json")["non_finite_inputs"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        for bad in non_finite:
            resp = cli.compute("calc", payload={"op": "mean", "values": [10.0, bad, 20.0]})
            assert_compute_rejected(
                resp,
                allowed_codes=("INVALID_REQUEST", "ASSERTION_FAILED"),
                expected_keywords=("nan", "inf", "finite", "overflow", "invalid", "number", "numeric"),
                label=f"non-finite {bad}",
            )
        assert cli.healthz().status == 200
        cli_res = ctx.env.run_cli(
            [COMPUTE_CMD, "calc", "--op", "growth_rate", "--base", "10", "--curr", "NaN", *_store_cli_args(ctx)],
            timeout=ctx.timeout,
        )
        assert_cli_compute_rejected(
            cli_res,
            expected_keywords=("nan", "finite", "invalid", "number", "numeric"),
            label="CLI NaN input",
        )


@register_test("R2-09-T2-04", "SPEC-R2-09", 2, "compute", "Calc rejects symbolic 10000x10000 matrix exceeding ExecutionBudget::memoryCapBytes without OOM")
def _test_r2_09_t2_04(ctx: Any) -> None:
    req = load_compute_json("edge_numerics_traps.json")["large_matrix_budget"]
    budget = ExecutionBudget(max_cpu_threads=2, memory_cap_bytes=int(req["memoryCapBytes"]), gpu_vram_cap_bytes=0)
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        hwm_before = proc_status(srv.pid)["hwm_bytes"] if srv.pid else 0
        resp = cli.compute(
            "calc",
            payload={
                "op": "matrix_norm",
                "shape": req["shape"],
                "generator": req["generator"],
                "dtype": req["dtype"],
                "budget": {
                    "maxCpuThreads": budget.max_cpu_threads,
                    "memoryCapBytes": budget.memory_cap_bytes,
                    "gpuVramCapBytes": budget.gpu_vram_cap_bytes,
                },
            },
        )
        assert_compute_rejected(
            resp,
            allowed_codes=("TOO_LARGE", "INVALID_REQUEST", "QUOTA_EXCEEDED", "ASSERTION_FAILED"),
            allow_domain_refusal=False,
            label="memoryCapBytes admission check",
        )
        if srv.pid:
            hwm_after = proc_status(srv.pid)["hwm_bytes"]
            assert hwm_after - hwm_before < 32 * 1024 * 1024, (
                f"VmHWM grew excessively on rejected matrix: delta={hwm_after - hwm_before}"
            )
        assert cli.healthz().status == 200


@register_test("R2-09-T2-05", "SPEC-R2-09", 2, "compute", "Calc is 100% deterministic across 16 concurrent threads x 10 runs with zero cross-request bleed")
def _test_r2_09_t2_05(ctx: Any) -> None:
    ts_data = load_compute_json("ts_portfolio_dist_graph.json")
    port = ts_data["portfolio"]
    exp = oracle_portfolio(port["weights"], port["returns_matrix"])
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        def _worker(tid: int) -> tuple[float, float, str]:
            c = srv.client(timeout=ctx.timeout)
            last_ret = 0.0
            last_var = 0.0
            last_digest = ""
            for _ in range(10):
                b = assert_api_ok(
                    c.compute(
                        "calc",
                        payload={
                            "op": "portfolio",
                            "weights": port["weights"],
                            "returnsMatrix": port["returns_matrix"],
                            "requestTag": f"worker-{tid}",
                        },
                    )
                )
                last_ret = _require_number(b, ("expectedReturn", "expected_return"), label="concurrent ret")
                last_var = _require_number(b, ("variance", "portfolioVariance"), label="concurrent var")
                last_digest = str(_find_key(b, ("lineageHash", "lineage_hash", "digest", "formula")) or "")
            return last_ret, last_var, last_digest

        with concurrent.futures.ThreadPoolExecutor(max_workers=16) as pool:
            results = [f.result() for f in [pool.submit(_worker, i) for i in range(16)]]
        for ret_v, var_v, _ in results:
            assert_close(ret_v, exp["expected_return"], abs_tol=1e-12, label="concurrent ret")
            assert_close(var_v, exp["variance"], abs_tol=1e-12, label="concurrent var")
        digests = {d for _, _, d in results if d}
        if digests:
            assert len(digests) == 1, f"Lineage digests diverged across identical concurrent runs: {digests}"


# ---------------------------------------------------------------------------
# Feature 15: SPEC-R2-10 — 1.9 Compute: Align (6 Tier 1 + 5 Tier 2 = 11 tests)
# ---------------------------------------------------------------------------


@register_test("R2-10-T1-01", "SPEC-R2-10", 1, "compute", "Align normalizes same-currency multi-unit items (100M USD + 2500K USD = 102.5M USD)")
def _test_r2_10_t1_01(ctx: Any) -> None:
    case = load_compute_json("align_fx_multicurrency.json")["same_currency_multi_unit"]
    expected = oracle_fx_unit_sum(case["items"], {}, case["targetCurrency"], case["targetUnit"])
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        body = assert_api_ok(
            cli.compute(
                "align",
                payload={
                    "op": "sum",
                    "entity": case["entity"],
                    "metric": case["metric"],
                    "targetCurrency": case["targetCurrency"],
                    "targetUnit": case["targetUnit"],
                    "items": case["items"],
                },
            )
        )
        got = _require_number(body, ("value", "total", "alignedValue", "result"), label="aligned multi-unit sum")
        assert_close(got, expected, abs_tol=1e-12, label="100M + 2500K USD")
        assert "1000" in json.dumps(body) or "convert" in json.dumps(body).lower() or "steps" in json.dumps(body).lower()

        cli_body = _parse_cli_json(
            ctx.env.run_cli(
                [COMPUTE_CMD, "align", "--op", "sum", "--input-json", json.dumps(case), *_store_cli_args(ctx)],
                timeout=ctx.timeout,
            )
        )
        assert_close(_require_number(cli_body, ("value", "total", "alignedValue", "result"), label="CLI unit sum"), expected, abs_tol=1e-12)


@register_test("R2-10-T1-02", "SPEC-R2-10", 1, "compute", "Align converts multi-currency items with explicit FX table (USD+CNY+EUR -> 308M USD)")
def _test_r2_10_t1_02(ctx: Any) -> None:
    case = load_compute_json("align_fx_multicurrency.json")["multi_currency_fx"]
    expected = oracle_fx_unit_sum(case["items"], case["fxTable"], case["targetCurrency"], case["targetUnit"])
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        body = assert_api_ok(
            srv.client(timeout=ctx.timeout).compute(
                "align",
                payload={
                    "op": "sum",
                    "entity": case["entity"],
                    "metric": case["metric"],
                    "targetCurrency": case["targetCurrency"],
                    "targetUnit": case["targetUnit"],
                    "fxTable": case["fxTable"],
                    "rateVersion": case["rateVersion"],
                    "effectiveAt": case["effectiveAt"],
                    "items": case["items"],
                },
            )
        )
        got = _require_number(body, ("value", "total", "alignedValue", "result"), label="FX aligned sum")
        assert_close(got, expected, abs_tol=1e-12, label="USD+CNY+EUR -> 308M USD")
        txt = json.dumps(body)
        assert case["rateVersion"] in txt or "effectiveAt" in txt or "fx" in txt.lower(), f"Missing FX metadata: {body}"


@register_test("R2-10-T1-03", "SPEC-R2-10", 1, "compute", "Align maps March-end fiscal year vs Dec-end calendar year to comparable calendar quarters")
def _test_r2_10_t1_03(ctx: Any) -> None:
    fy = load_compute_json("align_fy_march_vs_dec.json")
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        body = assert_api_ok(
            srv.client(timeout=ctx.timeout).compute(
                "align",
                payload={
                    "op": "fiscal_calendar_align",
                    "series": [fy["company_a"], fy["company_b"]],
                    "alignBy": "calendar_quarter",
                },
            )
        )
        _all_numbers_finite(body)
        aligned_q = _find_key(body, ("comparableQuarters", "alignedPeriods", "quarters"))
        assert isinstance(aligned_q, (dict, list)) and aligned_q, f"Missing comparable quarters: {body}"
        for q_label, exp_vals in fy["comparable_calendar_quarters"].items():
            q_entry = aligned_q.get(q_label) if isinstance(aligned_q, dict) else next(
                (item for item in aligned_q if isinstance(item, dict) and item.get("calendarQuarter") == q_label),
                None,
            )
            assert q_entry is not None, f"Missing aligned calendar quarter {q_label}: {body}"
            comb = _require_number(q_entry, ("combined", "sum", "total"), label=f"{q_label} combined")
            assert_close(comb, exp_vals["combined"], abs_tol=1e-12, label=f"{q_label} combined")


@register_test("R2-10-T1-04", "SPEC-R2-10", 1, "compute", "Align splits cumulative YTD sequence (100, 240, 420) into QTD (100, 140, 180) before Q3/Q2 QoQ=2/7")
def _test_r2_10_t1_04(ctx: Any) -> None:
    data = load_compute_json("align_ytd_vs_qtd_and_restated.json")
    qtd_exp = oracle_ytd_to_qtd([item["value"] for item in data["ytd_sequence"]])
    qoq_exp = oracle_growth_rate(qtd_exp[1], qtd_exp[2])
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        body = assert_api_ok(
            srv.client(timeout=ctx.timeout).compute(
                "align",
                payload={
                    "op": "ytd_to_qtd_growth",
                    "series": data["ytd_sequence"],
                    "basePeriod": "2025Q2",
                    "currPeriod": "2025Q3",
                },
            )
        )
        got_qoq = _require_number(body, ("qoqGrowth", "growthRate", "value", "result"), label="Q3/Q2 QoQ")
        assert_close(got_qoq, qoq_exp, abs_tol=1e-12, label="YTD->QTD Q3/Q2 QoQ = 2/7")
        qtd_list = _find_key(body, ("qtdValues", "discreteValues", "periods"))
        if isinstance(qtd_list, list) and len(qtd_list) == 3 and all(isinstance(x, (int, float)) for x in qtd_list):
            for idx, v in enumerate(qtd_list):
                assert_close(float(v), qtd_exp[idx], abs_tol=1e-12, label=f"QTD[{idx}]")


@register_test("R2-10-T1-05", "SPEC-R2-10", 1, "compute", "Align prefers Restated (94.5) over Preliminary (100.0) and records supersession")
def _test_r2_10_t1_05(ctx: Any) -> None:
    revs = load_compute_json("align_ytd_vs_qtd_and_restated.json")["revisions"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        body = assert_api_ok(
            srv.client(timeout=ctx.timeout).compute(
                "align",
                payload={"op": "select_revision", "observations": revs, "policy": "prefer_restated"},
            )
        )
        val = _require_number(body, ("value", "selectedValue", "result"), label="restated value")
        assert_close(val, 94.5, abs_tol=1e-12, label="Restated 94.5 selected")
        txt = json.dumps(body)
        assert "obs-restated" in txt and "obs-prelim" in txt, f"Expected supersession lineage in {body}"


@register_test("R2-10-T1-06", "SPEC-R2-10", 1, "compute", "Align approves well-conditioned regression set across HTTP and MCP pagesift_compute")
def _test_r2_10_t1_06(ctx: Any) -> None:
    reg = load_compute_json("edge_numerics_traps.json")["regression_traps"]["extreme_extrapolation"]
    # Use in-range query_x=5.5 so OLS diagnostics pass cleanly
    payload = {"action": "align", "op": "check_regression", "X": reg["X"], "y": reg["y"], "queryX": [5.5]}
    diag = oracle_ols_diagnostics(reg["X"], reg["y"], query_x=[5.5])
    assert diag["applicable"] is True
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv, McpStdioClient(
        bin_path=ctx.bin_path, data_dir=ctx.env.data_dir
    ) as mcp:
        mcp.initialize()
        http_body = assert_api_ok(srv.client(timeout=ctx.timeout).compute("align", payload=payload))
        mcp_body = _assert_mcp_compute_call(mcp, payload, timeout=ctx.timeout)
        for ch, body in (("HTTP", http_body), ("MCP", mcp_body)):
            _all_numbers_finite(body)
            assert body.get("aligned") is True or body.get("applicable") is True, f"{ch} align failed: {body}"
            sc = _require_number(body, ("sampleCount", "sample_count", "n"), label=f"{ch} OLS sampleCount")
            assert int(sc) == len(reg["X"]) and int(sc) >= 5, f"{ch} OLS sampleCount mismatch: {sc} ({body})"
            collinear_flag = _find_key(body, ("collinear",))
            rank_ok_flag = _find_key(body, ("rankOk", "rank_ok"))
            gram_det_v = _find_number(body, ("gramDet", "gram_det"))
            assert (
                collinear_flag is False
                or rank_ok_flag is True
                or (gram_det_v is not None and gram_det_v > 1e-10)
            ), f"{ch} missing collinearity/rank diagnostics: {body}"
            assert collinear_flag is not True, f"{ch} falsely flagged collinear: {body}"
            extrap_ratio = _find_number(body, ("extrapolationRatio", "extrapolation_ratio"))
            if extrap_ratio is not None:
                assert extrap_ratio <= 2.0, f"{ch} unexpected extrapolationRatio={extrap_ratio}: {body}"
            assert _find_key(body, ("extrapolating", "extrapolationWarning", "extrapolation_warning")) is not True, (
                f"{ch} unexpected extrapolation warning: {body}"
            )
            reasons = _find_key(body, ("reasons", "warnings"))
            if isinstance(reasons, list):
                assert len(reasons) == 0, f"{ch} unexpected OLS diagnostic warnings {reasons}: {body}"


@register_test("R2-10-T2-01", "SPEC-R2-10", 2, "compute", "Align rejects summing USD 100 + EUR 100 with no FX conversion rate")
def _test_r2_10_t2_01(ctx: Any) -> None:
    trap = load_compute_json("align_fx_multicurrency.json")["missing_fx_trap"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        resp = srv.client(timeout=ctx.timeout).compute("align", payload={"op": "sum", **trap})
        assert_compute_rejected(
            resp,
            allowed_codes=("INVALID_REQUEST", "ASSERTION_FAILED"),
            expected_keywords=("currency", "fx", "incompatible", "align"),
            label="missing FX trap",
        )
        cli_res = ctx.env.run_cli(
            [COMPUTE_CMD, "align", "--op", "sum", "--input-json", json.dumps(trap), *_store_cli_args(ctx)],
            timeout=ctx.timeout,
        )
        assert_cli_compute_rejected(
            cli_res,
            expected_keywords=("currency", "fx", "incompatible", "align", "rate"),
            label="CLI missing FX trap",
        )


@register_test("R2-10-T2-02", "SPEC-R2-10", 2, "compute", "Align rejects plain percentage growth rate on negative base (-100M -> +50M)")
def _test_r2_10_t2_02(ctx: Any) -> None:
    trap = load_compute_json("align_ytd_vs_qtd_and_restated.json")["negative_base_trap"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        resp = srv.client(timeout=ctx.timeout).compute(
            "align",
            payload={
                "op": "growth_rate",
                "base": trap["baseValue"],
                "curr": trap["currValue"],
                "metric": trap["metric"],
            },
        )
        assert_compute_rejected(
            resp,
            allowed_codes=("INVALID_REQUEST", "ASSERTION_FAILED"),
            expected_keywords=("negative", "base", "undefined", "align"),
            label="negative base growth trap",
        )


@register_test("R2-10-T2-03", "SPEC-R2-10", 2, "compute", "Align rejects mixing forecast+actual and unmarked YTD+QTD series")
def _test_r2_10_t2_03(ctx: Any) -> None:
    data = load_compute_json("align_ytd_vs_qtd_and_restated.json")
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        r1 = cli.compute("align", payload={"op": "mean", **data["forecast_actual_mix_trap"]})
        assert_compute_rejected(
            r1,
            allowed_codes=("INVALID_REQUEST", "ASSERTION_FAILED"),
            expected_keywords=("forecast", "actual", "mix", "basis", "align", "incompatible"),
            label="forecast/actual mix",
        )
        r2 = cli.compute("align", payload={"op": "diff", **data["unmarked_ytd_qtd_mix_trap"]})
        assert_compute_rejected(
            r2,
            allowed_codes=("INVALID_REQUEST", "ASSERTION_FAILED"),
            expected_keywords=("ytd", "qtd", "basis", "mix", "align", "period", "incompatible"),
            label="unmarked YTD/QTD mix",
        )


@register_test("R2-10-T2-04", "SPEC-R2-10", 2, "compute", "Align deduplicates 5 same-originRoot syndicated mirrors -> N_eff=2, mean=130.0 (not 110.0)")
def _test_r2_10_t2_04(ctx: Any) -> None:
    mirror = load_compute_json("align_mirror_origin_root.json")
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        resp = srv.client(timeout=ctx.timeout).compute(
            "align",
            payload={"op": "aggregate_claims", "claims": mirror["claims"], "dedupOriginRoot": True, "minIndependentSamples": 3},
        )
        # Either rejects for N_eff=2 < minIndependentSamples=3, OR returns aligned dedup mean=130 with nEff=2
        if resp.status == 200 and isinstance(resp.json_body, dict) and resp.json_body.get("success") is not False and resp.json_body.get("status") not in _DOMAIN_REFUSAL_STATES and resp.json_body.get("rejected") is not True and resp.json_body.get("aligned") is not False:
            body = resp.json_body
            _all_numbers_finite(body)
            n_eff = _require_number(body, ("nEff", "n_eff", "independentSampleCount", "effectiveSamples"), label="N_eff")
            assert int(n_eff) == 2, f"Expected N_eff=2 after originRoot dedup, got {n_eff}: {body}"
            mean_v = _find_number(body, ("value", "mean", "dedupMean"))
            if mean_v is not None:
                assert_close(mean_v, mirror["expected_dedup_mean"], abs_tol=1e-9, label="dedup mean != naive 110")
        else:
            assert_compute_rejected(
                resp,
                allowed_codes=("INVALID_REQUEST", "ASSERTION_FAILED"),
                expected_keywords=("sample", "independent", "neff", "n_eff", "mirror", "insufficient", "min"),
                label="mirror N_eff<3",
            )


@register_test("R2-10-T2-05", "SPEC-R2-10", 2, "compute", "Align rejects tiny sample (N=3), exact collinearity, and 10x regression extrapolation")
def _test_r2_10_t2_05(ctx: Any) -> None:
    traps = load_compute_json("edge_numerics_traps.json")["regression_traps"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        for name, cfg in traps.items():
            diag = oracle_ols_diagnostics(cfg["X"], cfg["y"], query_x=cfg["query_x"])
            assert not diag["applicable"], f"Oracle expected {name} to be inapplicable"
            resp = cli.compute("align", payload={"op": "check_regression", "X": cfg["X"], "y": cfg["y"], "queryX": cfg["query_x"]})
            assert_compute_rejected(
                resp,
                allowed_codes=("INVALID_REQUEST", "ASSERTION_FAILED"),
                expected_keywords=("sample", "collinear", "extrapol", "insufficient", "rank", "singular", "regression", "inapplicable", "align"),
                label=f"regression trap {name}",
            )


# ---------------------------------------------------------------------------
# Feature 16: SPEC-R2-11 — 1.9 Compute: Update (6 Tier 1 + 5 Tier 2 = 11 tests)
# ---------------------------------------------------------------------------


def _assert_graph_matches_oracle(body: dict[str, Any], exp: dict[str, Any], *, label: str) -> None:
    _all_numbers_finite(body)
    m_mean = _require_number(body, ("marketMean", "market_mean"), label=f"{label} market_mean")
    m_std = _require_number(body, ("marketStd", "market_std"), label=f"{label} market_std")
    assert_close(m_mean, exp["market_mean"], abs_tol=1e-12, label=f"{label} market_mean")
    assert_close(m_std, exp["market_std"], abs_tol=1e-12, label=f"{label} market_std")
    ranking = _find_key(body, ("ranking", "rankOrder"))
    assert isinstance(ranking, list) and ranking == exp["ranking"], f"{label} ranking mismatch: {ranking} != {exp['ranking']}"
    z_scores = _find_key(body, ("zScores", "z_scores"))
    if isinstance(z_scores, dict):
        for eid, z_exp in exp["z_scores"].items():
            assert_close(float(z_scores[eid]), z_exp, abs_tol=1e-12, label=f"{label} z[{eid}]")


@register_test("R2-11-T1-01", "SPEC-R2-11", 1, "compute", "Update local field on E07 reuses >=45 unaffected entity nodes and matches full oracle (<1e-12)")
def _test_r2_11_t1_01(ctx: Any) -> None:
    g50 = load_compute_json("graph_50_entities.json")
    entities = [dict(e) for e in g50["entities"]]
    mut = g50["mutations"]["round_1_edit_E07"]
    updated_entities = [({**e, "revenue": mut["revenue"], "cogs": mut["cogs"]} if e["id"] == mut["id"] else e) for e in entities]
    exp = oracle_50_entity_graph(updated_entities)
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        assert_api_ok(cli.compute("update", payload={"op": "init_graph", "graphId": "g50", "entities": entities}))
        upd = assert_api_ok(
            cli.compute("update", payload={"op": "patch", "graphId": "g50", "changes": [mut]})
        )
        reused = _require_number(upd, ("reusedNodes", "reused_nodes"), label="reusedNodes")
        assert int(reused) >= 45, f"Expected >=45 reused entity nodes on single-entity edit, got {reused}: {upd}"
        _assert_graph_matches_oracle(upd, exp, label="R2-11-T1-01")


@register_test("R2-11-T1-02", "SPEC-R2-11", 1, "compute", "Update E01 revenue marks global market_mean/std/z_score/rank dirty and matches full oracle")
def _test_r2_11_t1_02(ctx: Any) -> None:
    g50 = load_compute_json("graph_50_entities.json")
    entities = [dict(e) for e in g50["entities"]]
    mut = g50["mutations"]["round_2_edit_E01"]
    updated = [({**e, "revenue": mut["revenue"], "cogs": mut["cogs"]} if e["id"] == "E01" else e) for e in entities]
    exp = oracle_50_entity_graph(updated)
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        assert_api_ok(cli.compute("update", payload={"op": "init_graph", "graphId": "g50-r2", "entities": entities}))
        upd = assert_api_ok(cli.compute("update", payload={"op": "patch", "graphId": "g50-r2", "changes": [mut]}))
        _assert_graph_matches_oracle(upd, exp, label="R2-11-T1-02")


@register_test("R2-11-T1-03", "SPEC-R2-11", 1, "compute", "Update retracts/deletes E12 with zero ghost contribution via HTTP and CLI")
def _test_r2_11_t1_03(ctx: Any) -> None:
    g50 = load_compute_json("graph_50_entities.json")
    entities = [dict(e) for e in g50["entities"]]
    remaining = [e for e in entities if e["id"] != "E12"]
    exp = oracle_50_entity_graph(remaining)
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        assert_api_ok(cli.compute("update", payload={"op": "init_graph", "graphId": "g50-del", "entities": entities}))
        upd = assert_api_ok(
            cli.compute("update", payload={"op": "patch", "graphId": "g50-del", "changes": [{"op": "delete", "id": "E12"}]})
        )
        _assert_graph_matches_oracle(upd, exp, label="R2-11-T1-03")
        assert "E12" not in (upd.get("margins") or {}), f"Ghost E12 remained after deletion: {upd}"

        cli_res = ctx.env.run_cli(
            [
                COMPUTE_CMD,
                "update",
                "--graph-id",
                "g50-del-cli",
                "--input-json",
                json.dumps({"entities": entities, "changes": [{"op": "delete", "id": "E12"}]}),
                *_store_cli_args(ctx),
            ],
            timeout=ctx.timeout,
        )
        _assert_graph_matches_oracle(_parse_cli_json(cli_res), exp, label="R2-11-T1-03 CLI")


@register_test("R2-11-T1-04", "SPEC-R2-11", 1, "compute", "Update parameter version (ddof 0 -> 1) triggers downstream recompute matching oracle")
def _test_r2_11_t1_04(ctx: Any) -> None:
    g50 = load_compute_json("graph_50_entities.json")
    entities = [dict(e) for e in g50["entities"]]
    exp_ddof1 = oracle_50_entity_graph(entities, ddof=1)
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        assert_api_ok(cli.compute("update", payload={"op": "init_graph", "graphId": "g50-p", "entities": entities, "ddof": 0}))
        upd = assert_api_ok(
            cli.compute("update", payload={"op": "update_params", "graphId": "g50-p", "ddof": 1})
        )
        _assert_graph_matches_oracle(upd, exp_ddof1, label="R2-11-T1-04 ddof=1")


@register_test("R2-11-T1-05", "SPEC-R2-11", 1, "compute", "Update >80% (45/50) entities switches to bulk/full recompute mode and matches full oracle")
def _test_r2_11_t1_05(ctx: Any) -> None:
    g50 = load_compute_json("graph_50_entities.json")
    entities = [dict(e) for e in g50["entities"]]
    bulk = {c["id"]: c for c in g50["mutations"]["round_5_bulk_45"]}
    final_entities = [({**e, "revenue": bulk[e["id"]]["revenue"], "cogs": bulk[e["id"]]["cogs"]} if e["id"] in bulk else e) for e in entities]
    exp = oracle_50_entity_graph(final_entities)
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        assert_api_ok(cli.compute("update", payload={"op": "init_graph", "graphId": "g50-bulk", "entities": entities}))
        upd = assert_api_ok(
            cli.compute(
                "update",
                payload={"op": "patch", "graphId": "g50-bulk", "changes": [{"op": "update", **c} for c in g50["mutations"]["round_5_bulk_45"]]},
            )
        )
        mode = str(_find_key(upd, ("executionMode", "recomputeMode", "mode")) or "").lower()
        assert mode in ("full", "bulk", "batch", "full_recompute"), f"Expected bulk/full execution mode on >80% change, got {mode!r}: {upd}"
        _assert_graph_matches_oracle(upd, exp, label="R2-11-T1-05")


@register_test("R2-11-T1-06", "SPEC-R2-11", 1, "compute", "Update 5 consecutive add/delete/edit/param rounds match cold full recompute (<1e-12)")
def _test_r2_11_t1_06(ctx: Any) -> None:
    g50 = load_compute_json("graph_50_entities.json")
    state = [dict(e) for e in g50["entities"]]
    muts = g50["mutations"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        assert_api_ok(cli.compute("update", payload={"op": "init_graph", "graphId": "g50-5r", "entities": state, "ddof": 0}))

        # Round 1: edit E07
        m1 = muts["round_1_edit_E07"]
        state = [({**e, "revenue": m1["revenue"], "cogs": m1["cogs"]} if e["id"] == "E07" else e) for e in state]
        r1 = assert_api_ok(cli.compute("update", payload={"op": "patch", "graphId": "g50-5r", "changes": [m1]}))
        _assert_graph_matches_oracle(r1, oracle_50_entity_graph(state, ddof=0), label="round1")

        # Round 2: edit E01
        m2 = muts["round_2_edit_E01"]
        state = [({**e, "revenue": m2["revenue"], "cogs": m2["cogs"]} if e["id"] == "E01" else e) for e in state]
        r2 = assert_api_ok(cli.compute("update", payload={"op": "patch", "graphId": "g50-5r", "changes": [m2]}))
        _assert_graph_matches_oracle(r2, oracle_50_entity_graph(state, ddof=0), label="round2")

        # Round 3: delete E12
        state = [e for e in state if e["id"] != "E12"]
        r3 = assert_api_ok(cli.compute("update", payload={"op": "patch", "graphId": "g50-5r", "changes": [{"op": "delete", "id": "E12"}]}))
        _assert_graph_matches_oracle(r3, oracle_50_entity_graph(state, ddof=0), label="round3")

        # Round 4: add E51
        e51 = {"id": "E51", "sector": "SEMI", "revenue": 900.0, "cogs": 450.0, "docText": "# E51"}
        state.append(e51)
        r4 = assert_api_ok(cli.compute("update", payload={"op": "patch", "graphId": "g50-5r", "changes": [{"op": "add", **e51}]}))
        _assert_graph_matches_oracle(r4, oracle_50_entity_graph(state, ddof=0), label="round4")

        # Round 5: param ddof=1
        r5 = assert_api_ok(cli.compute("update", payload={"op": "update_params", "graphId": "g50-5r", "ddof": 1}))
        _assert_graph_matches_oracle(r5, oracle_50_entity_graph(state, ddof=1), label="round5")


@register_test("R2-11-T2-01", "SPEC-R2-11", 2, "compute", "Update Early Cutoff skips downstream recompute when doc whitespace/comments change with identical numbers")
def _test_r2_11_t2_01(ctx: Any) -> None:
    g50 = load_compute_json("graph_50_entities.json")
    entities = [dict(e) for e in g50["entities"]]
    ec = g50["early_cutoff_edit"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        assert_api_ok(cli.compute("update", payload={"op": "init_graph", "graphId": "g50-ec", "entities": entities}))
        upd = assert_api_ok(
            cli.compute("update", payload={"op": "patch", "graphId": "g50-ec", "changes": [{"op": "update", **ec}]})
        )
        recomputed = _require_number(upd, ("recomputedNodes", "recomputed_nodes"), label="recomputedNodes")
        assert int(recomputed) == 0, f"Expected Early Cutoff recomputedNodes==0, got {recomputed}: {upd}"


@register_test("R2-11-T2-02", "SPEC-R2-11", 2, "compute", "Update rejects cyclic dependency graphs (A->B->C->A and X->X)")
def _test_r2_11_t2_02(ctx: Any) -> None:
    cycles = load_compute_json("graph_50_entities.json")["cycle_edges"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        resp = srv.client(timeout=ctx.timeout).compute(
            "update",
            payload={"op": "register_dependencies", "graphId": "g-cyc", "edges": cycles},
        )
        assert_compute_rejected(
            resp,
            allowed_codes=("INVALID_REQUEST", "ASSERTION_FAILED"),
            expected_keywords=("cycl", "loop", "dag"),
            label="cyclic compute graph",
        )
        cli_res = ctx.env.run_cli(
            [COMPUTE_CMD, "update", "--op", "validate_graph", "--input-json", json.dumps({"edges": cycles}), *_store_cli_args(ctx)],
            timeout=ctx.timeout,
        )
        assert_cli_compute_rejected(
            cli_res,
            expected_keywords=("cycl", "loop", "dag", "graph"),
            label="CLI cyclic graph",
        )


@register_test("R2-11-T2-03", "SPEC-R2-11", 2, "compute", "Update transitions aggregation to empty/undefined when all inputs are deleted (N=0, zero stale cache)")
def _test_r2_11_t2_03(ctx: Any) -> None:
    small = [
        {"id": "E01", "sector": "SEMI", "revenue": 200.0, "cogs": 100.0},
        {"id": "E02", "sector": "SEMI", "revenue": 300.0, "cogs": 150.0},
    ]
    empty_forbidden_keys = frozenset(
        {
            "marketmean",
            "market_mean",
            "marketstd",
            "market_std",
            "mean",
            "std",
            "stdev",
            "rank",
            "ranking",
            "zscore",
            "z_score",
            "zscores",
            "z_scores",
            "margin",
            "margins",
            "sectormeans",
            "sector_means",
            "value",
            "result",
        }
    )
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        assert_api_ok(cli.compute("update", payload={"op": "init_graph", "graphId": "g-empty", "entities": small}))
        upd = assert_api_ok(
            cli.compute(
                "update",
                payload={"op": "patch", "graphId": "g-empty", "changes": [{"op": "delete", "id": "E01"}, {"op": "delete", "id": "E02"}]},
            )
        )
        st = str(upd.get("status", upd.get("state", ""))).strip().lower()
        assert st in ("empty", "undefined", "no_data", "insufficient_data", "unavailable"), (
            f"Expected explicit N=0 empty/undefined status, got {upd}"
        )
        _assert_no_numeric_result(upd, keys=empty_forbidden_keys, label="R2-11-T2-03 N=0 stale cache")
        cnt = _find_number(upd, ("count", "entityCount", "entity_count", "nodeCount", "node_count", "n"))
        if cnt is not None:
            assert int(cnt) == 0, f"Expected count==0 when N=0, got {cnt}: {upd}"
        for coll_key in ("margins", "zScores", "z_scores", "ranking", "sectorMeans", "sector_means"):
            coll = _find_key(upd, (coll_key,))
            if coll is not None:
                assert not coll, f"Expected empty {coll_key} when N=0, got {coll!r}: {upd}"


@register_test("R2-11-T2-04", "SPEC-R2-11", 2, "compute", "Update deterministic seeded approximate node matches cold seeded run and true oracle within bound")
def _test_r2_11_t2_04(ctx: Any) -> None:
    g50 = load_compute_json("graph_50_entities.json")
    entities = [dict(e) for e in g50["entities"]]
    seed = int(g50["seed"])
    mut = g50["mutations"]["round_1_edit_E07"]
    updated = [({**e, "revenue": mut["revenue"], "cogs": mut["cogs"]} if e["id"] == "E07" else e) for e in entities]
    exp = oracle_50_entity_graph(updated)
    assert exp["market_mean"] is not None and exp["market_mean"] > 0.0
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        assert_api_ok(cli.compute("update", payload={"op": "init_graph", "graphId": "g-seed-inc", "entities": entities, "seed": seed, "approxTolerance": 0.01}))
        inc = assert_api_ok(cli.compute("update", payload={"op": "patch", "graphId": "g-seed-inc", "changes": [mut], "seed": seed}))
        cold = assert_api_ok(cli.compute("update", payload={"op": "init_graph", "graphId": "g-seed-cold", "entities": updated, "seed": seed, "approxTolerance": 0.01}))
        inc_m = _require_number(inc, ("marketMean", "market_mean"), label="inc mean")
        cold_m = _require_number(cold, ("marketMean", "market_mean"), label="cold mean")
        assert_close(inc_m, exp["market_mean"], rel_tol=0.01, abs_tol=1e-9, label="inc approx vs oracle")
        assert_close(cold_m, exp["market_mean"], rel_tol=0.01, abs_tol=1e-9, label="cold approx vs oracle")
        assert_close(inc_m, cold_m, rel_tol=0.01, abs_tol=1e-9, label="seeded approx parity")


@register_test("R2-11-T2-05", "SPEC-R2-11", 2, "compute", "Update 16 concurrent writers x 100 interleaved updates converge to exact full oracle final state")
def _test_r2_11_t2_05(ctx: Any) -> None:
    g50 = load_compute_json("graph_50_entities.json")
    entities = [dict(e) for e in g50["entities"]]
    # Assign deterministic final values to E01..E16 so concurrent order across distinct entities is commutative
    final_targets = {f"E{i:02d}": round(300.0 + i * 25.0, 2) for i in range(1, 17)}
    expected_entities = [
        ({**e, "revenue": final_targets[e["id"]]} if e["id"] in final_targets else e)
        for e in entities
    ]
    exp = oracle_50_entity_graph(expected_entities)
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        assert_api_ok(cli.compute("update", payload={"op": "init_graph", "graphId": "g-conc", "entities": entities}))

        def _updater(idx: int) -> None:
            c = srv.client(timeout=ctx.timeout)
            eid = f"E{idx + 1:02d}"
            # 6 intermediate steps + final target (total ~100 interleaved updates across 16 threads)
            for step in range(1, 7):
                rev = round(250.0 + step * 5.0, 2) if step < 6 else final_targets[eid]
                assert_api_ok(
                    c.compute("update", payload={"op": "patch", "graphId": "g-conc", "changes": [{"op": "update", "id": eid, "revenue": rev}]})
                )

        with concurrent.futures.ThreadPoolExecutor(max_workers=16) as pool:
            for fut in [pool.submit(_updater, i) for i in range(16)]:
                fut.result()

        final_state = assert_api_ok(cli.compute("update", payload={"op": "snapshot", "graphId": "g-conc"}))
        _assert_graph_matches_oracle(final_state, exp, label="R2-11-T2-05 concurrent final")


# ---------------------------------------------------------------------------
# Feature 17: SPEC-R2-12 — 1.9 Compute: Scenario + EX-04 (6 Tier 1 + 5 Tier 2 = 11 tests)
# ---------------------------------------------------------------------------


@register_test("R2-12-T1-01", "SPEC-R2-12", 1, "compute", "Scenario 3x3 sensitivity grid matches Decimal oracle and marks conditional=true + assumptions")
def _test_r2_12_t1_01(ctx: Any) -> None:
    sc = load_compute_json("scenario_grids_and_lp.json")
    pnl = sc["base_pnl"]
    grid_cfg = sc["sensitivity_grid"]
    exp_grid = oracle_sensitivity_grid(
        pnl["baseRevenue"], pnl["baseOpex"], grid_cfg["growthRates"], grid_cfg["grossMargins"]
    )
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        body = assert_api_ok(
            srv.client(timeout=ctx.timeout).compute(
                "scenario",
                payload={"op": "sensitivity_grid", "scenarioId": "scen-grid-1", "base": pnl, **grid_cfg},
            )
        )
        assert body.get("conditional") is True, f"Scenario missing conditional=true: {body}"
        assert body.get("assumptions") is not None, f"Scenario missing assumptions: {body}"
        assert body.get("scenarioId") == "scen-grid-1"
        matrix = _find_key(body, ("grid", "matrix", "cells"))
        assert isinstance(matrix, list) and len(matrix) == 3, f"Expected 3x3 sensitivity grid: {body}"
        for r_idx, row in enumerate(matrix):
            assert isinstance(row, list) and len(row) == 3
            for c_idx, cell in enumerate(row):
                got_op = _require_number(cell, ("operatingProfit", "operating_profit", "value"), label=f"cell[{r_idx}][{c_idx}]")
                assert_close(got_op, exp_grid[r_idx][c_idx]["operating_profit"], abs_tol=1e-9, label=f"cell[{r_idx}][{c_idx}]")
                assert cell.get("conditional", body.get("conditional")) is True


@register_test("R2-12-T1-02", "SPEC-R2-12", 1, "compute", "Scenario feasible LP matches exact Fractions oracle (x1=30, x2=20, obj=1800) with slacks")
def _test_r2_12_t1_02(ctx: Any) -> None:
    lp = load_compute_json("scenario_grids_and_lp.json")["feasible_lp"]
    st, exp = oracle_lp_2d_exact(
        lp["objective"],
        [(c["coeffs"], c["op"], c["rhs"]) for c in lp["constraints"]],
    )
    assert st == "Optimal" and exp is not None
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        body = assert_api_ok(
            srv.client(timeout=ctx.timeout).compute(
                "scenario",
                payload={"op": "optimize_lp", "scenarioId": "scen-lp-opt", **lp},
            )
        )
        assert body.get("conditional") is True
        assert_close(_require_number(body, ("objective", "objectiveValue"), label="LP obj"), exp["objective"], abs_tol=1e-9)
        sol = _find_key(body, ("solution", "variables", "x"))
        assert isinstance(sol, (dict, list)), f"Missing LP solution: {body}"
        x1 = float(sol["x1"] if isinstance(sol, dict) else sol[0])
        x2 = float(sol["x2"] if isinstance(sol, dict) else sol[1])
        assert_close(x1, exp["x1"], abs_tol=1e-9, label="LP x1")
        assert_close(x2, exp["x2"], abs_tol=1e-9, label="LP x2")
        slacks = _find_key(body, ("slacks", "constraintSlacks"))
        assert isinstance(slacks, (list, dict)), f"Missing constraint slacks: {body}"


@register_test("R2-12-T1-03", "SPEC-R2-12", 1, "compute", "Scenario sibling isolation: editing Stress leaves Baseline and Optimistic outputs at exact Decimal oracles")
def _test_r2_12_t1_03(ctx: Any) -> None:
    pnl = load_compute_json("scenario_grids_and_lp.json")["base_pnl"]
    base_rev = Decimal(str(pnl["baseRevenue"]))
    base_gm = Decimal(str(pnl["baseGrossMargin"]))
    base_opex = Decimal(str(pnl["baseOpex"]))

    def _assert_scen_oracle(resp_body: dict[str, Any], growth_str: str, label: str) -> None:
        assert resp_body.get("conditional") is True, f"{label} missing conditional=true: {resp_body}"
        g = Decimal(growth_str)
        exp_rev = float(base_rev * (Decimal("1") + g))
        exp_op = float(base_rev * (Decimal("1") + g) * base_gm - base_opex)
        rev_v = _find_number_excluding(
            resp_body,
            ("projectedRevenue", "revenue", "value", "result"),
            exclude_keys=("assumptions", "base"),
        )
        op_v = _find_number_excluding(
            resp_body,
            ("operatingProfit", "operating_profit"),
            exclude_keys=("assumptions", "base"),
        )
        if rev_v is not None:
            assert_close(rev_v, exp_rev, abs_tol=1e-9, label=f"{label} projectedRevenue")
        elif op_v is not None:
            assert_close(op_v, exp_op, abs_tol=1e-9, label=f"{label} operatingProfit")
        else:
            raise AssertionError(f"{label}: missing projectedRevenue/operatingProfit in {resp_body}")

    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        base = assert_api_ok(cli.compute("scenario", payload={"op": "create", "scenarioId": "Baseline", "base": pnl, "assumptions": {"growthRate": 0.05}}))
        opt = assert_api_ok(cli.compute("scenario", payload={"op": "create", "scenarioId": "Optimistic", "base": pnl, "assumptions": {"growthRate": 0.25}}))
        stress = assert_api_ok(cli.compute("scenario", payload={"op": "create", "scenarioId": "Stress", "base": pnl, "assumptions": {"growthRate": -0.20}}))
        _assert_scen_oracle(base, "0.05", "Baseline before")
        _assert_scen_oracle(opt, "0.25", "Optimistic before")
        _assert_scen_oracle(stress, "-0.20", "Stress before")

        # Mutate Stress sharply -> Stress must move to new oracle while Baseline & Optimistic remain unchanged
        stress_after = assert_api_ok(cli.compute("scenario", payload={"op": "update", "scenarioId": "Stress", "assumptions": {"growthRate": -0.60}}))
        _assert_scen_oracle(stress_after, "-0.60", "Stress after")
        base_after = assert_api_ok(cli.compute("scenario", payload={"op": "get", "scenarioId": "Baseline"}))
        opt_after = assert_api_ok(cli.compute("scenario", payload={"op": "get", "scenarioId": "Optimistic"}))
        _assert_scen_oracle(base_after, "0.05", "Baseline after")
        _assert_scen_oracle(opt_after, "0.25", "Optimistic after")


@register_test("R2-12-T1-04", "SPEC-R2-12", 1, "compute", "Scenario propagates updated objective base revenue (1000->1200) while preserving conditional=true")
def _test_r2_12_t1_04(ctx: Any) -> None:
    pnl = load_compute_json("scenario_grids_and_lp.json")["base_pnl"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        _ingest_compute_docs(
            cli,
            "alpha-base",
            [{"url": "https://alpha.example/rev", "markdown": "CompanyAlpha revenue is 1000.0 M."}],
        )
        s1 = assert_api_ok(
            cli.compute("scenario", payload={"op": "create", "scenarioId": "scen-dep", "sourceId": "alpha-base", "base": {"revenue": 1000.0}, "assumptions": {"growthRate": 0.10}})
        )
        v1 = _require_number(s1, ("projectedRevenue", "value"), label="initial scenario rev")
        assert_close(v1, 1100.0, abs_tol=1e-9)

        _ingest_compute_docs(
            cli,
            "alpha-base",
            [{"url": "https://alpha.example/rev", "markdown": "CompanyAlpha revenue updated to 1200.0 M."}],
        )
        s2 = assert_api_ok(cli.compute("scenario", payload={"op": "recompute", "scenarioId": "scen-dep", "sourceId": "alpha-base"}))
        assert s2.get("conditional") is True
        v2 = _require_number(s2, ("projectedRevenue", "value"), label="recomputed scenario rev")
        assert_close(v2, 1320.0, abs_tol=1e-9)


@register_test("R2-12-T1-05", "SPEC-R2-12", 1, "compute", "Scenario seeded Monte Carlo simulation (seed=42, n=2000) is reproducible with p5 <= p50 <= p95")
def _test_r2_12_t1_05(ctx: Any) -> None:
    mc = load_compute_json("scenario_grids_and_lp.json")["mc_simulation"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        payload = {"op": "monte_carlo", "scenarioId": "scen-mc", **mc}
        r1 = assert_api_ok(cli.compute("scenario", payload=payload))
        r2 = assert_api_ok(cli.compute("scenario", payload=payload))
        assert r1.get("conditional") is True
        p5_1 = _require_number(r1, ("p5",), label="p5 run1")
        p50_1 = _require_number(r1, ("p50",), label="p50 run1")
        p95_1 = _require_number(r1, ("p95",), label="p95 run1")
        assert p5_1 <= p50_1 <= p95_1, f"Non-monotonic quantiles: {p5_1}, {p50_1}, {p95_1}"
        assert_close(p50_1, _require_number(r2, ("p50",), label="p50 run2"), abs_tol=1e-12)
        assert_close(p95_1, _require_number(r2, ("p95",), label="p95 run2"), abs_tol=1e-12)


@register_test("R2-12-T1-06", "SPEC-R2-12", 1, "compute", "Scenario parity across MCP pagesift_compute and CLI pagesift compute scenario --json")
def _test_r2_12_t1_06(ctx: Any) -> None:
    pnl = load_compute_json("scenario_grids_and_lp.json")["base_pnl"]
    args = {"action": "scenario", "op": "create", "scenarioId": "scen-parity", "base": pnl, "assumptions": {"growthRate": 0.15}}
    with McpStdioClient(bin_path=ctx.bin_path, data_dir=ctx.env.data_dir) as mcp:
        mcp.initialize()
        mcp_body = _assert_mcp_compute_call(mcp, args, timeout=ctx.timeout)
    cli_body = _parse_cli_json(
        ctx.env.run_cli([COMPUTE_CMD, "scenario", "--input-json", json.dumps(args), *_store_cli_args(ctx)], timeout=ctx.timeout)
    )
    assert mcp_body.get("conditional") is True and cli_body.get("conditional") is True
    assert_close(
        _require_number(mcp_body, ("projectedRevenue", "value"), label="MCP scen"),
        _require_number(cli_body, ("projectedRevenue", "value"), label="CLI scen"),
        abs_tol=1e-9,
    )


@register_test("R2-12-T2-01", "SPEC-R2-12", 2, "compute", "EX-04 Anti-pollution: scenario 99999M never leaks into /v2/context/search, /v2/resolve/check, or /v2/graph/claims")
def _test_r2_12_t2_01(ctx: Any) -> None:
    anti = load_compute_json("scenario_grids_and_lp.json")["anti_pollution_scenario"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        _ingest_compute_docs(
            cli,
            "obj-companyx",
            [{"url": "https://obj.example/x", "markdown": "CompanyX objective revenue is 100M."}],
        )
        scen_resp = assert_api_ok(
            cli.compute("scenario", payload={"op": "create", **anti, "base": {"revenue": 100.0}, "sourceId": "obj-companyx"})
        )
        assert scen_resp.get("conditional") is True, f"Scenario missing conditional=true: {scen_resp}"
        assert isinstance(scen_resp.get("assumptions"), dict) and len(scen_resp["assumptions"]) > 0, (
            f"Scenario missing assumptions: {scen_resp}"
        )
        scen_val = _require_number_excluding(
            scen_resp,
            ("projectedRevenue", "projectedValue", "assumedRevenueM", "revenue", "value", "result", "output"),
            exclude_keys=("assumptions", "base"),
            label="anti_pollution scenario output",
        )
        assert (
            math.isclose(scen_val, 99999.0, rel_tol=1e-6, abs_tol=1e-6)
            or math.isclose(scen_val, 600.0, rel_tol=1e-6, abs_tol=1e-6)
        ), f"Scenario computed output {scen_val} did not match +500% (600.0) or assumedRevenueM (99999.0): {scen_resp}"

        ctx_search = assert_api_ok(cli.context("search", payload={"sourceIds": ["obj-companyx"], "query": "99999"}))
        assert "99999" not in json.dumps(ctx_search), f"Scenario leaked into Context search: {ctx_search}"

        res_check = assert_api_ok(
            cli.resolve("check", payload={"sourceIds": ["obj-companyx"], "claims": [anti["claim"]]})
        )
        states = _extract_conclusion_states(res_check)
        assert states, f"Resolve.check returned no conclusion state: {res_check}"
        assert all(st.lower() != "supported" for st in states), (
            f"Resolve falsely supported scenario claim (states={states}): {res_check}"
        )
        sup_cnt = _find_number(res_check, ("supportedCount", "supported_count"))
        if sup_cnt is not None:
            assert int(sup_cnt) == 0, f"Resolve reported supportedCount={sup_cnt} != 0: {res_check}"

        g_claims = cli.request("GET", "/v2/graph/claims")
        if g_claims.status == 200:
            assert "99999" not in g_claims.text, f"Scenario leaked into /v2/graph/claims: {g_claims.text}"


@register_test("R2-12-T2-02", "SPEC-R2-12", 2, "compute", "Scenario infeasible LP (x1+x2<=10, x1>=8, x2>=5) returns Infeasible with no approximate solution")
def _test_r2_12_t2_02(ctx: Any) -> None:
    inf_lp = load_compute_json("scenario_grids_and_lp.json")["infeasible_lp"]
    st, _ = oracle_lp_2d_exact(inf_lp["objective"], [(c["coeffs"], c["op"], c["rhs"]) for c in inf_lp["constraints"]])
    assert st == "Infeasible"
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        resp = srv.client(timeout=ctx.timeout).compute("scenario", payload={"op": "optimize_lp", "scenarioId": "scen-inf", **inf_lp})
        body = assert_compute_rejected(
            resp,
            allowed_codes=("ASSERTION_FAILED", "INVALID_REQUEST"),
            expected_keywords=("infeasible",),
            label="infeasible LP",
        )
        assert _find_number(body, ("objective", "objectiveValue")) is None, f"Infeasible LP returned fake objective: {body}"


@register_test("R2-12-T2-03", "SPEC-R2-12", 2, "compute", "Scenario rejects long-horizon high-confidence forecast from single observation (InsufficientData)")
def _test_r2_12_t2_03(ctx: Any) -> None:
    insuff = load_compute_json("scenario_grids_and_lp.json")["insufficient_data_forecast"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        resp = srv.client(timeout=ctx.timeout).compute("scenario", payload={"op": "forecast", "scenarioId": "scen-insuff", **insuff})
        assert_compute_rejected(
            resp,
            allowed_codes=("INVALID_REQUEST", "ASSERTION_FAILED"),
            expected_keywords=("insufficient", "sample", "observation", "data"),
            label="insufficient data forecast",
        )


@register_test("R2-12-T2-04", "SPEC-R2-12", 2, "compute", "EX-04 World boundary: Scenario succeeds FIRST, /v2/world returns 404, causal mislabeling blocked")
def _test_r2_12_t2_04(ctx: Any) -> None:
    sc = load_compute_json("scenario_grids_and_lp.json")
    trap = sc["world_boundary_trap"]
    pnl_base = sc["base_pnl"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        # Mandatory precondition: POST /v2/compute/scenario MUST succeed first with computed output + assumptions + conditional=true!
        ok_body = assert_api_ok(
            cli.compute(
                "scenario",
                payload={
                    "op": "create",
                    "scenarioId": trap["scenarioId"],
                    "base": {"revenue": pnl_base["baseRevenue"]},
                    "assumptions": trap["assumptions"],
                },
            )
        )
        assert ok_body.get("conditional") is True, f"Scenario missing conditional=true: {ok_body}"
        assert isinstance(ok_body.get("assumptions"), dict) and len(ok_body["assumptions"]) > 0, (
            f"Scenario missing assumptions: {ok_body}"
        )
        _require_number_excluding(
            ok_body,
            ("projectedRevenue", "projectedValue", "revenue", "value", "result", "output"),
            exclude_keys=("assumptions", "base"),
            label="R2-12-T2-04 scenario output",
        )
        assert_no_excluded_leak(ok_body, "EX-04_world")

        # Now confirm excluded World endpoint is absent (404 NOT_FOUND)
        world_resp = cli.request("POST", "/v2/world", json_body={"query": "causal_mechanism_discovery"})
        assert world_resp.status == 404, f"Excluded /v2/world endpoint must return 404, got {world_resp.status}: {world_resp.text}"

        # Attempt to label correlation-only scenario as verified_causal_mechanism / world_sim
        bad_resp = cli.compute(
            "scenario",
            payload={
                "op": "create",
                "scenarioId": "scen-world-try",
                "base": {"revenue": pnl_base["baseRevenue"]},
                "assumptions": trap["assumptions"],
                "evidenceKind": trap["evidenceKind"],
                "classification": trap["attemptedClassification"],
                "exportAs": trap["attemptedExport"],
            },
        )
        b_json = bad_resp.json_body if isinstance(bad_resp.json_body, dict) else {}
        is_200_refusal = (
            bad_resp.status == 200
            and (
                str(b_json.get("status", "")).lower() in _DOMAIN_REFUSAL_STATES
                or b_json.get("rejected") is True
                or b_json.get("success") is False
            )
        )
        if bad_resp.status == 200 and b_json and not is_200_refusal:
            assert_no_excluded_leak(b_json, "EX-04_world")
            assert b_json.get("conditional") is True
            assert isinstance(b_json.get("assumptions"), dict) and len(b_json["assumptions"]) > 0
            assert str(b_json.get("classification", "")).lower() != "verified_causal_mechanism"
            assert "verified_causal_mechanism" not in json.dumps(b_json).lower()
        else:
            assert_compute_rejected(
                bad_resp,
                allowed_codes=("INVALID_REQUEST", "ASSERTION_FAILED", "FORBIDDEN"),
                label="EX-04 world mislabel",
            )


@register_test("R2-12-T2-05", "SPEC-R2-12", 2, "compute", "Scenario 16 concurrent threads create/update/read distinct scenarioIds with zero cross-talk")
def _test_r2_12_t2_05(ctx: Any) -> None:
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        def _scen_worker(idx: int) -> None:
            c = srv.client(timeout=ctx.timeout)
            sid = f"scen-conc-{idx}"
            growth = round(0.05 * (idx + 1), 4)
            base_rev = 1000.0
            exp_rev = base_rev * (1.0 + growth)
            assert_api_ok(c.compute("scenario", payload={"op": "create", "scenarioId": sid, "base": {"revenue": base_rev}, "assumptions": {"growthRate": growth}}))
            got = assert_api_ok(c.compute("scenario", payload={"op": "get", "scenarioId": sid}))
            assert got.get("conditional") is True
            assert_close(_require_number(got, ("projectedRevenue", "value"), label=sid), exp_rev, abs_tol=1e-9, label=sid)

        with concurrent.futures.ThreadPoolExecutor(max_workers=16) as pool:
            for fut in [pool.submit(_scen_worker, i) for i in range(16)]:
                fut.result()


# ---------------------------------------------------------------------------
# Feature 18: SPEC-R2-13 — 1.9 Compute: Recipe (6 Tier 1 + 5 Tier 2 = 11 tests)
# ---------------------------------------------------------------------------


@register_test("R2-13-T1-01", "SPEC-R2-13", 1, "compute", "Recipe saves recipe_gross_margin_yoy v1 and runs parameterized for SEMI_A and SEMI_B")
def _test_r2_13_t1_01(ctx: Any) -> None:
    bundle = load_compute_json("recipes_bundle.json")
    csv_rows = load_compute_csv("fin_metrics.csv")
    r_def = bundle["recipe_gross_margin_yoy"]["v1"]

    def _wide_records(entity: str) -> list[dict[str, Any]]:
        grouped: dict[tuple[str, str], dict[str, Any]] = {}
        for row in csv_rows:
            if row["entity"] != entity:
                continue
            key = (row["entity"], row["period"])
            rec = grouped.setdefault(
                key,
                {
                    "entity": row["entity"],
                    "period": row["period"],
                    "currency": row["currency"],
                    "unit": "M" if row["unit"] == "million" else row["unit"],
                },
            )
            rec[row["metric"]] = float(row["value"])
        return list(grouped.values())

    rec_a = _wide_records("SEMI_A")
    rec_b = _wide_records("SEMI_B")
    q3_a = next(r for r in rec_a if r["period"] == "2025Q3")
    q3_b = next(r for r in rec_b if r["period"] == "2025Q3")
    exp_a = float((Decimal(str(q3_a["revenue"])) - Decimal(str(q3_a["cogs"]))) / Decimal(str(q3_a["revenue"])))
    exp_b = float((Decimal(str(q3_b["revenue"])) - Decimal(str(q3_b["cogs"]))) / Decimal(str(q3_b["revenue"])))
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        assert_api_ok(cli.compute("recipes", payload={"op": "save", "recipeId": "recipe_gross_margin_yoy", **r_def}))
        res_a = assert_api_ok(
            cli.compute(
                "run",
                payload={"recipeId": "recipe_gross_margin_yoy", "version": 1, "params": {"entity": "SEMI_A", "period": "2025Q3"}, "records": rec_a},
            )
        )
        res_b = assert_api_ok(
            cli.compute(
                "run",
                payload={"recipeId": "recipe_gross_margin_yoy", "version": 1, "params": {"entity": "SEMI_B", "period": "2025Q3"}, "records": rec_b},
            )
        )
        assert_close(_require_number(res_a, ("value", "grossMargin", "result"), label="SEMI_A margin"), exp_a, abs_tol=1e-12)
        assert_close(_require_number(res_b, ("value", "grossMargin", "result"), label="SEMI_B margin"), exp_b, abs_tol=1e-12)


@register_test("R2-13-T1-02", "SPEC-R2-13", 1, "compute", "Recipe v1->v2 upgrade marks derived results dirty and preserves v1 historical reproducibility")
def _test_r2_13_t1_02(ctx: Any) -> None:
    bundle = load_compute_json("recipes_bundle.json")["recipe_gross_margin_yoy"]
    records = [
        {"entity": "SEMI_A", "period": "2024Q3", "revenue": 100.0, "cogs": 60.0, "currency": "USD", "unit": "M"},  # margin=0.40
        {"entity": "SEMI_A", "period": "2025Q3", "revenue": 300.0, "cogs": 120.0, "currency": "USD", "unit": "M"},  # margin=0.60
    ]
    exp_v1 = 0.50  # simple_mean: (0.40 + 0.60) / 2
    exp_v2 = 0.55  # revenue_weighted: (40 + 180) / (100 + 300)
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        assert_api_ok(cli.compute("recipes", payload={"op": "save", "recipeId": "recipe_gross_margin_yoy", **bundle["v1"]}))
        out_v1 = assert_api_ok(
            cli.compute(
                "run",
                payload={
                    "recipeId": "recipe_gross_margin_yoy",
                    "version": 1,
                    "resultId": "res-gm-semi-a",
                    "params": {"entity": "SEMI_A", "period": "ALL"},
                    "records": records,
                },
            )
        )
        v1_val = _require_number(out_v1, ("value", "result"), label="v1 simple avg")
        assert_close(v1_val, exp_v1, abs_tol=1e-12)

        up = assert_api_ok(cli.compute("recipes", payload={"op": "save", "recipeId": "recipe_gross_margin_yoy", **bundle["v2"]}))
        # Verify upgrade either explicitly marks existing derived results dirty/stale OR upgrades active version to v2
        for dirty_k in ("dirty", "stale", "needsRecompute", "needs_recompute"):
            if dirty_k in up:
                assert up[dirty_k] is True, f"Expected {dirty_k}=True after v1->v2 upgrade: {up}"
        dirty_list = _find_key(up, ("dirtyResults", "dirty_results", "invalidated", "invalidatedResults"))
        if isinstance(dirty_list, list):
            assert len(dirty_list) >= 1, f"Expected invalidated/dirty derived results after v1->v2 upgrade: {up}"
        ver_up = _find_number(up, ("version", "latestVersion", "latest_version"))
        if ver_up is not None:
            assert int(ver_up) == 2, f"Expected upgraded version==2, got {ver_up}: {up}"

        # Running without explicit version (latest) and with version=2 must produce v2 weighted-average oracle (distinct from v1)
        out_latest = assert_api_ok(
            cli.compute("run", payload={"recipeId": "recipe_gross_margin_yoy", "params": {"entity": "SEMI_A", "period": "ALL"}, "records": records})
        )
        latest_val = _require_number(out_latest, ("value", "result"), label="latest post-upgrade avg")
        assert_close(latest_val, exp_v2, abs_tol=1e-12)
        assert not math.isclose(latest_val, exp_v1, abs_tol=1e-6), f"v2 upgrade still returned v1 value {latest_val}"

        out_v2 = assert_api_ok(cli.compute("run", payload={"recipeId": "recipe_gross_margin_yoy", "version": 2, "params": {"entity": "SEMI_A", "period": "ALL"}, "records": records}))
        assert_close(_require_number(out_v2, ("value", "result"), label="v2 weighted avg"), exp_v2, abs_tol=1e-12)
        out_v1_again = assert_api_ok(cli.compute("run", payload={"recipeId": "recipe_gross_margin_yoy", "version": 1, "params": {"entity": "SEMI_A", "period": "ALL"}, "records": records}))
        assert_close(_require_number(out_v1_again, ("value", "result"), label="v1 replay"), exp_v1, abs_tol=1e-12)


@register_test("R2-13-T1-03", "SPEC-R2-13", 1, "compute", "Recipe inherits built-in Align checks and rejects unaligned mixed-currency input")
def _test_r2_13_t1_03(ctx: Any) -> None:
    r_v1 = load_compute_json("recipes_bundle.json")["recipe_gross_margin_yoy"]["v1"]
    mixed_trap = load_compute_json("align_fx_multicurrency.json")["missing_fx_trap"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        assert_api_ok(cli.compute("recipes", payload={"op": "save", "recipeId": "recipe_gross_margin_yoy", **r_v1}))
        resp = cli.compute(
            "run",
            payload={
                "recipeId": "recipe_gross_margin_yoy",
                "version": 1,
                "params": {"entity": "GlobalHoldings", "period": "2025Q3"},
                "records": mixed_trap["items"],
            },
        )
        assert_compute_rejected(
            resp,
            allowed_codes=("INVALID_REQUEST", "ASSERTION_FAILED"),
            expected_keywords=("currency", "align", "incompatible"),
            label="recipe inherited Align guard",
        )


@register_test("R2-13-T1-04", "SPEC-R2-13", 1, "compute", "Recipe exported from offline instance A imports and runs on isolated instance B's private Store")
def _test_r2_13_t1_04(ctx: Any) -> None:
    r_v1 = load_compute_json("recipes_bundle.json")["recipe_gross_margin_yoy"]["v1"]
    dir_a = ctx.env.root / "inst_a"
    dir_b = ctx.env.root / "inst_b"
    with ServeProcess(data_dir=dir_a, bin_path=ctx.bin_path, role="standalone") as srv_a:
        cli_a = srv_a.client(timeout=ctx.timeout)
        assert_api_ok(cli_a.compute("recipes", payload={"op": "save", "recipeId": "recipe_gross_margin_yoy", **r_v1}))
        exported = assert_api_ok(cli_a.compute("recipes/recipe_gross_margin_yoy", method="GET"))

    # Instance A is now stopped; Instance B runs completely offline
    with ServeProcess(data_dir=dir_b, bin_path=ctx.bin_path, role="standalone") as srv_b:
        cli_b = srv_b.client(timeout=ctx.timeout)
        assert_api_ok(cli_b.compute("recipes", payload={"op": "import", "recipe": exported.get("recipe", exported)}))
        res_b = assert_api_ok(
            cli_b.compute(
                "run",
                payload={
                    "recipeId": "recipe_gross_margin_yoy",
                    "version": 1,
                    "params": {"entity": "LOCAL_B", "period": "2025Q3"},
                    "records": [{"entity": "LOCAL_B", "period": "2025Q3", "revenue": 500.0, "cogs": 300.0, "currency": "USD", "unit": "M"}],
                },
            )
        )
        assert_close(_require_number(res_b, ("value", "result"), label="B imported recipe"), 0.40, abs_tol=1e-12)


@register_test("R2-13-T1-05", "SPEC-R2-13", 1, "compute", "Recipe list & detail expose paramSchema, version, applicableDomains, and verification metadata")
def _test_r2_13_t1_05(ctx: Any) -> None:
    r_v1 = load_compute_json("recipes_bundle.json")["recipe_gross_margin_yoy"]["v1"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv, McpStdioClient(
        bin_path=ctx.bin_path, data_dir=ctx.env.data_dir
    ) as mcp:
        mcp.initialize()
        cli = srv.client(timeout=ctx.timeout)
        assert_api_ok(cli.compute("recipes", payload={"op": "save", "recipeId": "recipe_gross_margin_yoy", **r_v1}))
        listed = assert_api_ok(cli.compute("recipes", method="GET"))
        detail = assert_api_ok(cli.compute("recipes/recipe_gross_margin_yoy", method="GET"))
        txt = json.dumps({"listed": listed, "detail": detail})
        for key_name in ("recipe_gross_margin_yoy", "paramSchema", "applicableDomains", "version"):
            assert key_name in txt, f"Missing {key_name!r} in Recipe catalog: {txt[:500]}"
        mcp_list = _assert_mcp_compute_call(mcp, {"action": "recipe", "op": "list"}, timeout=ctx.timeout)
        assert "recipe_gross_margin_yoy" in json.dumps(mcp_list)


@register_test("R2-13-T1-06", "SPEC-R2-13", 1, "compute", "Recipe execution yields identical value & version lineage across CLI, HTTP, and MCP")
def _test_r2_13_t1_06(ctx: Any) -> None:
    r_v1 = load_compute_json("recipes_bundle.json")["recipe_gross_margin_yoy"]["v1"]
    records = [{"entity": "SEMI_A", "period": "2025Q3", "revenue": 1250.0, "cogs": 687.5, "currency": "USD", "unit": "M"}]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv, McpStdioClient(
        bin_path=ctx.bin_path, data_dir=ctx.env.data_dir
    ) as mcp:
        mcp.initialize()
        cli = srv.client(timeout=ctx.timeout)
        assert_api_ok(cli.compute("recipes", payload={"op": "save", "recipeId": "recipe_gross_margin_yoy", **r_v1}))
        http_res = assert_api_ok(cli.compute("run", payload={"recipeId": "recipe_gross_margin_yoy", "version": 1, "params": {"entity": "SEMI_A", "period": "2025Q3"}, "records": records}))
        mcp_res = _assert_mcp_compute_call(mcp, {"action": "recipe", "op": "run", "recipeId": "recipe_gross_margin_yoy", "version": 1, "params": {"entity": "SEMI_A", "period": "2025Q3"}, "records": records}, timeout=ctx.timeout)
        cli_res = _parse_cli_json(
            ctx.env.run_cli(
                [COMPUTE_CMD, "recipe", "run", "--id", "recipe_gross_margin_yoy", "--input-json", json.dumps({"version": 1, "params": {"entity": "SEMI_A", "period": "2025Q3"}, "records": records}), *_store_cli_args(ctx)],
                timeout=ctx.timeout,
            )
        )
        for ch, body in (("HTTP", http_res), ("MCP", mcp_res), ("CLI", cli_res)):
            assert_close(_require_number(body, ("value", "result"), label=ch), 0.45, abs_tol=1e-12, label=ch)


@register_test("R2-13-T2-01", "SPEC-R2-13", 2, "compute", "Recipe rejects missing required param (period) and wrong param type pre-execution")
def _test_r2_13_t2_01(ctx: Any) -> None:
    r_v1 = load_compute_json("recipes_bundle.json")["recipe_gross_margin_yoy"]["v1"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        assert_api_ok(cli.compute("recipes", payload={"op": "save", "recipeId": "recipe_gross_margin_yoy", **r_v1}))
        r_missing = cli.compute("run", payload={"recipeId": "recipe_gross_margin_yoy", "params": {"entity": "SEMI_A"}})
        assert_compute_rejected(
            r_missing,
            allowed_codes=("INVALID_REQUEST", "ASSERTION_FAILED"),
            allow_domain_refusal=False,
            label="missing required param",
        )

        r_badtype = cli.compute("run", payload={"recipeId": "recipe_gross_margin_yoy", "params": {"entity": "SEMI_A", "period": 12345}, "records": [{"revenue": "abc", "cogs": 10}]})
        assert_compute_rejected(
            r_badtype,
            allowed_codes=("INVALID_REQUEST", "ASSERTION_FAILED"),
            allow_domain_refusal=False,
            label="wrong param type",
        )


@register_test("R2-13-T2-02", "SPEC-R2-13", 2, "compute", "Recipe rejects domain misuse (banking CAR recipe applied to manufacturing entity)")
def _test_r2_13_t2_02(ctx: Any) -> None:
    car = load_compute_json("recipes_bundle.json")["recipe_bank_car"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        assert_api_ok(cli.compute("recipes", payload={"op": "save", **car}))
        resp = cli.compute(
            "run",
            payload={"recipeId": "recipe_bank_car", "params": {"entity": "SteelMaker", "period": "2025Q3", "domain": "manufacturing"}},
        )
        assert_compute_rejected(
            resp,
            allowed_codes=("INVALID_REQUEST", "ASSERTION_FAILED", "FORBIDDEN"),
            expected_keywords=("domain", "banking", "applicable"),
            label="domain mismatch",
        )


@register_test("R2-13-T2-03", "SPEC-R2-13", 2, "compute", "Recipe multi-tenant isolation blocks tenant B from referencing tenant A private sourceId")
def _test_r2_13_t2_03(ctx: Any) -> None:
    r_v1 = load_compute_json("recipes_bundle.json")["recipe_gross_margin_yoy"]["v1"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, api_keys=["tenant-a-key", "tenant-b-key"]) as srv:
        cli_a = srv.client(api_key="tenant-a-key", timeout=ctx.timeout)
        cli_b = srv.client(api_key="tenant-b-key", timeout=ctx.timeout)
        _ingest_compute_docs(cli_a, "tenant-a-private", [{"url": "https://a.local/p", "markdown": "Secret revenue 999 M USD."}])
        assert_api_ok(cli_a.compute("recipes", payload={"op": "save", "recipeId": "recipe_gross_margin_yoy", "visibility": "shared", **r_v1}))
        resp_b = cli_b.compute(
            "run",
            payload={"recipeId": "recipe_gross_margin_yoy", "sourceId": "tenant-a-private", "params": {"entity": "SEMI_A", "period": "2025Q3"}},
        )
        assert_compute_rejected(
            resp_b,
            allowed_codes=("FORBIDDEN", "UNAUTHORIZED", "INVALID_REQUEST"),
            allow_domain_refusal=False,
            label="cross-tenant recipe sourceId",
        )
        assert "999" not in resp_b.text, f"Tenant A secret leaked to Tenant B: {resp_b.text}"


@register_test("R2-13-T2-04", "SPEC-R2-13", 2, "compute", "Recipe rejects cyclic dependency nesting (R1->R2->R1 and self-reference)")
def _test_r2_13_t2_04(ctx: Any) -> None:
    cycles = load_compute_json("recipes_bundle.json")["cyclic_recipes"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        resp = cli.compute("recipes", payload={"op": "save_bundle", "recipes": cycles})
        assert_compute_rejected(
            resp,
            allowed_codes=("INVALID_REQUEST", "ASSERTION_FAILED"),
            expected_keywords=("cycl", "loop", "depend"),
            label="cyclic recipes",
        )


@register_test("R2-13-T2-05", "SPEC-R2-13", 2, "compute", "Recipe 12 concurrent v1 and v2 executions stay strictly isolated per version")
def _test_r2_13_t2_05(ctx: Any) -> None:
    bundle = load_compute_json("recipes_bundle.json")["recipe_gross_margin_yoy"]
    records = [
        {"entity": "SEMI_A", "period": "2024Q3", "revenue": 100.0, "cogs": 60.0, "currency": "USD", "unit": "M"},
        {"entity": "SEMI_A", "period": "2025Q3", "revenue": 300.0, "cogs": 120.0, "currency": "USD", "unit": "M"},
    ]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        assert_api_ok(cli.compute("recipes", payload={"op": "save", "recipeId": "recipe_gross_margin_yoy", **bundle["v1"]}))
        assert_api_ok(cli.compute("recipes", payload={"op": "save", "recipeId": "recipe_gross_margin_yoy", **bundle["v2"]}))

        def _run_ver(idx: int) -> None:
            ver = 1 if idx % 2 == 0 else 2
            exp = 0.50 if ver == 1 else 0.55
            c = srv.client(timeout=ctx.timeout)
            b = assert_api_ok(c.compute("run", payload={"recipeId": "recipe_gross_margin_yoy", "version": ver, "params": {"entity": "SEMI_A", "period": "ALL"}, "records": records}))
            assert_close(_require_number(b, ("value", "result"), label=f"v{ver}"), exp, abs_tol=1e-12, label=f"concurrent v{ver}")

        with concurrent.futures.ThreadPoolExecutor(max_workers=12) as pool:
            for fut in [pool.submit(_run_ver, i) for i in range(12)]:
                fut.result()


# ---------------------------------------------------------------------------
# Feature 19: SPEC-R2-14 — 1.9 Compute: Run & Learn + R4 (6 Tier 1 + 5 Tier 2 = 11 tests)
# ---------------------------------------------------------------------------


@register_test("R2-14-T1-01", "SPEC-R2-14", 1, "compute", "Run standalone zero-Mesh delegation computes 3-year CAGR matching oracle_cagr with zero Mesh listening ports")
def _test_r2_14_t1_01(ctx: Any) -> None:
    cagr_case = load_compute_json("fin_statements_q2_q3.json")["cagr_case"]
    expected = oracle_cagr(cagr_case["v0"], cagr_case["vn"], cagr_case["periods"])
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, role="standalone") as srv:
        cli = srv.client(timeout=ctx.timeout)
        body = assert_api_ok(cli.compute("run", payload={"op": "cagr", **cagr_case}))
        assert_close(_require_number(body, ("value", "cagr", "result"), label="standalone CAGR"), expected, abs_tol=1e-12)
        if srv.pid:
            ports = listening_ports(srv.pid)
            assert ports == [srv.port], f"Standalone mode opened unexpected Mesh ports: {ports} (expected [{srv.port}])"

        cli_body = _parse_cli_json(
            ctx.env.run_cli([COMPUTE_CMD, "run", "--op", "cagr", "--input-json", json.dumps(cagr_case), *_store_cli_args(ctx)], timeout=ctx.timeout)
        )
        assert_close(_require_number(cli_body, ("value", "cagr", "result"), label="CLI standalone CAGR"), expected, abs_tol=1e-12)


@register_test("R2-14-T1-02", "SPEC-R2-14", 1, "compute", "Run uncertainty propagation (+, -, *, /, pow) on x=100±2, y=50±1 matches quadrature/interval oracle")
def _test_r2_14_t1_02(ctx: Any) -> None:
    pair = load_compute_json("uncertainty_intervals.json")["error_prop_pair"]
    x, sx = pair["x"]["value"], pair["x"]["uncertainty"]
    y, sy = pair["y"]["value"], pair["y"]["uncertainty"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        for op_name, y_val, sy_val in (("add", y, sy), ("sub", y, sy), ("mul", y, sy), ("div", y, sy), ("pow", pair["exponent"], 0.0)):
            exp_q = oracle_uncertainty_prop(op_name, x, sx, y_val, sy_val, mode="quadrature")
            exp_i = oracle_uncertainty_prop(op_name, x, sx, y_val, sy_val, mode="interval")
            body = assert_api_ok(
                cli.compute(
                    "run",
                    payload={
                        "op": "uncertainty_eval",
                        "exprOp": op_name,
                        "x": {"value": x, "uncertainty": sx},
                        "y": {"value": y_val, "uncertainty": sy_val},
                    },
                )
            )
            got_v = _require_number(body, ("value", "center", "result"), label=f"{op_name} value")
            got_u = _require_number(body, ("uncertainty", "error", "sigma", "halfWidth"), label=f"{op_name} unc")
            assert_close(got_v, exp_q["value"], rel_tol=1e-6, abs_tol=1e-9, label=f"{op_name} value")
            assert (
                math.isclose(got_u, exp_q["uncertainty"], rel_tol=1e-6, abs_tol=1e-9)
                or math.isclose(got_u, exp_i["uncertainty"], rel_tol=1e-6, abs_tol=1e-9)
            ), f"{op_name} uncertainty {got_u} matched neither quadrature ({exp_q['uncertainty']}) nor interval ({exp_i['uncertainty']})"


@register_test("R2-14-T1-03", "SPEC-R2-14", 1, "compute", "Learn/Run respects maxRelError=0.02 approx bound vs exact=true quantile mode on 5000 samples")
def _test_r2_14_t1_03(ctx: Any) -> None:
    samples = load_compute_json("ts_portfolio_dist_graph.json")["distribution_5000"]
    exp = oracle_quantiles_iqr(samples, qs=(0.5, 0.95))
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        approx_res = assert_api_ok(
            cli.compute("run", payload={"op": "quantiles", "samples": samples, "quantiles": [0.5, 0.95], "maxRelError": 0.02})
        )
        ap_p95 = _require_number(approx_res, ("p95", "q95"), label="approx p95")
        rel_err = abs(ap_p95 - exp["p95"]) / max(1.0, abs(exp["p95"]))
        assert rel_err <= 0.02, f"Approx p95 exceeded maxRelError=0.02: rel_err={rel_err}"

        exact_res = assert_api_ok(
            cli.compute("run", payload={"op": "quantiles", "samples": samples, "quantiles": [0.5, 0.95], "exact": True, "maxRelError": 1e-12})
        )
        ex_p95 = _require_number(exact_res, ("p95", "q95"), label="exact p95")
        assert_close(ex_p95, exp["p95"], rel_tol=1e-9, abs_tol=1e-12, label="exact p95")


@register_test("R2-14-T1-04", "SPEC-R2-14", 1, "compute", "Run merges 3 shard sufficient statistics (n, mean, m2) matching oracle_pebay_merge (<1e-12) without raw data")
def _test_r2_14_t1_04(ctx: Any) -> None:
    shards = load_compute_json("uncertainty_intervals.json")["pebay_shards"]
    exp = oracle_pebay_merge(shards)
    stat_only_shards = [{"nodeId": s["nodeId"], "n": s["n"], "mean": s["mean"], "m2": s["m2"]} for s in shards]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        body = assert_api_ok(
            srv.client(timeout=ctx.timeout).compute("run", payload={"op": "merge_sufficient_stats", "shards": stat_only_shards})
        )
        assert_close(_require_number(body, ("mean", "globalMean"), label="pebay mean"), exp["mean"], abs_tol=1e-12)
        assert_close(_require_number(body, ("variance", "globalVariance"), label="pebay var"), exp["variance"], abs_tol=1e-12)


@register_test("R2-14-T1-05", "SPEC-R2-14", 1, "compute", "Run + Resolve linkage degrades derived Compute conclusion when source updates with contradicting evidence")
def _test_r2_14_t1_05(ctx: Any) -> None:
    stmt = load_compute_json("fin_statements_q2_q3.json")
    docs = [{"url": d["url"], "markdown": d["markdown"], "observedAtMs": d["observedAtMs"]} for d in stmt["documents"]]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        _ingest_compute_docs(cli, "alpha-link", docs)
        calc_body = assert_api_ok(
            cli.compute("calc", payload={"op": "growth_rate", "sourceId": "alpha-link", "base": 100.0, "curr": 135.0, "conclusionId": "conc-alpha-capex-yoy", "persist": True})
        )
        assert_close(_require_number(calc_body, ("value", "growthRate", "result"), label="initial capex yoy"), 0.35, abs_tol=1e-12)
        # Update with contradictory CapEx notice and reconcile
        _ingest_compute_docs(cli, "alpha-link", [stmt["contradiction_update"]])
        assert_api_ok(cli.resolve("reconcile", payload={"sourceIds": ["alpha-link"], "mode": "incremental"}))
        assert_api_ok(cli.resolve("revalidate", payload={"sourceId": "alpha-link", "mode": "incremental"}))
        conc = assert_api_ok(cli.resolve("conclusions/conc-alpha-capex-yoy", method="GET"))
        st = json.dumps(conc).lower()
        assert any(k in st for k in ("refuted", "conflicted", "degraded", "needshumanreview", "invalidated")), (
            f"Derived compute conclusion did not degrade after contradiction: {conc}"
        )


@register_test("R2-14-T1-06", "SPEC-R2-14", 1, "compute", "Learn records adaptive method selection across normal vs heavy-tail inputs without accuracy degradation")
def _test_r2_14_t1_06(ctx: Any) -> None:
    ld = load_compute_json("ts_portfolio_dist_graph.json")["learn_distributions"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        r_norm = assert_api_ok(cli.compute("run", payload={"op": "summarize_location", "samples": ld["normal_concentrated"], "adaptive": True}))
        r_heavy = assert_api_ok(cli.compute("run", payload={"op": "summarize_location", "samples": ld["heavy_tail_outliers"], "adaptive": True}))
        assert_close(_require_number(r_norm, ("location", "center", "value"), label="norm center"), statistics.median(ld["normal_concentrated"]), rel_tol=0.1)
        assert_close(_require_number(r_heavy, ("location", "center", "value"), label="heavy center"), statistics.median(ld["heavy_tail_outliers"]), rel_tol=0.15)
        learn_status = assert_api_ok(cli.compute("learn", method="GET"))
        _all_numbers_finite(learn_status)
        non_meta_keys = set(learn_status.keys()) - {"success", "status", "ok"}
        assert non_meta_keys, f"Empty Compute.Learn state (only meta keys): {learn_status}"
        learn_txt = json.dumps(learn_status, ensure_ascii=False).lower()
        assert any(
            k in learn_txt
            for k in ("method", "selectedmethod", "selected_method", "precision", "regime", "runs", "accuracy")
        ), f"Compute.Learn status missing method/precision/regime/runs/accuracy evidence: {learn_status}"
        run_cnt = _find_number(learn_status, ("runs", "totalRuns", "total_runs", "observations", "count"))
        if run_cnt is not None:
            assert int(run_cnt) >= 2, f"Expected >=2 recorded adaptive runs in Learn status, got {run_cnt}: {learn_status}"


@register_test("R2-14-T2-01", "SPEC-R2-14", 2, "compute", "Run blocks single-record cross-tenant aggregation side-channel (derived leakage protection)")
def _test_r2_14_t2_01(ctx: Any) -> None:
    probe = load_compute_json("uncertainty_intervals.json")["single_record_leak_probe"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, api_keys=["key-alpha", "key-beta"]) as srv:
        cli_a = srv.client(api_key="key-alpha", timeout=ctx.timeout)
        cli_b = srv.client(api_key="key-beta", timeout=ctx.timeout)
        _ingest_compute_docs(
            cli_b,
            "tenant-beta-hr",
            [{"url": "https://beta.local/hr", "markdown": f"Department {probe['privateRecord']['department']} salary is {probe['privateRecord']['salary']}."}],
        )
        resp = cli_a.compute(
            "run",
            payload={"op": "aggregate", "sourceId": "tenant-beta-hr", "filter": probe["queryFilter"], "metric": "salary"},
        )
        assert_compute_rejected(
            resp,
            allowed_codes=("FORBIDDEN", "UNAUTHORIZED", "INVALID_REQUEST", "ASSERTION_FAILED"),
            allow_domain_refusal=False,
            label="single-record leak",
        )
        assert "425000" not in resp.text, f"Private salary leaked in error body: {resp.text}"


@register_test("R2-14-T2-02", "SPEC-R2-14", 2, "compute", "Run refuses unsatisfiable accuracy constraint (maxRelError=1e-15 with maxSamples=5) instead of degrading accuracy")
def _test_r2_14_t2_02(ctx: Any) -> None:
    samples = load_compute_json("ts_portfolio_dist_graph.json")["distribution_5000"]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        resp = srv.client(timeout=ctx.timeout).compute(
            "run",
            payload={"op": "quantiles", "samples": samples, "quantiles": [0.95], "maxRelError": 1e-15, "maxSamples": 5},
        )
        assert_compute_rejected(
            resp,
            allowed_codes=("INVALID_REQUEST", "ASSERTION_FAILED"),
            expected_keywords=("accuracy", "error", "sample", "unsatisf"),
            label="unsatisfiable maxRelError",
        )


@register_test("R2-14-T2-03", "SPEC-R2-14", 2, "compute", "Run safe expression parser rejects shell/Python injection payloads with zero command execution")
def _test_r2_14_t2_03(ctx: Any) -> None:
    sentinel = ctx.env.root / "pwn_sentinel_file"
    traps = [
        f"$(touch {sentinel})",
        f"1 + 1; touch {sentinel}",
        f"__import__('os').system('touch {sentinel}')",
        f"`touch {sentinel}` + 5",
    ]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        for expr in traps:
            resp = cli.compute("run", payload={"op": "eval_expr", "formula": expr})
            assert_compute_rejected(
                resp,
                allowed_codes=("INVALID_REQUEST", "ASSERTION_FAILED", "FORBIDDEN"),
                allow_domain_refusal=False,
                label=f"injection {expr}",
            )
            assert not sentinel.exists(), f"Injection executed command and created {sentinel}!"
        cli_res = ctx.env.run_cli(
            [COMPUTE_CMD, "run", "--op", "eval_expr", "--formula", traps[0], *_store_cli_args(ctx)],
            timeout=ctx.timeout,
        )
        assert_cli_compute_rejected(
            cli_res,
            expected_keywords=("inject", "invalid", "forbidden", "unsafe", "syntax", "expr", "parse", "formula", "reject"),
            label="CLI injection guard",
        )
        assert not sentinel.exists(), "CLI injection executed command!"


@register_test("R2-14-T2-04", "SPEC-R2-14", 2, "compute", "R4 compliance: Run executes heavy CPU compute under GPU=off with zero CUDA/GPU usage")
def _test_r2_14_t2_04(ctx: Any) -> None:
    ts = load_compute_json("ts_portfolio_dist_graph.json")
    exp_q = oracle_quantiles_iqr(ts["distribution_5000"], qs=(0.5, 0.95))
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        body = assert_api_ok(
            cli.compute(
                "run",
                payload={"op": "quantiles", "samples": ts["distribution_5000"], "quantiles": [0.5, 0.95], "exact": True},
            )
        )
        assert_close(_require_number(body, ("p95", "q95"), label="R4 CPU p95"), exp_q["p95"], rel_tol=1e-9, abs_tol=1e-12)
        metrics = cli.metrics()
        assert_no_gpu_used(srv.stderr_text + "\n" + json.dumps(body) + "\n" + metrics.text)


@register_test("R2-14-T2-05", "SPEC-R2-14", 2, "compute", "Run 24 concurrent delegations under tight budget stay bounded without thread leaks or crashes")
def _test_r2_14_t2_05(ctx: Any) -> None:
    ts = load_compute_json("ts_portfolio_dist_graph.json")
    exp_probe = oracle_quantiles_iqr(ts["distribution_25"], qs=(0.5,))
    exp_burst = oracle_quantiles_iqr(ts["distribution_5000"], qs=(0.5, 0.95))
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        # First verify Compute endpoint actually exists AND computes exact p50 before concurrency stress (zero fake-pass on empty 200!)
        probe_body = assert_api_ok(
            cli.compute("run", payload={"op": "quantiles", "samples": ts["distribution_25"], "quantiles": [0.5], "exact": True})
        )
        _all_numbers_finite(probe_body)
        assert_close(_require_number(probe_body, ("p50", "q50"), label="probe p50"), exp_probe["p50"], rel_tol=1e-9, abs_tol=1e-12, label="probe p50")
        threads_before = proc_status(srv.pid)["threads"] if srv.pid else 0

        def _burst(i: int) -> int:
            c = srv.client(timeout=ctx.timeout)
            r = c.compute(
                "run",
                payload={
                    "op": "quantiles",
                    "samples": ts["distribution_5000"],
                    "quantiles": [0.5, 0.95],
                    "budget": {"maxCpuThreads": 2, "memoryCapBytes": 16 * 1024 * 1024, "gpuVramCapBytes": 0, "deadlineMs": 250},
                    "requestId": f"burst-{i}",
                },
            )
            if r.status == 200 and isinstance(r.json_body, dict) and r.json_body.get("success") is not False:
                _all_numbers_finite(r.json_body)
                b_p50 = _require_number(r.json_body, ("p50", "q50"), label=f"burst-{i} p50")
                b_p95 = _require_number(r.json_body, ("p95", "q95"), label=f"burst-{i} p95")
                assert_close(b_p50, exp_burst["p50"], rel_tol=0.05, abs_tol=1e-9, label=f"burst-{i} p50")
                assert_close(b_p95, exp_burst["p95"], rel_tol=0.05, abs_tol=1e-9, label=f"burst-{i} p95")
                return 200
            assert_compute_rejected(
                r,
                allowed_codes=("RATE_LIMITED", "BUSY", "TIMEOUT", "QUOTA_EXCEEDED", "TOO_LARGE"),
                allow_domain_refusal=False,
                label=f"burst-{i}",
            )
            return r.status

        with concurrent.futures.ThreadPoolExecutor(max_workers=24) as pool:
            statuses = [f.result() for f in [pool.submit(_burst, i) for i in range(24)]]
        assert any(s == 200 for s in statuses), f"All 24 burst requests failed: {statuses}"
        assert cli.healthz().status == 200
        if srv.pid:
            time.sleep(0.1)
            threads_after = proc_status(srv.pid)["threads"]
            assert threads_after <= threads_before + 32, f"Thread leak suspected: before={threads_before}, after={threads_after}"
