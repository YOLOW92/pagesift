"""Test registry, structured TestResult, and deterministic black-box oracles."""

from __future__ import annotations

import json
import math
import re
from dataclasses import dataclass
from typing import Any, Callable, Literal

from .contracts import ERROR_CODES, EXCLUDED_DOMAINS, normalize_spec_id
from .env import CliResult

TestStatus = Literal["PASS", "FAIL", "SKIP"]


class SkipTest(Exception):
    """Raised only when a test explicitly requires optional live infrastructure (--infra-live)."""


@dataclass(frozen=True)
class TestResult:
    test_id: str
    spec_id: str
    tier: int
    feature: str
    status: TestStatus
    duration_ms: float
    detail: str = ""

    def to_dict(self) -> dict[str, Any]:
        return {
            "test_id": self.test_id,
            "spec_id": self.spec_id,
            "normalized_spec_id": normalize_spec_id(self.spec_id),
            "tier": self.tier,
            "feature": self.feature,
            "status": self.status,
            "duration_ms": round(self.duration_ms, 2),
            "detail": self.detail,
        }


@dataclass(frozen=True)
class TestCase:
    test_id: str
    spec_id: str
    tier: int
    feature: str
    description: str
    fn: Callable[[Any], None]


@dataclass(frozen=True)
class SelfTestCase:
    name: str
    description: str
    fn: Callable[[Any], None]


TEST_REGISTRY: list[TestCase] = []
SELF_TEST_REGISTRY: list[SelfTestCase] = []


def register_test(
    test_id: str,
    spec_id: str,
    tier: int,
    feature: str,
    description: str = "",
) -> Callable[[Callable[[Any], None]], Callable[[Any], None]]:
    """Decorator registering an E2E test case in TEST_REGISTRY."""

    def decorator(fn: Callable[[Any], None]) -> Callable[[Any], None]:
        for existing in TEST_REGISTRY:
            if existing.test_id == test_id:
                raise ValueError(f"Duplicate test_id registered: {test_id}")
        TEST_REGISTRY.append(
            TestCase(
                test_id=test_id,
                spec_id=spec_id,
                tier=int(tier),
                feature=feature,
                description=description,
                fn=fn,
            )
        )
        return fn

    return decorator


def register_self_test(
    name: str,
    description: str = "",
) -> Callable[[Callable[[Any], None]], Callable[[Any], None]]:
    """Decorator registering a harness/suite self-test in SELF_TEST_REGISTRY."""

    def decorator(fn: Callable[[Any], None]) -> Callable[[Any], None]:
        for existing in SELF_TEST_REGISTRY:
            if existing.name == name:
                raise ValueError(f"Duplicate self-test registered: {name}")
        SELF_TEST_REGISTRY.append(
            SelfTestCase(name=name, description=description, fn=fn)
        )
        return fn

    return decorator


def assert_api_ok(resp: Any, *, expected_status: int = 200) -> dict[str, Any]:
    """Assert HTTP response succeeded with JSON object and success != False."""
    if resp.status != expected_status:
        raise AssertionError(
            f"Expected HTTP {expected_status}, got {resp.status}; body={resp.text[:500]}"
        )
    if not isinstance(resp.json_body, dict):
        raise AssertionError(
            f"Expected JSON object body, got {type(resp.json_body).__name__}: {resp.text[:500]}"
        )
    if resp.json_body.get("success") is False:
        raise AssertionError(
            f"API returned success=false despite HTTP {resp.status}: {resp.json_body}"
        )
    return resp.json_body


def assert_api_error(
    resp: Any,
    expected_code: str,
    expected_status: int | None = None,
) -> dict[str, Any]:
    """Assert HTTP response follows uniform PageSift error envelope."""
    status_want = expected_status if expected_status is not None else ERROR_CODES.get(expected_code)
    if status_want is not None and resp.status != status_want:
        raise AssertionError(
            f"Expected HTTP {status_want} for {expected_code}, got {resp.status}; body={resp.text[:500]}"
        )
    if not isinstance(resp.json_body, dict):
        raise AssertionError(
            f"Expected JSON error body, got {resp.status} non-JSON: {resp.text[:500]}"
        )
    if resp.json_body.get("success") is not False:
        raise AssertionError(f"Expected success=false in error response: {resp.json_body}")
    actual_code = resp.json_body.get("code")
    if actual_code != expected_code:
        raise AssertionError(
            f"Expected error code {expected_code!r}, got {actual_code!r}; body={resp.json_body}"
        )
    if not isinstance(resp.json_body.get("error"), str) or not resp.json_body.get("error"):
        raise AssertionError(f"Expected non-empty 'error' string in response: {resp.json_body}")
    return resp.json_body


def assert_cli_exit(res: CliResult, expected_code: int = 0) -> CliResult:
    """Assert CLI process exited with expected_code."""
    if res.returncode != expected_code:
        raise AssertionError(
            f"Expected CLI exit code {expected_code}, got {res.returncode}\n"
            f"stdout={res.stdout[:800]}\nstderr={res.stderr[:800]}"
        )
    return res


def assert_json_has(obj: Any, *dot_paths: str) -> None:
    """Assert every dot-separated path exists (supports dict keys and integer list indices)."""
    for path in dot_paths:
        cur = obj
        parts = path.split(".")
        for part in parts:
            if isinstance(cur, dict):
                if part not in cur:
                    raise AssertionError(f"Missing JSON path '{path}' (failed at '{part}') in {obj!r}")
                cur = cur[part]
            elif isinstance(cur, list) and part.isdigit():
                idx = int(part)
                if idx >= len(cur):
                    raise AssertionError(f"List index {idx} out of range for path '{path}' (len={len(cur)})")
                cur = cur[idx]
            else:
                raise AssertionError(
                    f"Cannot traverse '{part}' in path '{path}' on {type(cur).__name__}"
                )


def assert_close(
    actual: float,
    expected: float,
    *,
    rel_tol: float = 1e-9,
    abs_tol: float = 1e-12,
    label: str = "value",
) -> None:
    """Assert two finite floats are close within relative/absolute tolerance."""
    if math.isnan(actual) or math.isinf(actual):
        raise AssertionError(f"{label}: actual is non-finite ({actual})")
    if not math.isclose(actual, expected, rel_tol=rel_tol, abs_tol=abs_tol):
        raise AssertionError(
            f"{label}: expected {expected} (±rel={rel_tol}, abs={abs_tol}), got {actual}"
        )


_CUDA_ACTIVE_RE = re.compile(r"\bcuda:\d+\b", re.IGNORECASE)


def assert_no_gpu_used(output_text: str) -> None:
    """Assert R4 compliance: output must not report active CUDA device usage."""
    if _CUDA_ACTIVE_RE.search(output_text):
        raise AssertionError(f"Detected active CUDA device marker in output: {output_text[:500]}")
    lowered = output_text.lower()
    if "gpu: active" in lowered or "using cuda" in lowered or "enabled cuda" in lowered:
        raise AssertionError(f"Detected active GPU usage in output: {output_text[:500]}")


def assert_no_excluded_leak(payload: Any, domain_key: str) -> None:
    """Assert EX-01..05 exclusion boundaries are respected in outputs/schemas/docs."""
    terms = EXCLUDED_DOMAINS.get(domain_key)
    if terms is None:
        raise KeyError(f"Unknown exclusion domain key: {domain_key!r}")
    if isinstance(payload, (dict, list)):
        text = json.dumps(payload, ensure_ascii=False).lower()
    else:
        text = str(payload).lower()
    for term in terms:
        t = term.lower()
        # Use word-boundary match for short tokens like 'forge' so substrings like 'forged' don't false-positive.
        if t.replace("_", "").isalnum():
            if re.search(rf"\b{re.escape(t)}\b", text):
                raise AssertionError(
                    f"Exclusion violation ({domain_key}): forbidden token {term!r} found in payload"
                )
        else:
            if t in text:
                raise AssertionError(
                    f"Exclusion violation ({domain_key}): forbidden marker {term!r} found in payload"
                )
