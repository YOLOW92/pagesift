"""Deterministic E2E fixture helpers (pure Python 3.14 stdlib)."""

from __future__ import annotations

from pathlib import Path

from .generator import (
    DOCS_DIR,
    FIXTURES_DIR,
    HTML_DIR,
    STATIC_FIXTURE_BUILDERS,
    build_simd_boundary_samples,
    build_single_line_large_html,
    ensure_static_fixtures,
    make_base64_cases,
    make_valid_png_1x1,
    verify_static_fixtures,
)

__all__ = [
    "DOCS_DIR",
    "FIXTURES_DIR",
    "HTML_DIR",
    "STATIC_FIXTURE_BUILDERS",
    "build_simd_boundary_samples",
    "build_single_line_large_html",
    "ensure_static_fixtures",
    "fixture_bytes",
    "fixture_path",
    "fixture_text",
    "make_base64_cases",
    "make_valid_png_1x1",
    "verify_static_fixtures",
]


def fixture_path(rel_path: str) -> Path:
    path = FIXTURES_DIR / rel_path
    if not path.is_file():
        ensure_static_fixtures(overwrite=False)
    if not path.is_file():
        raise FileNotFoundError(f"Fixture not found: {path}")
    return path


def fixture_bytes(rel_path: str) -> bytes:
    return fixture_path(rel_path).read_bytes()


def fixture_text(rel_path: str) -> str:
    return fixture_path(rel_path).read_text(encoding="utf-8")
