"""Deterministic E2E fixtures and pure-stdlib reference oracles for 1.9 Compute."""

from __future__ import annotations

import csv
import hashlib
import io
import json
from pathlib import Path
from typing import Any

from .oracles import (
    IncompatibleCurrencyError,
    NegativeBaseError,
    NonFiniteInputError,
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
    verify_compute_oracles,
)

COMPUTE_FIXTURES_DIR = Path(__file__).resolve().parent

EXPECTED_COMPUTE_SHA256: dict[str, str] = {
    "align_fx_multicurrency.json": "08384b54f384eb18fcab41b207d891c0f8b9ab75f1f49c693b3511d4dd3cf25a",
    "align_fy_march_vs_dec.json": "37c50556cba85d75ac540df7418014e4c794aecfe1b90bbb96d81fb5e08f99a4",
    "align_mirror_origin_root.json": "c3402d342dc3593686a2a5c3afa5ac1ecd4616c02c53d7bdc5d781ca02a1bc1d",
    "align_ytd_vs_qtd_and_restated.json": "28bd11d12ebf6477c7885adc08f09b7a7bee02b7f5b452b987edb618e7173c72",
    "edge_numerics_traps.json": "c33d1354a5aacf450595ab312d87b15fff8cf8f94c1d478c12e825d9cfac9e81",
    "fin_metrics.csv": "1aaa0c630d78de478e17e5ae889af9e5ee2d3f6e5e36f182085fc3b4c69f211b",
    "fin_q2_2025.md": "028a9eb7c09b5b989f39a189631d2196556edbdde5f6db1cd7bd127d8008238a",
    "fin_q3_2025.md": "4b5983c2afcae25072d48f2f6a41996efe676f0fefeb2f7826d64a3e32990238",
    "fin_report_table.html": "b000b8cf3fdf96ed9508a684efeca9620c815fd41be5aa7a1daff0a9276fe263",
    "fin_statements_q2_q3.json": "35660aecb9a6cda6e3a44c5327f869bc2c7bcc9eeb0e891717de9ca55ad0bd31",
    "graph_50_entities.json": "b2afeef0d0ffe011cc8b5b8bb4da2d3dd228f86ada19066dded35c09562ba5d9",
    "recipes_bundle.json": "784cbe587df959110473eac47aa4df0c69d21693cdc52808b25364ce4f1a44c0",
    "scenario_grids_and_lp.json": "7e4cdd65565268e80fb20ae37f971f80da3a19a085727402a1940f37881a6352",
    "ts_portfolio_dist_graph.json": "705d45f86d759e4dd0f0e0e5d812663e20cbcb93d9f34507e8069d3a2c7958d8",
    "uncertainty_intervals.json": "e2e1d7bf886107657ea533e3fb4c00b27276569aef4c5eafd789e0c369e4450e",
}


def compute_fixture_path(filename: str) -> Path:
    path = COMPUTE_FIXTURES_DIR / filename
    if not path.is_file():
        raise FileNotFoundError(f"Compute fixture not found: {path}")
    return path


def compute_fixture_text(filename: str) -> str:
    return compute_fixture_path(filename).read_text(encoding="utf-8")


def load_compute_json(filename: str) -> dict[str, Any]:
    data = json.loads(compute_fixture_text(filename))
    if not isinstance(data, dict):
        raise ValueError(f"Expected JSON object in {filename}")
    return data


def load_compute_csv(filename: str) -> list[dict[str, str]]:
    text = compute_fixture_text(filename)
    reader = csv.DictReader(io.StringIO(text))
    return list(reader)


def verify_compute_fixtures() -> dict[str, str]:
    """Verify all 15 Compute fixture files exist, match exact SHA-256 digests, and parse cleanly."""
    actual: dict[str, str] = {}
    for name, expected_sha in EXPECTED_COMPUTE_SHA256.items():
        path = compute_fixture_path(name)
        digest = hashlib.sha256(path.read_bytes()).hexdigest()
        if digest != expected_sha:
            raise AssertionError(
                f"SHA-256 mismatch for compute fixture {name}: expected {expected_sha}, got {digest}"
            )
        actual[name] = digest
        if name.endswith(".json"):
            load_compute_json(name)
        elif name.endswith(".csv"):
            rows = load_compute_csv(name)
            assert len(rows) >= 12, f"Expected >=12 rows in {name}, got {len(rows)}"
        elif name.endswith(".html"):
            html = compute_fixture_text(name)
            assert "<table" in html and "SEMI_B" in html
        elif name.endswith(".md"):
            md = compute_fixture_text(name)
            assert "CompanyAlpha" in md

    g50 = load_compute_json("graph_50_entities.json")
    assert len(g50["entities"]) == 50
    ts = load_compute_json("ts_portfolio_dist_graph.json")
    assert len(ts["time_series_12"]["values"]) == 12
    assert len(ts["distribution_25"]) == 25
    assert len(ts["distribution_5000"]) == 5000
    assert len(ts["supply_graph"]["nodes"]) == 5 and len(ts["supply_graph"]["edges"]) == 6
    mirror = load_compute_json("align_mirror_origin_root.json")
    assert len(mirror["claims"]) == 6 and mirror["expected_n_eff"] == 2
    return actual


__all__ = [
    "COMPUTE_FIXTURES_DIR",
    "EXPECTED_COMPUTE_SHA256",
    "IncompatibleCurrencyError",
    "NegativeBaseError",
    "NonFiniteInputError",
    "compute_fixture_path",
    "compute_fixture_text",
    "load_compute_csv",
    "load_compute_json",
    "oracle_50_entity_graph",
    "oracle_cagr",
    "oracle_fx_unit_sum",
    "oracle_graph_metrics",
    "oracle_growth_rate",
    "oracle_lp_2d_exact",
    "oracle_ols_diagnostics",
    "oracle_pebay_merge",
    "oracle_portfolio",
    "oracle_quantiles_iqr",
    "oracle_rolling_ts",
    "oracle_sensitivity_grid",
    "oracle_uncertainty_prop",
    "oracle_ytd_to_qtd",
    "verify_compute_fixtures",
    "verify_compute_oracles",
]
