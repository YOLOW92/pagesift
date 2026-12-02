"""Deterministic Mesh E2E fixture helpers (pure Python 3.14 stdlib)."""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

from .generator import (
    MESH_FIXTURE_BUILDERS,
    MESH_FIXTURES_DIR,
    ensure_mesh_fixtures,
    verify_mesh_fixtures,
)

__all__ = [
    "MESH_FIXTURE_BUILDERS",
    "MESH_FIXTURES_DIR",
    "ensure_mesh_fixtures",
    "mesh_fixture_bytes",
    "mesh_fixture_json",
    "mesh_fixture_path",
    "verify_mesh_fixtures",
]


def mesh_fixture_path(rel_path: str) -> Path:
    path = MESH_FIXTURES_DIR / rel_path
    if not path.is_file():
        ensure_mesh_fixtures(overwrite=False)
    if not path.is_file():
        raise FileNotFoundError(f"Mesh fixture not found: {path}")
    return path


def mesh_fixture_bytes(rel_path: str) -> bytes:
    return mesh_fixture_path(rel_path).read_bytes()


def mesh_fixture_json(rel_path: str) -> Any:
    return json.loads(mesh_fixture_path(rel_path).read_text(encoding="utf-8"))
