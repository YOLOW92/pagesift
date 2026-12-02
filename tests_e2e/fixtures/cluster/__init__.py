"""Self-contained deterministic cluster & deployment E2E fixtures package."""

from __future__ import annotations

import importlib
import json
from pathlib import Path
from typing import Any

CLUSTER_FIXTURES_DIR = Path(__file__).resolve().parent

__all__ = [
    "CLUSTER_FIXTURES_DIR",
    "cluster_fixture_path",
    "ensure_cluster_fixtures",
    "load_cluster_json",
    "verify_cluster_fixtures",
]


def _gen_module() -> Any:
    return importlib.import_module("tests_e2e.fixtures.cluster.generator")


def ensure_cluster_fixtures(*, overwrite: bool = True) -> list[Path]:
    return _gen_module().ensure_cluster_fixtures(overwrite=overwrite)


def verify_cluster_fixtures() -> None:
    _gen_module().verify_cluster_fixtures()


def cluster_fixture_path(name: str) -> Path:
    """Return Path to a named cluster JSON fixture (rejecting path traversal)."""
    if not name or "/" in name or "\\" in name or ".." in name:
        raise ValueError(f"Invalid cluster fixture name: {name!r}")
    fname = name if name.endswith(".json") else f"{name}.json"
    path = CLUSTER_FIXTURES_DIR / fname
    if not path.is_file():
        ensure_cluster_fixtures(overwrite=False)
    if not path.is_file():
        raise FileNotFoundError(f"Cluster fixture not found: {path}")
    return path


def load_cluster_json(name: str) -> Any:
    """Load and parse a deterministic JSON fixture from tests_e2e/fixtures/cluster/."""
    path = cluster_fixture_path(name)
    return json.loads(path.read_text(encoding="utf-8"))
