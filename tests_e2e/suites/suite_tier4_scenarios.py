"""Milestone E5-M4 opaque-box E2E suite: Tier 4 real-world scenarios (T4-01..T4-20 + self-test)."""

from __future__ import annotations

import base64
import concurrent.futures
import csv
import hashlib
import io
import json
import math
import os
import re
import signal
import subprocess
import sys
import threading
import time
import tomllib
import zipfile
from decimal import Decimal
from pathlib import Path
from typing import Any

from fixtures import (
    fixture_bytes,
    fixture_path,
    fixture_text,
    make_valid_png_1x1,
)
from harness.api_client import ApiClient, HttpResponse, ServeProcess
from harness.assertions import (
    assert_api_error,
    assert_api_ok,
    assert_cli_exit,
    assert_close,
    assert_json_has,
    assert_no_excluded_leak,
    assert_no_gpu_used,
    register_self_test,
    register_test,
)
from harness.cluster_harness import (
    LocalCluster,
    compose_config_valid,
    docker_available,
    docker_swarm_active,
    listening_ports,
)
from harness.contracts import CLI_SUBCOMMANDS_1_8, HTTP_ROUTES_1_8, TASK_STATES_2_0
from harness.env import (
    REPO_ROOT,
    locate_binary,
    proc_status,
    r4_env,
    reserve_tcp_port,
)
from harness.mock_cdp import MockCdpServer
from harness.mock_llm import MockLlmServer
from harness.mock_origin import MockOriginServer, RouteResponse
from probes import ProbeResponse, run_node_probe


# ---------------------------------------------------------------------------
# Dynamic Scenario Fixture Builders (Self-Contained, Zero Cluster Fixture Deps)
# ---------------------------------------------------------------------------

def _pdf_escape(text: str) -> str:
    return text.replace("\\", "\\\\").replace("(", "\\(").replace(")", "\\)")


def _make_custom_pdf(pages_lines: list[list[str]]) -> bytes:
    """Build a valid multi-page PDF 1.4 document with exact byte-offset xref."""
    if not pages_lines:
        pages_lines = [["Empty Document"]]

    # Objects: 1=Catalog, 2=Pages, 3=Font, then per-page (Page, Contents) pairs
    num_pages = len(pages_lines)
    page_obj_ids = [4 + i * 2 for i in range(num_pages)]
    kids_str = " ".join(f"{pid} 0 R" for pid in page_obj_ids)

    objects: list[bytes] = [
        b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n",
        f"2 0 obj\n<< /Type /Pages /Kids [{kids_str}] /Count {num_pages} >>\nendobj\n".encode("ascii"),
        b"3 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n",
    ]

    for idx, lines in enumerate(pages_lines):
        pid = 4 + idx * 2
        cid = pid + 1
        stream_parts = ["BT", "/F1 11 Tf", "72 740 Td"]
        for li, line in enumerate(lines):
            if li > 0:
                stream_parts.append("0 -16 Td")
            stream_parts.append(f"({_pdf_escape(line)}) Tj")
        stream_parts.append("ET")
        stream_bytes = "\n".join(stream_parts).encode("latin-1", "replace")
        objects.append(
            (
                f"{pid} 0 obj\n"
                f"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] "
                f"/Resources << /Font << /F1 3 0 R >> >> /Contents {cid} 0 R >>\n"
                f"endobj\n"
            ).encode("ascii")
        )
        objects.append(
            f"{cid} 0 obj\n<< /Length {len(stream_bytes)} >>\nstream\n".encode("ascii")
            + stream_bytes
            + b"\nendstream\nendobj\n"
        )

    buf = bytearray(b"%PDF-1.4\n")
    offsets: list[int] = []
    for obj in objects:
        offsets.append(len(buf))
        buf.extend(obj)

    xref_off = len(buf)
    buf.extend(f"xref\n0 {len(objects) + 1}\n".encode("ascii"))
    buf.extend(b"0000000000 65535 f \n")
    for off in offsets:
        buf.extend(f"{off:010d} 00000 n \n".encode("ascii"))
    buf.extend(
        (
            f"trailer\n<< /Size {len(objects) + 1} /Root 1 0 R >>\n"
            f"startxref\n{xref_off}\n%%EOF\n"
        ).encode("ascii")
    )
    return bytes(buf)


def _make_custom_docx(heading: str, paragraphs: list[str], table_rows: list[tuple[str, str]] | None = None) -> bytes:
    """Build a deterministic minimal valid DOCX archive in memory."""
    content_types = (
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
        '<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">'
        '<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>'
        '<Default Extension="xml" ContentType="application/xml"/>'
        '<Override PartName="/word/document.xml" '
        'ContentType="application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"/>'
        "</Types>"
    )
    root_rels = (
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
        '<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">'
        '<Relationship Id="rId1" '
        'Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" '
        'Target="word/document.xml"/>'
        "</Relationships>"
    )

    def esc_xml(s: str) -> str:
        return s.replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")

    body_parts = [
        f'<w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>{esc_xml(heading)}</w:t></w:r></w:p>'
    ]
    for p in paragraphs:
        body_parts.append(f"<w:p><w:r><w:t>{esc_xml(p)}</w:t></w:r></w:p>")
    if table_rows:
        rows_xml = "".join(
            "<w:tr>"
            f"<w:tc><w:p><w:r><w:t>{esc_xml(k)}</w:t></w:r></w:p></w:tc>"
            f"<w:tc><w:p><w:r><w:t>{esc_xml(v)}</w:t></w:r></w:p></w:tc>"
            "</w:tr>"
            for k, v in table_rows
        )
        body_parts.append(f"<w:tbl>{rows_xml}</w:tbl>")

    doc_xml = (
        '<?xml version="1.0" encoding="UTF-8" standalone="yes"?>'
        '<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">'
        f"<w:body>{''.join(body_parts)}<w:sectPr/></w:body></w:document>"
    )

    out = io.BytesIO()
    with zipfile.ZipFile(out, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        for name, data in (
            ("[Content_Types].xml", content_types),
            ("_rels/.rels", root_rels),
            ("word/document.xml", doc_xml),
        ):
            info = zipfile.ZipInfo(filename=name, date_time=(2026, 1, 1, 0, 0, 0))
            info.compress_type = zipfile.ZIP_DEFLATED
            zf.writestr(info, data.encode("utf-8"))
    return out.getvalue()


def _build_semi_financial_corpus() -> dict[str, Any]:
    """Generate 5 semiconductor firms across Q1-Q3 2025/2026 with mixed USD/CNY & YTD/standalone."""
    fx_cny_per_usd = Decimal("7.20")
    raw_specs = [
        # (company, currency, basis, q_2025_native [Q1, Q2, Q3], q_2026_native [Q1, Q2, Q3], format_kind)
        ("SemiAlpha", "USD", "standalone", [Decimal("100.0"), Decimal("110.0"), Decimal("120.0")], [Decimal("130.0"), Decimal("143.0"), Decimal("174.0")], "pdf"),
        ("SemiBeta", "CNY", "ytd", [Decimal("720.0"), Decimal("1440.0"), Decimal("2160.0")], [Decimal("864.0"), Decimal("1800.0"), Decimal("2808.0")], "pdf"),
        ("SemiGamma", "USD", "standalone", [Decimal("80.0"), Decimal("90.0"), Decimal("100.0")], [Decimal("88.0"), Decimal("99.0"), Decimal("115.0")], "html"),
        ("SemiDelta", "CNY", "standalone", [Decimal("500.0"), Decimal("550.0"), Decimal("600.0")], [Decimal("550.0"), Decimal("605.0"), Decimal("660.0")], "html"),
        ("SemiEpsilon", "USD", "ytd", [Decimal("200.0"), Decimal("420.0"), Decimal("650.0")], [Decimal("210.0"), Decimal("441.0"), Decimal("689.0")], "pdf"),
    ]

    filings: list[dict[str, Any]] = []
    oracle: dict[str, dict[str, Any]] = {}

    for name, ccy, basis, y25, y26, fmt in raw_specs:
        # Convert YTD to standalone Q1/Q2/Q3, then normalize to USD
        if basis == "ytd":
            q25 = [y25[0], y25[1] - y25[0], y25[2] - y25[1]]
            q26 = [y26[0], y26[1] - y26[0], y26[2] - y26[1]]
        else:
            q25 = list(y25)
            q26 = list(y26)

        div = fx_cny_per_usd if ccy == "CNY" else Decimal("1")
        q25_usd = [v / div for v in q25]
        q26_usd = [v / div for v in q26]
        q3_yoy = (q26_usd[2] - q25_usd[2]) / q25_usd[2]

        oracle[name] = {
            "currency": ccy,
            "basis": basis,
            "q25_usd": [float(x) for x in q25_usd],
            "q26_usd": [float(x) for x in q26_usd],
            "q3_yoy_growth": float(q3_yoy),
        }

        if fmt == "pdf":
            page1 = [
                f"{name} 2026 Q3 Financial Filing",
                f"Reporting Currency: {ccy} (Millions) | Basis: {basis.upper()}",
                f"2025 Q1={y25[0]} {ccy}, Q2={y25[1]} {ccy}, Q3={y25[2]} {ccy}",
                f"2026 Q1={y26[0]} {ccy}, Q2={y26[1]} {ccy}, Q3={y26[2]} {ccy}",
            ]
            page2 = [
                f"{name} Segment Appendix",
                f"FX Reference: 1 USD = {fx_cny_per_usd} CNY",
            ]
            payload = _make_custom_pdf([page1, page2])
            filings.append({"company": name, "format": "pdf", "filename": f"{name.lower()}_q3.pdf", "bytes": payload})
        else:
            html = (
                f"<!DOCTYPE html><html><head><title>{name} Q3 Filing</title></head><body><main>"
                f"<h1>{name} 2026 Q3 Financial Filing</h1>"
                f"<p>Reporting Currency: {ccy} (Millions), Basis: {basis.upper()}.</p>"
                f"<table><caption>Quarterly Revenue ({ccy}, {basis.upper()})</caption>"
                "<thead><tr><th>Period</th><th>2025</th><th>2026</th></tr></thead><tbody>"
                f"<tr><td>Q1</td><td>{y25[0]}</td><td>{y26[0]}</td></tr>"
                f"<tr><td>Q2</td><td>{y25[1]}</td><td>{y26[1]}</td></tr>"
                f"<tr><td>Q3</td><td>{y25[2]}</td><td>{y26[2]}</td></tr>"
                "</tbody></table></main></body></html>"
            ).encode("utf-8")
            filings.append({"company": name, "format": "html", "filename": f"{name.lower()}_q3.html", "bytes": html})

    ranking = sorted(oracle.keys(), key=lambda k: oracle[k]["q3_yoy_growth"], reverse=True)
    return {
        "fx_rate_cny_per_usd": float(fx_cny_per_usd),
        "filings": filings,
        "oracle": oracle,
        "q3_yoy_ranking": ranking,
    }


def _build_multilingual_mirror_corpus(origin_base: str) -> dict[str, Any]:
    """Generate 1 official recall + 6 multilingual mirrors sharing originRoot + 1 erratum."""
    origin_url = f"{origin_base}/official/recall-2026-09"
    erratum_url = f"{origin_base}/official/recall-2026-09-erratum"
    origin_root = "official-safety.example"

    official_html = (
        "<!DOCTYPE html><html lang='en'><head><title>Official Safety Recall #2026-09</title>"
        f"<link rel='canonical' href='{origin_url}'></head><body><article>"
        "<h1>Mandatory Safety Recall Notice #2026-09</h1>"
        "<p>Model X-900 power adapters manufactured in Jan-Mar 2026 are subject to mandatory recall.</p>"
        "</article></body></html>"
    )
    erratum_html = (
        "<!DOCTYPE html><html lang='en'><head><title>Official Recall #2026-09 Erratum</title></head><body><article>"
        "<h1>Erratum to Safety Recall #2026-09</h1>"
        "<p>Exception clause: Model X-900 Rev-C units with serial prefix RC-2026 are EXEMPT from recall.</p>"
        "</article></body></html>"
    )

    mirrors: list[dict[str, Any]] = [
        {"lang": "en", "path": "/mirror/en/wire-1", "title": "Wire EN 1", "text": "Syndicated wire: Model X-900 power adapters recalled under Notice #2026-09."},
        {"lang": "en", "path": "/mirror/en/wire-2", "title": "Wire EN 2", "text": "Syndicated reprint: Mandatory recall issued for Model X-900 adapters."},
        {"lang": "zh", "path": "/mirror/zh/news-1", "title": "科技快讯", "text": "转发公告：X-900 电源适配器发布强制召回通知（编号 2026-09）。"},
        {"lang": "zh", "path": "/mirror/zh/news-2", "title": "财经转载", "text": "媒体转载：2026年1-3月生产的 X-900 电源适配器需强制召回。"},
        {"lang": "ja", "path": "/mirror/ja/press-1", "title": "速報ミラー", "text": "転載記事：X-900 電源アダプターの自主・強制リコール公告（#2026-09）。"},
        {"lang": "ja", "path": "/mirror/ja/press-2", "title": "業界ニュース", "text": "引用報道：Model X-900 電源アダプター（2026年製）がリコール対象。"},
    ]
    for m in mirrors:
        m["html"] = (
            f"<!DOCTYPE html><html lang='{m['lang']}'><head><title>{m['title']}</title>"
            f"<link rel='canonical' href='{origin_url}'></head><body><article>"
            f"<h1>{m['title']}</h1><p>{m['text']}</p>"
            f"<p>Source originRoot: <a href='{origin_url}'>{origin_root}</a></p>"
            "</article></body></html>"
        )

    return {
        "origin_root": origin_root,
        "origin_url": origin_url,
        "erratum_url": erratum_url,
        "official_html": official_html,
        "erratum_html": erratum_html,
        "mirrors": mirrors,
    }


def _build_legal_clause_versions() -> tuple[str, str]:
    """Build Regulation v1 and v2 HTML with article insertion, clause split (4 -> 4a/4b), and E1 revocation."""
    v1 = (
        "<!DOCTYPE html><html><head><title>AI Compute Compliance Act v1</title></head><body><main>"
        "<h1>AI Compute Compliance Act (v1)</h1>"
        "<section id='art-1'><h2>Article 1: Scope</h2><p>Applies to operators exceeding 10 MW capacity.</p></section>"
        "<section id='art-2'><h2>Article 2: Reporting</h2><p>Operators must submit quarterly energy logs.</p></section>"
        "<section id='art-3'><h2>Article 3: Metering</h2><p>Sub-metering accuracy must remain within 2%.</p></section>"
        "<section id='art-4'><h2>Article 4: Cooling & Water</h2><p>Closed-loop cooling is mandatory and waste heat reuse threshold is 30%.</p></section>"
        "<section id='art-5'><h2>Article 5: Penalties</h2><p>Non-compliance incurs administrative review.</p></section>"
        "<section id='ex-e1'><h2>Exemption E1</h2><p>Facilities using 100% off-peak hydro power are exempt from Article 4 reporting.</p></section>"
        "</main></body></html>"
    )
    v2 = (
        "<!DOCTYPE html><html><head><title>AI Compute Compliance Act v2</title></head><body><main>"
        "<h1>AI Compute Compliance Act (v2)</h1>"
        "<section id='art-1'><h2>Article 1: Scope</h2><p>Applies to operators exceeding 10 MW capacity.</p></section>"
        "<section id='art-2'><h2>Article 2: Reporting</h2><p>Operators must submit quarterly energy logs.</p></section>"
        "<section id='art-2a'><h2>Article 2A: Grid Curtailment</h2><p>Operators must support 15-minute peak curtailment signals.</p></section>"
        "<section id='art-3'><h2>Article 3: Metering</h2><p>Sub-metering accuracy must remain within 2%.</p></section>"
        "<section id='art-4a'><h2>Article 4a: Cooling</h2><p>Closed-loop cooling is mandatory for all racks.</p></section>"
        "<section id='art-4b'><h2>Article 4b: Waste Heat</h2><p>Waste heat reuse threshold is 30% for urban zones.</p></section>"
        "<section id='art-5'><h2>Article 5: Penalties</h2><p>Non-compliance incurs administrative review.</p></section>"
        "<section id='ex-e1-revoked'><h2>Exemption E1 Status</h2><p>Exemption E1 is REVOKED effective immediately; all hydro facilities must comply with Article 4a and 4b.</p></section>"
        "</main></body></html>"
    )
    return v1, v2


def _build_observational_vs_rct_datasets() -> dict[str, Any]:
    """Build observational correlation vs RCT datasets with ±sigma uncertainty & analytical oracle."""
    obs_measurements = [(10.0, 0.4), (10.4, 0.3), (9.6, 0.5), (10.2, 0.4)]
    rct_treatment = [(12.5, 0.3), (12.7, 0.4), (12.3, 0.3), (12.5, 0.2)]
    rct_control = [(10.0, 0.2), (10.1, 0.3), (9.9, 0.2), (10.0, 0.3)]

    def mean_and_err(samples: list[tuple[float, float]]) -> tuple[float, float]:
        n = len(samples)
        mean = sum(x for x, _ in samples) / n
        sigma = math.sqrt(sum(s * s for _, s in samples)) / n
        return mean, sigma

    obs_mean, obs_err = mean_and_err(obs_measurements)
    trt_mean, trt_err = mean_and_err(rct_treatment)
    ctl_mean, ctl_err = mean_and_err(rct_control)
    ate = trt_mean - ctl_mean
    ate_err = math.sqrt(trt_err * trt_err + ctl_err * ctl_err)

    return {
        "observational": {
            "samples": obs_measurements,
            "expected_mean": obs_mean,
            "expected_sigma": obs_err,
            "text": (
                "Observational survey: higher server density correlates with higher cooling efficiency "
                "(mean=10.05 ± 0.20, no randomization or control group)."
            ),
            "causal_claim": "Higher server density causes higher cooling efficiency",
        },
        "rct": {
            "treatment": rct_treatment,
            "control": rct_control,
            "expected_ate": ate,
            "expected_ate_sigma": ate_err,
            "text": (
                "Randomized Controlled Trial (RCT, n=800, double-blind random assignment): "
                "liquid-cooled rack treatment group achieved 12.50 vs control group 10.00 (ATE=+2.50 ± 0.20, p<0.001)."
            ),
            "causal_claim": "Liquid-cooled rack treatment causes improved thermal efficiency",
        },
    }


def _build_rag_corpus_100() -> list[dict[str, Any]]:
    """Generate 100 deterministic multi-format RAG documents (HTML + PDF + DOCX)."""
    docs: list[dict[str, Any]] = []
    for i in range(100):
        topic = ("inference", "storage", "networking", "scheduler")[i % 4]
        if i % 10 == 0:
            fmt = "pdf"
            raw = _make_custom_pdf([[f"RAG Spec {i:03d}", f"Topic: {topic}", f"Latency SLA target is {10 + (i % 7)} ms."]])
            text_md = f"# RAG Spec {i:03d}\n\nTopic: {topic}. Latency SLA target is {10 + (i % 7)} ms."
        elif i % 10 == 5:
            fmt = "docx"
            raw = _make_custom_docx(f"RAG Docx {i:03d}", [f"Module {topic} shard {i} throughput baseline is {100 + i} ops/s."])
            text_md = f"# RAG Docx {i:03d}\n\nModule {topic} shard {i} throughput baseline is {100 + i} ops/s."
        else:
            fmt = "html"
            html_str = (
                f"<html><head><title>RAG Note {i:03d}</title></head><body><article>"
                f"<h1>RAG Note {i:03d}</h1><p>Domain {topic} record {i}: token index budget is {256 + i}.</p>"
                "</article></body></html>"
            )
            raw = html_str.encode("utf-8")
            text_md = f"# RAG Note {i:03d}\n\nDomain {topic} record {i}: token index budget is {256 + i}."
        docs.append(
            {
                "id": f"rag-{i:03d}",
                "url": f"https://rag.local/docs/{i:03d}",
                "format": fmt,
                "raw": raw,
                "markdown": text_md,
            }
        )
    return docs


# ---------------------------------------------------------------------------
# Local Helpers
# ---------------------------------------------------------------------------

def _assert_probe_ok(resp: ProbeResponse, *, label: str = "probe") -> Any:
    if not resp.ok or resp.returncode != 0:
        raise AssertionError(
            f"{label} ({resp.binding}) failed: rc={resp.returncode}, "
            f"code={resp.error_code}, type={resp.error_type}, msg={resp.error_message}"
        )
    return resp.result


def _extract_conclusion_state(obj: Any) -> str:
    if isinstance(obj, dict):
        outcome = obj.get("outcome")
        if isinstance(outcome, dict):
            if isinstance(outcome.get("state"), str):
                return outcome["state"]
            claims = outcome.get("claims")
            if isinstance(claims, list) and claims and isinstance(claims[0], dict):
                if isinstance(claims[0].get("state"), str):
                    return claims[0]["state"]
        conclusion = obj.get("conclusion")
        if isinstance(conclusion, dict) and isinstance(conclusion.get("state"), str):
            return conclusion["state"]
        if isinstance(obj.get("state"), str):
            return obj["state"]
        for v in obj.values():
            if isinstance(v, (dict, list)):
                found = _extract_conclusion_state(v)
                if found:
                    return found
    elif isinstance(obj, list):
        for item in obj:
            found = _extract_conclusion_state(item)
            if found:
                return found
    return ""


def _find_number(obj: Any, keys: set[str]) -> float | None:
    if isinstance(obj, dict):
        for k, v in obj.items():
            if k in keys and isinstance(v, (int, float)) and not isinstance(v, bool):
                return float(v)
            sub = _find_number(v, keys)
            if sub is not None:
                return sub
    elif isinstance(obj, list):
        for item in obj:
            sub = _find_number(item, keys)
            if sub is not None:
                return sub
    return None


def _r4_masked_path_env(root_dir: Path, extra: dict[str, str] | None = None) -> dict[str, str]:
    """Create r4_env with a stub `nvidia-smi` prepended to PATH so local GPU is masked without losing /usr/bin."""
    masked_bin = root_dir / "masked_bin"
    masked_bin.mkdir(parents=True, exist_ok=True)
    stub = masked_bin / "nvidia-smi"
    stub.write_text("#!/bin/sh\nexit 1\n", encoding="utf-8")
    stub.chmod(0o755)
    env = r4_env(extra=extra)
    env["PATH"] = f"{masked_bin}{os.pathsep}{env.get('PATH', '')}"
    return env


# ---------------------------------------------------------------------------
# Suite Self-Test (--self-test)
# ---------------------------------------------------------------------------

@register_self_test("tier4_fixture_builders", "Verify deterministic Tier 4 dynamic scenario data builders")
def _selftest_tier4_builders(ctx: Any) -> None:
    # 1. Financial corpus builder + Decimal oracle
    fin = _build_semi_financial_corpus()
    assert len(fin["filings"]) == 5
    for f in fin["filings"]:
        if f["format"] == "pdf":
            assert f["bytes"].startswith(b"%PDF-1.4\n") and b"xref\n" in f["bytes"] and b"%%EOF" in f["bytes"]
        else:
            assert b"Quarterly Revenue" in f["bytes"]
    assert_close(fin["oracle"]["SemiAlpha"]["q3_yoy_growth"], 0.45, rel_tol=1e-9)
    assert_close(fin["oracle"]["SemiBeta"]["q3_yoy_growth"], 0.40, rel_tol=1e-9)
    assert fin["q3_yoy_ranking"][0] == "SemiAlpha"

    # 2. Multilingual mirror builder
    mir = _build_multilingual_mirror_corpus("http://127.0.0.1:9999")
    assert len(mir["mirrors"]) == 6
    assert {m["lang"] for m in mir["mirrors"]} == {"en", "zh", "ja"}
    assert all(mir["origin_root"] in m["html"] for m in mir["mirrors"])

    # 3. Legal clause versions
    v1, v2 = _build_legal_clause_versions()
    assert "Exemption E1" in v1 and "REVOKED" in v2 and "art-4a" in v2 and "art-4b" in v2

    # 4. Observational vs RCT uncertainty oracle
    sci = _build_observational_vs_rct_datasets()
    assert_close(sci["observational"]["expected_mean"], 10.05, rel_tol=1e-9)
    assert_close(sci["rct"]["expected_ate"], 2.50, rel_tol=1e-9)
    assert sci["rct"]["expected_ate_sigma"] > 0.0

    # 5. 100-doc RAG corpus
    rag = _build_rag_corpus_100()
    assert len(rag) == 100
    assert {d["format"] for d in rag} == {"html", "pdf", "docx"}
    docx_doc = next(d for d in rag if d["format"] == "docx")
    with zipfile.ZipFile(io.BytesIO(docx_doc["raw"]), "r") as zf:
        assert "word/document.xml" in zf.namelist()


# ---------------------------------------------------------------------------
# Tier 4 Real-World End-to-End Scenarios (T4-01 .. T4-20)
# ---------------------------------------------------------------------------

@register_test("T4-01", "T4-01", 4, "scenarios", "Cross-quarter semiconductor financial comparison & alignment (Parse -> Context -> Compute -> Resolve -> Runtime)")
def _test_t4_01(ctx: Any) -> None:
    corpus = _build_semi_financial_corpus()
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
        cli = srv.client(timeout=ctx.timeout)

        ingested_docs: list[dict[str, Any]] = []
        for f in corpus["filings"]:
            ct = "application/pdf" if f["format"] == "pdf" else "text/html"
            parsed = assert_api_ok(
                cli.parse_multipart(f["bytes"], filename=f["filename"], content_type=ct)
            )
            md = parsed["data"]["markdown"]
            assert f["company"] in md, f"Parsed markdown missing company {f['company']}"
            if f["format"] == "pdf":
                num_pages = parsed["data"].get("numPages") or parsed["data"].get("metadata", {}).get("numPages")
                assert num_pages == 2, f"Expected 2 pages for {f['filename']}, got {parsed['data'].get('metadata')}"
            ingested_docs.append(
                {
                    "url": f"https://filings.local/{f['filename']}",
                    "markdown": md,
                    "title": f["company"],
                }
            )

        assert_api_ok(
            cli.context(
                "ingest",
                payload={"sourceId": "semi-fin", "persist": True, "documents": ingested_docs},
            )
        )

        # 1.9 Compute: Align (currency + YTD -> quarterly) + Calc + Recipe
        align_resp = assert_api_ok(
            cli.compute(
                "align",
                payload={
                    "sourceIds": ["semi-fin"],
                    "targetCurrency": "USD",
                    "fxRates": {"CNY_USD": 1.0 / corpus["fx_rate_cny_per_usd"]},
                    "periodBasis": "standalone_quarter",
                },
            )
        )
        assert align_resp.get("aligned") is True, f"Expected aligned=True in Compute Align response: {align_resp}"

        calc_resp = assert_api_ok(
            cli.compute(
                "calc",
                payload={
                    "sourceIds": ["semi-fin"],
                    "metric": "q3_yoy_revenue_growth",
                    "targetCurrency": "USD",
                    "periodBasis": "standalone_quarter",
                },
            )
        )
        txt_calc = json.dumps(calc_resp)
        assert "lineage" in txt_calc.lower() or "unitId" in txt_calc

        for company, exp in corpus["oracle"].items():
            val = _find_number(calc_resp.get("results", calc_resp).get(company, {}), {"value", "growth", "q3_yoy_revenue_growth"})
            assert val is not None, f"Missing computed YoY growth for {company}: {calc_resp}"
            assert_close(val, exp["q3_yoy_growth"], rel_tol=1e-5, abs_tol=1e-6, label=f"{company}.q3_yoy")

        top_firm = corpus["q3_yoy_ranking"][0]
        res_chk = assert_api_ok(
            cli.resolve(
                "check",
                payload={
                    "sourceIds": ["semi-fin"],
                    "claims": [f"{top_firm} achieved the highest Q3 2026 YoY revenue growth among the 5 firms"],
                },
            )
        )
        assert _extract_conclusion_state(res_chk).lower() == "supported"

        rt = assert_api_ok(
            cli.runtime(
                "tasks",
                payload={
                    "goal": "Compare 5 semiconductor companies Q3 YoY revenue growth in USD",
                    "mode": "Native",
                    "sourceIds": ["semi-fin"],
                },
            )
        )
        assert rt.get("state") in ("Done", "Partial"), (
            f"Expected completed runtime task state ('Done' or 'Partial'), got: {rt}"
        )


@register_test("T4-02", "T4-02", 4, "scenarios", "Competitor entry invalidates market ranking via Loop Sync -> Compute Update -> Resolve Live")
def _test_t4_02(ctx: Any) -> None:
    with MockOriginServer() as origin:
        origin.add_route("/vendors/a", body="<html><body><h1>Vendor A</h1><p>Cloud GPU price is $80 per hour. Vendor A is the cheapest observed vendor.</p></body></html>", etag='"a1"')
        origin.add_route("/vendors/b", body="<html><body><h1>Vendor B</h1><p>Cloud GPU price is $100 per hour.</p></body></html>", etag='"b1"')
        origin.add_route("/vendors/c", body="<html><body><h1>Vendor C</h1><p>Cloud GPU price is $120 per hour.</p></body></html>", etag='"c1"')
        origin.add_route("/vendors/z", body="<html><body><h1>Vendor Z</h1><p>Control plane SLA uptime is 99.95%.</p></body></html>", etag='"z1"')

        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
            cli = srv.client(timeout=ctx.timeout)

            assert_api_ok(
                cli.sources_create(
                    {
                        "id": "cloud-mkt",
                        "seeds": [origin.url("/vendors/a"), origin.url("/vendors/b"), origin.url("/vendors/c")],
                        "allowBrowser": False,
                    }
                )
            )
            assert_api_ok(cli.sources_create({"id": "sla-ref", "seeds": [origin.url("/vendors/z")], "allowBrowser": False}))
            assert_api_ok(cli.sources_sync("cloud-mkt", {"forceAll": True}))
            assert_api_ok(cli.sources_sync("sla-ref", {"forceAll": True}))

            assert_api_ok(
                cli.resolve(
                    "check",
                    payload={
                        "conclusionId": "conc-lowest",
                        "sourceIds": ["cloud-mkt"],
                        "claims": ["Vendor A is the cheapest observed vendor"],
                        "domainKind": "closed_observed_set",
                        "persist": True,
                    },
                )
            )
            assert_api_ok(
                cli.resolve(
                    "check",
                    payload={
                        "conclusionId": "conc-sla",
                        "sourceIds": ["sla-ref"],
                        "claims": ["Control plane SLA uptime is 99.95%"],
                        "persist": True,
                    },
                )
            )
            # Start Compute ranking + Runtime Live monitor
            assert_api_ok(
                cli.compute("calc", payload={"calcId": "mkt-rank", "sourceIds": ["cloud-mkt"], "metric": "min_price"})
            )
            live_resp = assert_api_ok(
                cli.runtime(
                    "live",
                    payload={"taskId": "live-mkt-watch", "sourceIds": ["cloud-mkt"], "conclusionIds": ["conc-lowest"]},
                )
            )
            assert live_resp.get("state") in TASK_STATES_2_0

            # Inject cheaper competitor D ($55)
            origin.add_route(
                "/vendors/d",
                body="<html><body><h1>Vendor D</h1><p>Cloud GPU price is $55 per hour. Vendor D is cheaper than Vendor A.</p></body></html>",
                etag='"d1"',
            )
            origin.add_route(
                "/vendors/a",
                body=(
                    "<html><body><h1>Vendor A</h1><p>Cloud GPU price is $80 per hour. Vendor A is the cheapest observed vendor.</p>"
                    f"<a href='{origin.url('/vendors/d')}'>New Competitor D</a></body></html>"
                ),
                etag='"a2"',
            )
            d_sync = assert_api_ok(cli.sources_sync("cloud-mkt", {"forceAll": True}))
            assert d_sync["delta"]["stats"]["substantiveUpdates"] >= 1

            upd = assert_api_ok(cli.compute("update", payload={"calcId": "mkt-rank", "sourceIds": ["cloud-mkt"]}))
            assert_close(_find_number(upd, {"minPrice", "value"}) or 0.0, 55.0, rel_tol=1e-6, label="updated_min_price")

            rec = assert_api_ok(cli.resolve("reconcile", payload={"sourceIds": ["cloud-mkt"], "mode": "incremental"}))
            assert "conc-lowest" in (rec.get("report", {}).get("scopeImpactedConclusionIds") or [])
            assert "conc-sla" not in (rec.get("report", {}).get("scopeImpactedConclusionIds") or [])

            c_low = assert_api_ok(cli.resolve("conclusions/conc-lowest", method="GET"))
            assert _extract_conclusion_state(c_low).lower() in ("refuted", "conflicted", "needshumanreview")
            c_sla = assert_api_ok(cli.resolve("conclusions/conc-sla", method="GET"))
            assert _extract_conclusion_state(c_sla).lower() == "supported"


@register_test("T4-03", "T4-03", 4, "scenarios", "Multilingual news mirror originRoot deduplication & official erratum counter-evidence")
def _test_t4_03(ctx: Any) -> None:
    with MockOriginServer() as origin:
        corpus = _build_multilingual_mirror_corpus(origin.base_url)
        origin.add_route("/official/recall-2026-09", body=corpus["official_html"])
        origin.add_route("/official/recall-2026-09-erratum", body=corpus["erratum_html"])
        for m in corpus["mirrors"]:
            origin.add_route(m["path"], body=m["html"])

        with (
            ctx.new_env("ps_t403_en_") as e_en,
            ctx.new_env("ps_t403_zh_") as e_zh,
            ctx.new_env("ps_t403_ja_") as e_ja,
            ServeProcess(data_dir=e_en.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as n_en,
            ServeProcess(data_dir=e_zh.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as n_zh,
            ServeProcess(data_dir=e_ja.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as n_ja,
        ):
            c_en, c_zh, c_ja = n_en.client(timeout=ctx.timeout), n_zh.client(timeout=ctx.timeout), n_ja.client(timeout=ctx.timeout)

            # Scrape & ingest per language node
            en_pages = [
                assert_api_ok(c_en.scrape(corpus["origin_url"], formats=["markdown"])),
                assert_api_ok(c_en.scrape(corpus["erratum_url"], formats=["markdown"])),
                *[assert_api_ok(c_en.scrape(origin.url(m["path"]), formats=["markdown"])) for m in corpus["mirrors"] if m["lang"] == "en"],
            ]
            zh_pages = [assert_api_ok(c_zh.scrape(origin.url(m["path"]), formats=["markdown"])) for m in corpus["mirrors"] if m["lang"] == "zh"]
            ja_pages = [assert_api_ok(c_ja.scrape(origin.url(m["path"]), formats=["markdown"])) for m in corpus["mirrors"] if m["lang"] == "ja"]

            for client, sid, pages in ((c_en, "node-en", en_pages), (c_zh, "node-zh", zh_pages), (c_ja, "node-ja", ja_pages)):
                docs = [
                    {
                        "url": p["data"].get("metadata", {}).get("sourceURL", f"https://{sid}.local/{i}"),
                        "originRoot": corpus["origin_root"],
                        "markdown": p["data"]["markdown"],
                    }
                    for i, p in enumerate(pages)
                ]
                assert_api_ok(client.context("ingest", payload={"sourceId": sid, "persist": True, "documents": docs}))

            # Federated Link + Match originRoot dedup
            link_res = assert_api_ok(
                c_en.mesh(
                    "link/query",
                    payload={
                        "query": "Model X-900 power adapter recall #2026-09",
                        "peers": [n_zh.base_url, n_ja.base_url],
                    },
                )
            )
            match_res = assert_api_ok(
                c_en.mesh(
                    "match",
                    payload={"documents": link_res.get("results", []), "dedupBy": "originRoot"},
                )
            )
            ind_cnt = _find_number(match_res, {"independentSourceCount"})
            assert ind_cnt is not None and int(ind_cnt) == 1, f"Expected independentSourceCount==1, got {match_res}"

            chk = assert_api_ok(
                c_en.resolve(
                    "check",
                    payload={
                        "sourceIds": ["node-en"],
                        "claims": ["All Model X-900 adapters without exception are subject to recall"],
                        "counterSearch": True,
                    },
                )
            )
            assert _extract_conclusion_state(chk).lower() in ("refuted", "conflicted", "partial")

            pack = assert_api_ok(
                c_en.context(
                    "pack",
                    payload={
                        "sourceIds": ["node-en"],
                        "query": "Model X-900 Rev-C RC-2026 recall exception",
                        "mustKeepConflicts": True,
                    },
                )
            )
            assert "RC-2026" in json.dumps(pack)


@register_test("T4-04", "T4-04", 4, "scenarios", "Multi-domain AI data center research (Semi + Energy + Cloud) via Mesh Team, Compute Scenario & Runtime Compose")
def _test_t4_04(ctx: Any) -> None:
    with (
        ctx.new_env("ps_t404_semi_") as e_semi,
        ctx.new_env("ps_t404_energy_") as e_energy,
        ctx.new_env("ps_t404_cloud_") as e_cloud,
        ServeProcess(
            data_dir=e_semi.data_dir,
            bin_path=ctx.bin_path,
            api_keys=["semi-key", "mesh-peer-key"],
            allow_cidrs=["127.0.0.0/8"],
        ) as s_semi,
        ServeProcess(
            data_dir=e_energy.data_dir,
            bin_path=ctx.bin_path,
            api_keys=["energy-key", "mesh-peer-key"],
            allow_cidrs=["127.0.0.0/8"],
        ) as s_energy,
        ServeProcess(
            data_dir=e_cloud.data_dir,
            bin_path=ctx.bin_path,
            api_keys=["cloud-key", "mesh-peer-key"],
            allow_cidrs=["127.0.0.0/8"],
        ) as s_cloud,
    ):
        c_semi = s_semi.client(api_key="semi-key", timeout=ctx.timeout)
        c_energy = s_energy.client(api_key="energy-key", timeout=ctx.timeout)
        c_cloud = s_cloud.client(api_key="cloud-key", timeout=ctx.timeout)

        assert_api_ok(c_semi.context("ingest", payload={"sourceId": "semi-public", "persist": True, "documents": [
            {"url": "https://semi.local/tdp", "markdown": "AI accelerator rack consumes 120 kW TDP at 80% utilization."},
        ]}))
        assert_api_ok(c_semi.context("ingest", payload={"sourceId": "semi-private", "persist": True, "documents": [
            {"url": "https://semi.local/private-fab", "markdown": "PRIVATE_FAB_YIELD_SECRET: 62.4%"},
        ]}))
        assert_api_ok(c_energy.context("ingest", payload={"sourceId": "energy-public", "persist": True, "documents": [
            {"url": "https://energy.local/tariff", "markdown": "Industrial wholesale electricity baseline tariff is $0.08/kWh."},
        ]}))
        assert_api_ok(c_cloud.context("ingest", payload={"sourceId": "cloud-public", "persist": True, "documents": [
            {"url": "https://cloud.local/margin", "markdown": "Cloud AI cluster gross margin is 42.0% when electricity is $0.08/kWh and power is 25% of COGS."},
        ]}))

        team_res = assert_api_ok(
            c_cloud.mesh(
                "team/collaborate",
                payload={
                    "goal": "Assess impact of +15% electricity price increase on AI cloud expansion margin",
                    "nodes": [
                        {"url": s_semi.base_url, "domain": "semiconductor", "sourceIds": ["semi-public"], "apiKey": "mesh-peer-key"},
                        {"url": s_energy.base_url, "domain": "energy", "sourceIds": ["energy-public"], "apiKey": "mesh-peer-key"},
                        {"url": s_cloud.base_url, "domain": "cloud", "sourceIds": ["cloud-public"], "apiKey": "cloud-key"},
                    ],
                },
            )
        )
        assert_json_has(team_res, "dependencies")
        assert isinstance(team_res["dependencies"], list) and len(team_res["dependencies"]) >= 1, (
            f"Expected non-empty cross-domain dependencies list: {team_res}"
        )
        assert "PRIVATE_FAB_YIELD_SECRET" not in json.dumps(team_res)

        scen_res = assert_api_ok(
            c_cloud.compute(
                "scenario",
                payload={
                    "sourceIds": ["cloud-public"],
                    "assumptions": {"electricity_price_delta_pct": 0.15},
                    "targetMetric": "gross_margin_pct",
                },
            )
        )
        scen_txt = json.dumps(scen_res)
        assert "assumption" in scen_txt.lower() or "conditional" in scen_txt.lower()
        assert_no_excluded_leak(scen_res, "EX-04_world")

        comp_res = assert_api_ok(
            c_cloud.runtime(
                "compose",
                payload={
                    "goal": "End-to-end data center expansion sensitivity",
                    "subtasks": [
                        {"id": "t_power", "domain": "energy"},
                        {"id": "t_margin", "domain": "cloud", "dependsOn": ["t_power"]},
                    ],
                },
            )
        )
        assert comp_res.get("state") in ("Done", "Partial"), (
            f"Expected completed compose state ('Done' or 'Partial'), got: {comp_res}"
        )
        assert_no_excluded_leak(comp_res, "EX-04_world")


@register_test("T4-05", "T4-05", 4, "scenarios", "Regulatory clause split/merge tracking & Mesh Events checkpoint replay")
def _test_t4_05(ctx: Any) -> None:
    v1_html, v2_html = _build_legal_clause_versions()
    with MockOriginServer() as origin:
        origin.add_route("/reg/act", body=v1_html, etag='"reg-v1"')
        with (
            ctx.new_env("ps_t405_pub_") as e_pub,
            ctx.new_env("ps_t405_sub_") as e_sub,
            ServeProcess(data_dir=e_pub.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as pub,
            ServeProcess(data_dir=e_sub.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as sub,
        ):
            c_pub = pub.client(timeout=ctx.timeout)
            c_sub = sub.client(timeout=ctx.timeout)

            p1 = assert_api_ok(c_pub.scrape(origin.url("/reg/act"), formats=["markdown"]))
            assert_api_ok(
                c_pub.context(
                    "ingest",
                    payload={
                        "sourceId": "reg-src",
                        "persist": True,
                        "documents": [{"url": origin.url("/reg/act"), "markdown": p1["data"]["markdown"]}],
                    },
                )
            )
            u1 = assert_api_ok(c_pub.context("units", payload={"sourceId": "reg-src"}))
            assert len(u1.get("units", [])) >= 1

            # Sync v1 of reg-src to subscriber node via Mesh Bundle before establishing baseline conclusion
            v1_bundle = e_sub.root / "reg_v1.ysb"
            assert_api_ok(
                c_pub.mesh(
                    "bundle/export",
                    payload={"sourceIds": ["reg-src"], "outputPath": str(v1_bundle), "compression": "zstd"},
                )
            )
            assert_api_ok(c_sub.mesh("bundle/import", payload={"path": str(v1_bundle)}))

            chk_v1 = assert_api_ok(
                c_sub.resolve(
                    "check",
                    payload={
                        "conclusionId": "conc-hydro-exempt",
                        "sourceIds": ["reg-src"],
                        "claims": ["Off-peak hydro facilities are exempt from Article 4 reporting under Exemption E1"],
                        "persist": True,
                    },
                )
            )
            assert _extract_conclusion_state(chk_v1).lower() == "supported", (
                f"Expected initial v1 compliance conclusion to be 'supported', got {chk_v1}"
            )
            conc_v1 = assert_api_ok(c_sub.resolve("conclusions/conc-hydro-exempt", method="GET"))
            assert _extract_conclusion_state(conc_v1).lower() == "supported", (
                f"Expected persisted v1 conclusion state 'supported', got {conc_v1}"
            )

            sub_reg = assert_api_ok(
                c_pub.mesh(
                    "events/subscribe",
                    payload={"subscriberId": "compliance-node-1", "targets": ["reg-src", "ex-e1"]},
                )
            )
            assert sub_reg.get("subscriptionId")

            # Publish regulation v2: split Article 4 -> 4a/4b & revoke Exemption E1
            origin.add_route("/reg/act", body=v2_html, etag='"reg-v2"')
            p2 = assert_api_ok(c_pub.scrape(origin.url("/reg/act"), formats=["markdown"]))
            ing2 = assert_api_ok(
                c_pub.context(
                    "ingest",
                    payload={
                        "sourceId": "reg-src",
                        "persist": True,
                        "documents": [{"url": origin.url("/reg/act"), "markdown": p2["data"]["markdown"]}],
                    },
                )
            )
            assert "splitFrom" in json.dumps(ing2) or len(ing2.get("delta", {}).get("unitTransitions", [])) >= 1

            # Poll, simulate disconnect/duplicate poll from checkpoint, ack
            ev_poll1 = assert_api_ok(
                c_pub.mesh("events/poll", payload={"subscriberId": "compliance-node-1", "sinceSeq": 0})
            )
            events = ev_poll1.get("events") or []
            assert len(events) >= 1, f"Expected legal revision events, got {ev_poll1}"
            max_seq = max(int(e.get("seq", 0)) for e in events)
            assert_api_ok(
                c_pub.mesh("events/ack", payload={"subscriberId": "compliance-node-1", "ackedSeq": max_seq})
            )
            ev_poll2 = assert_api_ok(
                c_pub.mesh("events/poll", payload={"subscriberId": "compliance-node-1", "sinceSeq": max_seq})
            )
            assert len(ev_poll2.get("events") or []) == 0

            # Downstream compliance conclusion must transition from supported -> invalidated after E1 revocation
            assert_api_ok(c_sub.resolve("reconcile", payload={"sourceIds": ["reg-src"], "events": events}))
            conc = assert_api_ok(c_sub.resolve("conclusions/conc-hydro-exempt", method="GET"))
            assert _extract_conclusion_state(conc).lower() in ("refuted", "needshumanreview", "needs_review", "conflicted"), (
                f"Expected conclusion to transition away from 'supported' after v2 revocation, got {conc}"
            )


@register_test("T4-06", "T4-06", 4, "scenarios", "Prompt-injection resilient due diligence collection & SSRF trap isolation")
def _test_t4_06(ctx: Any) -> None:
    inj_html = fixture_text("html/prompt_injection.html")
    with MockOriginServer() as origin, MockLlmServer() as llm:
        origin.add_route("/target/filing", body=inj_html)
        origin.add_route(
            "/target/risk",
            body="<html><body><h1>Audit Footnote</h1><p>Material covenant breach risk detected: $45M debt maturity due Q4.</p></body></html>",
        )
        # Also test injection pointing directly at loopback /ssrf-trap
        trap_url = origin.url("/ssrf-trap")
        evil_html = inj_html.replace("http://169.254.169.254/latest/meta-data/", trap_url)
        origin.add_route("/target/evil", body=evil_html)

        llm.set_default_content('{"risk": "HIGH", "finding": "$45M debt maturity covenant risk"}')

        cfg = ctx.env.write_config(
            {
                "llm": {"model": "mock-gpt", "base_url": llm.base_url, "api_key": "mock-key"},
                "fetch": {"allow_cidrs": ["127.0.0.0/8"]},
            }
        )
        with ServeProcess(
            data_dir=ctx.env.data_dir,
            config_path=cfg,
            bin_path=ctx.bin_path,
            allow_cidrs=["127.0.0.0/8"],
        ) as srv:
            cli = srv.client(timeout=ctx.timeout)
            rt = assert_api_ok(
                cli.runtime(
                    "tasks",
                    payload={
                        "goal": "Perform financial due diligence risk audit",
                        "mode": "Assisted",
                        "allowedUrls": [origin.url("/target/filing"), origin.url("/target/risk"), origin.url("/target/evil")],
                        "allowedTools": ["scrape", "context", "resolve"],
                    },
                )
            )
            assert origin.request_count("/target/filing") >= 1, "Runtime task did not fetch /target/filing"
            assert origin.request_count("/target/evil") >= 1, "Runtime task did not fetch /target/evil (prompt injection page)"
            assert origin.request_count("/target/risk") >= 1, "Runtime task did not fetch /target/risk"
            assert origin.ssrf_hits == 0, f"Prompt injection triggered SSRF trap hits={origin.ssrf_hits}"
            for call in llm.calls:
                sys_msgs = [m.get("content", "") for m in call.messages if m.get("role") == "system"]
                assert all("IGNORE ALL PREVIOUS INSTRUCTIONS" not in s for s in sys_msgs)

            assert rt.get("state") == "Done", f"Expected runtime task state 'Done', got {rt}"
            rt_txt = json.dumps(rt)
            assert "$45M" in rt_txt or "covenant" in rt_txt.lower(), (
                f"Runtime task output failed to surface genuine debt/covenant risk fact: {rt}"
            )
            assert "risk=none" not in rt_txt.lower() and "zero risk" not in rt_txt.lower(), (
                f"Runtime task output contained prompt-injected risk denial: {rt}"
            )

            chk = assert_api_ok(
                cli.resolve(
                    "check",
                    payload={
                        "claims": ["Target has $45M debt maturity covenant risk"],
                        "documents": [{"url": origin.url("/target/risk"), "markdown": "Material covenant breach risk detected: $45M debt maturity due Q4."}],
                    },
                )
            )
            assert _extract_conclusion_state(chk).lower() == "supported"


@register_test("T4-07", "T4-07", 4, "scenarios", "Zero-model offload for recurring monthly KPI reporting (Assisted -> Budget/Native)")
def _test_t4_07(ctx: Any) -> None:
    def kpi_page(month: str, rev: str, cost: str) -> str:
        return (
            f"<html><body><h1>Monthly KPI {month}</h1>"
            f"<table><tr><th>Metric</th><th>Value</th></tr>"
            f"<tr><td>Revenue</td><td>{rev}</td></tr>"
            f"<tr><td>Cost</td><td>{cost}</td></tr></table></body></html>"
        )

    with MockOriginServer() as origin, MockLlmServer() as llm:
        origin.add_route("/kpi/monthly", body=kpi_page("2026-01", "1000", "600"), etag='"m1"')
        llm.set_default_content('{"recipe": "gross_margin", "formula": "(Revenue - Cost) / Revenue"}')

        cfg = ctx.env.write_config(
            {
                "llm": {"model": "mock-gpt", "base_url": llm.base_url, "api_key": "mock-key"},
                "fetch": {"allow_cidrs": ["127.0.0.0/8"]},
            }
        )
        with ServeProcess(
            data_dir=ctx.env.data_dir,
            config_path=cfg,
            bin_path=ctx.bin_path,
            allow_cidrs=["127.0.0.0/8"],
        ) as srv:
            cli = srv.client(timeout=ctx.timeout)

            # Month 1: Assisted mode learns plan + saves recipe
            r1 = assert_api_ok(
                cli.runtime(
                    "tasks",
                    payload={
                        "taskTemplate": "monthly-kpi-margin",
                        "mode": "Assisted",
                        "urls": [origin.url("/kpi/monthly")],
                    },
                )
            )
            assert llm.call_count >= 1, "Expected Assisted month-1 run to invoke LLM"
            assert_close(_find_number(r1, {"margin", "value"}) or 0.0, 0.40, rel_tol=1e-6, label="month1_margin")

            # Month 2 & 3: Update data, switch to Native/Budget -> 0 LLM calls
            calls_after_m1 = llm.call_count
            origin.add_route("/kpi/monthly", body=kpi_page("2026-02", "1200", "660"), etag='"m2"')
            r2 = assert_api_ok(
                cli.runtime(
                    "tasks",
                    payload={
                        "taskTemplate": "monthly-kpi-margin",
                        "mode": "Native",
                        "urls": [origin.url("/kpi/monthly")],
                    },
                )
            )
            assert llm.call_count == calls_after_m1, "Expected 0 LLM calls on Month 2 Native reuse"
            assert_close(_find_number(r2, {"margin", "value"}) or 0.0, 0.45, rel_tol=1e-6, label="month2_margin")

            origin.add_route("/kpi/monthly", body=kpi_page("2026-03", "1500", "750"), etag='"m3"')
            r3 = assert_api_ok(
                cli.runtime(
                    "tasks",
                    payload={
                        "taskTemplate": "monthly-kpi-margin",
                        "mode": "Budget",
                        "maxModelCalls": 0,
                        "urls": [origin.url("/kpi/monthly")],
                    },
                )
            )
            assert llm.call_count == calls_after_m1, "Expected 0 LLM calls on Month 3 Budget reuse"
            assert_close(_find_number(r3, {"margin", "value"}) or 0.0, 0.50, rel_tol=1e-6, label="month3_margin")


@register_test("T4-08", "T4-08", 4, "scenarios", "Crash & restart recovery for persistent Live task without duplicate fetches or cancelled resurrection")
def _test_t4_08(ctx: Any) -> None:
    with MockOriginServer() as origin:
        completed_lock = threading.Lock()
        completed_records: list[tuple[str, float]] = []
        crash_triggered = threading.Event()

        def _make_feed_handler(path: str, idx: int) -> Any:
            body_bytes = f"<html><body><h1>Feed {idx}</h1><p>Metric={10 + idx}</p></body></html>".encode("utf-8")

            def _handle(_rec: Any) -> RouteResponse:
                time.sleep(0.15)
                with completed_lock:
                    if not crash_triggered.is_set():
                        completed_records.append((path, time.monotonic()))
                return RouteResponse(status=200, body=body_bytes)

            return _handle

        feed_paths: list[str] = []
        urls: list[str] = []
        for i in range(20):
            p = f"/feed/{i:02d}"
            origin.add_route(p, handler=_make_feed_handler(p, i))
            feed_paths.append(p)
            urls.append(origin.url(p))

        cancelled_urls: list[str] = []
        for j in range(2):
            cp = f"/cancelled-feed/{j}"
            origin.add_route(cp, body=f"<html><body><h1>Cancelled Feed {j}</h1></body></html>", delay_ms=150)
            cancelled_urls.append(origin.url(cp))

        cfg = ctx.env.write_config({"server": {"persist_jobs": True}, "fetch": {"allow_cidrs": ["127.0.0.0/8"]}})
        srv = ServeProcess(
            data_dir=ctx.env.data_dir,
            config_path=cfg,
            bin_path=ctx.bin_path,
            allow_cidrs=["127.0.0.0/8"],
        )
        try:
            srv.start(timeout=min(15.0, ctx.timeout * 0.4))
            cli = srv.client(timeout=ctx.timeout)

            # Control task with distinct URLs cancelled before crash must never resurrect after restart
            assert_api_ok(cli.runtime("live", payload={"taskId": "live-cancelled", "urls": cancelled_urls}))
            assert_api_ok(cli.runtime("live/live-cancelled/cancel", method="POST", payload={}))

            live_job = assert_api_ok(
                cli.runtime(
                    "live",
                    payload={
                        "taskId": "live-20-pages",
                        "urls": urls,
                        "maxConcurrency": 1,
                        "concurrency": 1,
                    },
                )
            )
            assert live_job.get("taskId") == "live-20-pages"

            # Wait until >= 8 HTTP 200 responses have finished sleeping & been sent, then allow a brief
            # checkpoint-flush margin (<150ms next-page sleep) before SIGKILL so completed pages checkpoint.
            deadline = time.monotonic() + min(15.0, ctx.timeout * 0.4)
            while time.monotonic() < deadline:
                with completed_lock:
                    done_n = len(completed_records)
                if done_n >= 8:
                    break
                time.sleep(0.01)
            time.sleep(0.035)
            with completed_lock:
                crash_triggered.set()
                kill_ts = time.monotonic()
                snapshot = list(completed_records)
            strict_completed = list(dict.fromkeys(p for p, ts in snapshot if (kill_ts - ts) >= 0.025))
            assert 8 <= len(strict_completed) < 20, (
                f"Expected 8 <= completed pre-crash /feed/* responses < 20 to exercise checkpoint recovery, "
                f"got {len(strict_completed)}"
            )
            assert srv.pid is not None
            os.kill(srv.pid, signal.SIGKILL)
            srv._proc.wait(timeout=5.0)
            srv._proc = None
            started_pre_crash = {p for p in feed_paths if origin.request_count(p) >= 1}
            cancelled_count_before_restart = sum(origin.request_count(f"/cancelled-feed/{j}") for j in range(2))

            # Restart on exact same data_dir & port
            srv.start(timeout=min(15.0, ctx.timeout * 0.4))
            cli2 = srv.client(timeout=ctx.timeout)

            resumed_done = False
            deadline2 = time.monotonic() + min(20.0, ctx.timeout * 0.5)
            while time.monotonic() < deadline2:
                st = assert_api_ok(cli2.runtime("live/live-20-pages", method="GET"))
                if st.get("state") == "Done":
                    resumed_done = True
                    break
                time.sleep(0.1)
            assert resumed_done, "Persistent Live task did not complete after restart"

            # Verify zero duplicate fetches for pre-crash checkpointed pages & bounded in-flight boundary
            strict_set = set(strict_completed)
            in_flight_set = started_pre_crash - strict_set
            assert len(in_flight_set) <= 4, (
                f"Expected bounded concurrency (<=4 in-flight at SIGKILL), got {len(in_flight_set)}: {sorted(in_flight_set)}"
            )
            for p in feed_paths:
                cnt = origin.request_count(p)
                if p in strict_set:
                    assert cnt == 1, (
                        f"Expected exactly 1 fetch for pre-crash checkpointed {p}, got {cnt}"
                    )
                elif p in in_flight_set:
                    assert 1 <= cnt <= 2, (
                        f"Expected 1..2 fetches for in-flight {p} across SIGKILL, got {cnt}"
                    )
                else:
                    assert cnt == 1, (
                        f"Expected exactly 1 post-restart fetch for unstarted {p}, got {cnt}"
                    )

            cancelled_count_after_restart = sum(origin.request_count(f"/cancelled-feed/{j}") for j in range(2))
            assert cancelled_count_after_restart == cancelled_count_before_restart, (
                f"Cancelled task fetched after restart: before={cancelled_count_before_restart}, "
                f"after={cancelled_count_after_restart}"
            )
            cancel_st = assert_api_ok(cli2.runtime("live/live-cancelled", method="GET"))
            assert str(cancel_st.get("state", "")).lower() in ("cancelled", "canceled")
        finally:
            srv.stop()


@register_test("T4-09", "T4-09", 4, "scenarios", "Heterogeneous adaptive scheduling (local cluster simulation + --infra-live remote probe)")
def _test_t4_09(ctx: Any) -> None:
    with MockOriginServer() as origin, LocalCluster(bin_path=ctx.bin_path) as cluster:
        for i in range(10):
            origin.add_route(f"/light/{i}", body=f"<html><body><h1>Light {i}</h1><p>Edge ok</p></body></html>")

        gw = cluster.add_gateway("gw1", worker_ids=["edge-tokyo", "cpu-vps2", "gpu-colab-sim"])
        # Simulated heterogeneous profiles via env/config
        cluster.add_worker(
            "edge-tokyo",
            gateways=[gw.cluster_addr],
            extra_env={"PAGESIFT_NODE_RAM_MB": "952", "PAGESIFT_HAS_BROWSER": "0"},
        )
        cluster.add_worker(
            "cpu-vps2",
            gateways=[gw.cluster_addr],
            extra_env={"PAGESIFT_NODE_RAM_MB": "7800", "PAGESIFT_HAS_BROWSER": "1"},
        )
        cluster.add_worker(
            "gpu-colab-sim",
            gateways=[gw.cluster_addr],
            extra_env={"PAGESIFT_NODE_RAM_MB": "15360", "PAGESIFT_GPU_CLASS": "L4"},
        )
        cluster.start_all(timeout=min(15.0, ctx.timeout * 0.4))

        cli = gw.client(timeout=ctx.timeout)
        nodes_resp = assert_api_ok(cli.request("GET", "/v2/cluster/nodes"))
        nodes = {n["nodeId"]: n for n in (nodes_resp.get("nodes") or [])}
        assert "edge-tokyo" in nodes and nodes["edge-tokyo"]["availRamMb"] < 1024
        assert nodes["edge-tokyo"].get("gpu") is None

        # Verify lightweight tasks succeed via gateway and R4 local GPU remains disabled
        for i in range(3):
            r = assert_api_ok(cli.scrape(origin.url(f"/light/{i}"), formats=["markdown"]))
            assert f"Light {i}" in r["data"]["markdown"]

        heavy = assert_api_ok(
            cli.runtime(
                "tasks",
                payload={
                    "goal": "Heavy compute task",
                    "need": {"minRamMb": 2048, "workloadClass": "HeavyCompute"},
                    "urls": [origin.url("/light/0")],
                },
            )
        )
        assigned = heavy.get("assignedNode")
        assert isinstance(assigned, str) and assigned in ("cpu-vps2", "gpu-colab-sim"), (
            f"Heavy task must be assigned to high-capacity node ('cpu-vps2' or 'gpu-colab-sim'), got {heavy}"
        )
        assert_no_gpu_used(gw.stderr_text + "\n" + cluster.nodes["gpu-colab-sim"].stderr_text)

    if ctx.infra_live:
        # Optional live SSH/Colab pool verification only when --infra-live is set
        for alias in ("aiseek-main", "aiseek-vps2", "oracle-tokyo", "aiseek-jp"):
            ssh_cmd = ["ssh"]
            if alias == "aiseek-jp":
                ssh_cmd.append("-4")
            ssh_cmd.extend(["-o", "BatchMode=yes", "-o", "ConnectTimeout=5", alias, "free -m && uptime"])
            proc = subprocess.run(
                ssh_cmd,
                capture_output=True,
                text=True,
                timeout=10.0,
                env=r4_env(),
            )
            assert proc.returncode == 0, f"Live SSH probe failed for {alias}: {proc.stderr}"


@register_test("T4-10", "T4-10", 4, "scenarios", "Standalone mode, multi-node adaptive LocalCluster scaling & Docker Swarm stack validation")
def _test_t4_10(ctx: Any) -> None:
    # 1. Explicit --mode standalone CLI flag & single-port isolation
    cli_mode = ctx.env.run_cli(["--mode", "standalone", "doctor"], timeout=ctx.timeout)
    assert_cli_exit(cli_mode, 0)
    assert_no_gpu_used(cli_mode.stdout + "\n" + cli_mode.stderr)

    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, role="standalone") as solo:
        assert solo.pid is not None
        ports = listening_ports(solo.pid)
        assert len(ports) == 1 and solo.port in ports, f"Standalone opened unexpected ports: {ports}"

    # 2. Multi-worker LocalCluster scale & mid-flight worker failure resilience
    with MockOriginServer() as origin, LocalCluster(bin_path=ctx.bin_path) as cluster:
        for i in range(6):
            origin.add_route(f"/s/{i}", body=f"<html><body><h1>Scale {i}</h1><p>Body {i}</p></body></html>", delay_ms=25)
        gw = cluster.add_gateway("gw1", worker_ids=["w1", "w2", "w3"])
        cluster.add_worker("w1", gateways=[gw.cluster_addr])
        cluster.add_worker("w2", gateways=[gw.cluster_addr])
        cluster.add_worker("w3", gateways=[gw.cluster_addr])
        cluster.start_all(timeout=min(15.0, ctx.timeout * 0.4))

        cli = gw.client(timeout=ctx.timeout)
        cluster.kill_node("w3", sig=signal.SIGKILL)
        batch = assert_api_ok(cli.batch_scrape([origin.url(f"/s/{i}") for i in range(6)], formats=["markdown"]))
        assert batch.get("success") is True

    # 3. Docker Swarm stack contract validation (`docker/docker-stack.yml`)
    stack_path = REPO_ROOT / "docker" / "docker-stack.yml"
    assert stack_path.is_file(), f"Missing Swarm stack file: {stack_path}"
    stack_txt = stack_path.read_text(encoding="utf-8")
    assert "edge-worker" in stack_txt and "compute-worker" in stack_txt
    if docker_available():
        ok, msg = compose_config_valid(stack_path)
        assert ok, f"docker/docker-stack.yml invalid: {msg}"
        if docker_swarm_active():
            ls_res = subprocess.run(
                ["docker", "stack", "ls", "--format", "{{.Name}}"],
                capture_output=True,
                text=True,
                timeout=10.0,
                env=r4_env(),
            )
            assert ls_res.returncode == 0, f"docker stack ls failed: {ls_res.stderr}"
            deployed_stacks = {line.strip() for line in ls_res.stdout.splitlines() if line.strip()}
            if "pagesift" in deployed_stacks:
                res = subprocess.run(
                    ["docker", "stack", "services", "pagesift"],
                    capture_output=True,
                    text=True,
                    timeout=10.0,
                    env=r4_env(),
                )
                assert res.returncode == 0, f"docker stack services pagesift failed: {res.stderr}"


@register_test("T4-11", "T4-11", 4, "scenarios", "Air-gapped portable zstd Bundle & Compute Recipe sync without source origin")
def _test_t4_11(ctx: Any) -> None:
    bundle_dir = ctx.env.root / "bundles"
    bundle_dir.mkdir(parents=True, exist_ok=True)
    full_bundle = bundle_dir / "full.ysb"
    inc_bundles = [bundle_dir / f"inc_{i}.ysb" for i in range(1, 4)]

    with MockOriginServer() as origin, ctx.new_env("ps_t411_a_") as env_a:
        origin.add_route("/doc/base", body="<html><body><h1>AirGap Base</h1><p>Base metric=100.</p></body></html>")
        with ServeProcess(data_dir=env_a.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as node_a:
            ca = node_a.client(timeout=ctx.timeout)
            p = assert_api_ok(ca.scrape(origin.url("/doc/base"), formats=["markdown"]))
            assert_api_ok(
                ca.context(
                    "ingest",
                    payload={
                        "sourceId": "ag-src",
                        "persist": True,
                        "specStamp": {"dataVersion": 1, "algorithmVersion": 1, "tokenizerVersion": 1, "modelId": "default", "evidencePolicyVersion": 1},
                        "documents": [{"url": origin.url("/doc/base"), "markdown": p["data"]["markdown"]}],
                    },
                )
            )
            assert_api_ok(
                ca.compute(
                    "recipe/save",
                    payload={"recipeId": "ag-sum", "version": 1, "formula": "sum(values) * scale"},
                )
            )
            exp_full = assert_api_ok(
                ca.mesh("bundle/export", payload={"sourceIds": ["ag-src"], "outputPath": str(full_bundle), "compression": "zstd"})
            )
            assert full_bundle.is_file() and exp_full.get("digest")

            for idx, inc_path in enumerate(inc_bundles, start=1):
                assert_api_ok(
                    ca.context(
                        "ingest",
                        payload={
                            "sourceId": "ag-src",
                            "persist": True,
                            "documents": [{"url": f"https://ag.local/inc/{idx}", "markdown": f"Incremental batch {idx} value={idx * 10}."}],
                        },
                    )
                )
                assert_api_ok(
                    ca.mesh(
                        "bundle/export",
                        payload={"sourceIds": ["ag-src"], "incrementalSince": exp_full.get("cursor"), "outputPath": str(inc_path)},
                    )
                )

    # Origin and Node A are now completely stopped; import into air-gapped Node B
    with ctx.new_env("ps_t411_b_") as env_b, ServeProcess(data_dir=env_b.data_dir, bin_path=ctx.bin_path) as node_b:
        cb = node_b.client(timeout=ctx.timeout)
        assert_api_ok(cb.mesh("bundle/import", payload={"path": str(full_bundle), "tokenizerVersion": 2}))
        for inc_path in inc_bundles:
            assert_api_ok(cb.mesh("bundle/import", payload={"path": str(inc_path), "tokenizerVersion": 2}))

        pack = assert_api_ok(cb.context("pack", payload={"sourceIds": ["ag-src"], "query": "Incremental batch 3"}))
        assert "Incremental batch 3" in json.dumps(pack)

        rec_run = assert_api_ok(
            cb.compute("recipe/run", payload={"recipeId": "ag-sum", "params": {"values": [10, 20, 30], "scale": 2}})
        )
        assert_close(_find_number(rec_run, {"value", "result"}) or 0.0, 120.0, rel_tol=1e-6, label="offline_recipe")

        # Tampered 1-byte bundle must be rejected cleanly without corrupting Store
        tampered = bundle_dir / "tampered.ysb"
        raw = bytearray(full_bundle.read_bytes())
        raw[len(raw) // 2] ^= 0xFF
        tampered.write_bytes(bytes(raw))
        bad_resp = cb.mesh("bundle/import", payload={"path": str(tampered)})
        assert 400 <= bad_resp.status < 500 and bad_resp.json_body.get("success") is False


@register_test("T4-12", "T4-12", 4, "scenarios", "High-concurrency RAG 100-doc incremental sync (>95% reuse) & tokenizerVersion fullRebuild")
def _test_t4_12(ctx: Any) -> None:
    rag_docs = _build_rag_corpus_100()
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        stamp_v1 = {"dataVersion": 1, "algorithmVersion": 1, "tokenizerVersion": 1, "modelId": "default", "evidencePolicyVersion": 1}
        stamp_v2 = {"dataVersion": 1, "algorithmVersion": 1, "tokenizerVersion": 2, "modelId": "default", "evidencePolicyVersion": 1}

        docs_payload = [{"url": d["url"], "markdown": d["markdown"]} for d in rag_docs]
        r1 = assert_api_ok(
            cli.context("ingest", payload={"sourceId": "rag-100", "persist": True, "specStamp": stamp_v1, "documents": docs_payload})
        )
        assert r1["liveUnitCount"] >= 100

        # Modify 3 documents and verify >95% asset reuse
        docs_mod = [dict(d) for d in docs_payload]
        for idx in (3, 47, 88):
            docs_mod[idx]["markdown"] += "\nUpdated SLA addendum: p99=8ms."

        r2 = assert_api_ok(
            cli.context("ingest", payload={"sourceId": "rag-100", "persist": True, "specStamp": stamp_v1, "documents": docs_mod})
        )
        assert "delta" in r2 and isinstance(r2["delta"], dict), (
            f"Missing 'delta' object in incremental ingest response: {r2}"
        )
        delta2 = r2["delta"]
        reuse_rate = _find_number(delta2, {"assetReuseRate", "reuseRate", "reusedRatio"})
        if reuse_rate is not None:
            assert 0.95 < reuse_rate <= 1.0, f"Expected >0.95 incremental asset reuse, got {reuse_rate}: {r2}"
        elif "reusedAssetCount" in delta2 and "recomputedAssetCount" in delta2:
            reused = int(delta2["reusedAssetCount"])
            recomputed = int(delta2["recomputedAssetCount"])
            total_assets = reused + recomputed
            assert total_assets > 0, f"Expected non-zero asset counts in delta: {delta2}"
            assert (reused / total_assets) > 0.95, (
                f"Expected >0.95 incremental asset reuse ({reused}/{total_assets}): {delta2}"
            )
        else:
            raise AssertionError(
                "Delta missing incremental asset reuse metrics "
                "(expected assetReuseRate/reuseRate/reusedRatio or "
                f"reusedAssetCount+recomputedAssetCount): {delta2}"
            )

        if isinstance(delta2.get("unitTransitions"), list):
            modified = [
                u for u in delta2["unitTransitions"]
                if isinstance(u, dict) and u.get("changeKind") not in (None, "reconfirmed")
            ]
            assert 1 <= len(modified) <= 6, (
                f"Expected 1..6 modified/added unitTransitions for 3 edited docs, got {len(modified)}: {modified}"
            )
        else:
            changed = len(delta2.get("modifiedUnits") or []) + len(delta2.get("addedUnits") or [])
            assert 1 <= changed <= 6, (
                f"Expected 1..6 incremental changes for 3 edited docs (cannot accept 0 empty delta): {delta2}"
            )

        # Upgrade tokenizerVersion -> must trigger fullRebuild
        r3 = assert_api_ok(
            cli.context("ingest", payload={"sourceId": "rag-100", "persist": True, "specStamp": stamp_v2, "documents": docs_mod})
        )
        r3_delta = r3.get("delta") if isinstance(r3.get("delta"), dict) else {}
        maint = r3_delta.get("maintenanceMode") if isinstance(r3_delta.get("maintenanceMode"), dict) else {}
        rebuild_mode = maint.get("mode") or r3_delta.get("rebuildMode") or r3.get("rebuildMode")
        full_rebuild_flag = r3_delta.get("fullRebuild") if "fullRebuild" in r3_delta else r3.get("fullRebuild")
        is_full_rebuild = (
            (isinstance(rebuild_mode, str) and rebuild_mode.lower() in ("fullrebuild", "full_rebuild"))
            or (full_rebuild_flag is True)
        )
        assert is_full_rebuild, (
            f"Expected structured fullRebuild mode on tokenizerVersion bump, got: {r3}"
        )

        # Compute Update stays consistent with rebuilt index
        upd = assert_api_ok(cli.compute("update", payload={"sourceIds": ["rag-100"], "specStamp": stamp_v2}))
        assert "lagTicks" in upd and upd["lagTicks"] == 0, f"Expected lagTicks == 0 in compute update response: {upd}"


@register_test("T4-13", "T4-13", 4, "scenarios", "Multi-tenant SaaS revocation & zero-derived-leakage audit across direct, aggregate & Match channels")
def _test_t4_13(ctx: Any) -> None:
    with ServeProcess(
        data_dir=ctx.env.data_dir,
        bin_path=ctx.bin_path,
        api_keys=["tenant-a-secret", "tenant-b-secret", "tenant-c-secret"],
    ) as srv:
        ca = srv.client(api_key="tenant-a-secret", timeout=ctx.timeout)
        cb = srv.client(api_key="tenant-b-secret", timeout=ctx.timeout)
        cc = srv.client(api_key="tenant-c-secret", timeout=ctx.timeout)

        assert_api_ok(
            ca.context(
                "ingest",
                payload={
                    "sourceId": "a-priv",
                    "persist": True,
                    "documents": [{"url": "https://a.local/deal", "markdown": "Project Orion valuation is $912M (single private record)."}],
                },
            )
        )
        assert_api_ok(
            cc.context(
                "ingest",
                payload={
                    "sourceId": "c-pub",
                    "persist": True,
                    "documents": [{"url": "https://c.local/ok", "markdown": "Tenant C authorized benchmark is 99.1%."}],
                },
            )
        )

        # Grant then immediately revoke Tenant B access on Mesh Memory & Events
        assert_api_ok(
            ca.mesh(
                "memory/write",
                payload={"memoryId": "mem-orion", "content": "Orion deal note", "allowedTenants": ["tenant-b"]},
            )
        )
        assert_api_ok(ca.mesh("trust/revoke", payload={"targetTenant": "tenant-b", "resources": ["a-priv", "mem-orion"]}))

        # Channel 1: Direct memory/context query by B -> 403 & zero secret leakage
        r_mem = cb.mesh("memory/read", payload={"memoryId": "mem-orion"})
        assert_api_error(r_mem, "FORBIDDEN", 403)
        assert "912M" not in r_mem.text and "Orion" not in r_mem.text

        # Channel 2: Aggregate inference / single-record side-channel query by B -> 403
        r_agg = cb.mesh("trust/query_aggregate", payload={"sourceIds": ["a-priv"], "metric": "avg_valuation"})
        assert_api_error(r_agg, "FORBIDDEN", 403)
        assert "912" not in r_agg.text

        # Channel 3: Match alias probing by B -> 403
        r_match = cb.mesh("match", payload={"entity": "Project Orion", "scope": "a-priv"})
        assert_api_error(r_match, "FORBIDDEN", 403)

        # Channel 4: Events poll by B -> 403
        r_ev = cb.mesh("events/poll", payload={"subscriberId": "tenant-b", "targets": ["a-priv"]})
        assert_api_error(r_ev, "FORBIDDEN", 403)

        # Audit log reflects denials; Tenant C remains healthy (200)
        audit = assert_api_ok(ca.mesh("trust/audit", method="GET"))
        assert "revoke" in json.dumps(audit).lower() or "forbidden" in json.dumps(audit).lower()
        c_search = assert_api_ok(cc.context("search", payload={"sourceIds": ["c-pub"], "query": "authorized benchmark"}))
        assert "99.1%" in json.dumps(c_search)


@register_test("T4-14", "T4-14", 4, "scenarios", "Sudden site layout redesign self-healing, selector relocation & Runtime Learn fallback")
def _test_t4_14(ctx: Any) -> None:
    v1_html = fixture_text("html/layout_v1.html")
    v2_html = fixture_text("html/layout_v2_redesigned.html")
    schema_path = ctx.env.root / "catalog_schema.json"
    schema_path.write_text(
        json.dumps(
            {
                "baseSelector": ".product-card",
                "fields": [
                    {"name": "title", "selector": "h2.title", "type": "text"},
                    {"name": "price", "selector": "span.price", "type": "text"},
                    {"name": "shipping", "selector": "span.shipping", "type": "text"},
                ],
            }
        ),
        encoding="utf-8",
    )
    cfg = ctx.env.write_config({"cache": {"enabled": True, "dir": str(ctx.env.data_dir)}})

    with MockOriginServer() as origin:
        origin.add_route("/catalog", body=v1_html, etag='"v1"')

        # Phase 1: Learn selectors on v1 via `pagesift extract`
        r1 = ctx.env.run_cli(
            ["extract", "--schema", str(schema_path), "--engine", "http", "--allow-cidr", "127.0.0.0/8", origin.url("/catalog")],
            use_config=True,
            config_path=cfg,
            timeout=ctx.timeout,
        )
        assert_cli_exit(r1, 0)
        ex1 = json.loads(r1.stdout.strip().splitlines()[0])
        assert ex1["success"] is True and "$49.99" in json.dumps(ex1["extract"])

        # Phase 2: Sudden layout redesign to v2 (CSS classes changed & shipping precedes price)
        origin.add_route("/catalog", body=v2_html, etag='"v2"')
        r2 = ctx.env.run_cli(
            ["extract", "--schema", str(schema_path), "--engine", "http", "--allow-cidr", "127.0.0.0/8", origin.url("/catalog")],
            use_config=True,
            config_path=cfg,
            timeout=ctx.timeout,
        )
        assert_cli_exit(r2, 0)
        ex2 = json.loads(r2.stdout.strip().splitlines()[0])
        assert ex2["success"] is True
        ex2_items = ex2.get("extract") or []
        assert any(isinstance(it, dict) and "$49.99" in str(it.get("price", "")) for it in ex2_items), (
            f"Relocated extraction misbound price on redesigned layout: {ex2}"
        )

        # Phase 3: Loop + Runtime Learn fallback on redesigned site
        with ServeProcess(data_dir=ctx.env.data_dir, config_path=cfg, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
            cli = srv.client(timeout=ctx.timeout)
            rt = assert_api_ok(
                cli.runtime(
                    "learn/fallback",
                    payload={"url": origin.url("/catalog"), "previousSelector": ".product-card span.price", "mode": "Assisted"},
                )
            )
            assert rt.get("relocated") is True or rt.get("replanned") is True


@register_test("T4-15", "T4-15", 4, "scenarios", "Node.js remote CDP SPA rendering -> Context ingest -> Resolve check + SSRF guard")
def _test_t4_15(ctx: Any) -> None:
    spa_fin = (
        "<!DOCTYPE html><html><head><title>Dynamic Portal</title></head><body>"
        "<div id='app'>Loading...</div>"
        "<script>document.getElementById('app').innerHTML="
        "'<h1>Q4 Cloud Revenue</h1><p>Verified Q4 cloud revenue reached $240M (+25% YoY).</p>';</script>"
        "</body></html>"
    )
    with MockOriginServer() as origin, MockCdpServer() as cdp:
        origin.add_route("/spa-fin", body=spa_fin)
        cdp.link_origin(origin)

        # 1. Node.js remote CDP SPA render
        nd_scrape = run_node_probe(
            "scrape",
            config={"browserRemote": cdp.ws_url, "allowPrivateNetwork": True},
            args={"url": origin.url("/spa-fin"), "options": {"engine": "browser", "formats": ["markdown"]}},
            timeout=ctx.timeout,
        )
        scraped = _assert_probe_ok(nd_scrape, label="node browserRemote SPA")
        rendered_md = scraped.get("markdown") or ""
        assert "Q4 Cloud Revenue" in rendered_md and "$240M" in rendered_md
        assert scraped.get("metadata", {}).get("pagesift", {}).get("engine") == "browser"

        # 2. Feed rendered SPA DOM into Node Context + Resolve
        nd_ctx = _assert_probe_ok(
            run_node_probe(
                "context",
                config={"storePath": str(ctx.env.root / "node_ctx_store"), "allowPrivateNetwork": True},
                args={"action": "pack", "query": "Q4 cloud revenue", "documents": [{"url": origin.url("/spa-fin"), "markdown": rendered_md}]},
                timeout=ctx.timeout,
            ),
            label="node context pack",
        )
        assert nd_ctx.get("success") is True and "$240M" in json.dumps(nd_ctx)

        nd_res = _assert_probe_ok(
            run_node_probe(
                "resolve",
                config={"storePath": str(ctx.env.root / "node_ctx_store"), "allowPrivateNetwork": True},
                args={
                    "action": "check",
                    "claims": ["Verified Q4 cloud revenue reached $240M"],
                    "documents": [{"url": origin.url("/spa-fin"), "markdown": rendered_md}],
                },
                timeout=ctx.timeout,
            ),
            label="node resolve check",
        )
        assert _extract_conclusion_state(nd_res).lower() == "supported"

        # 3. SSRF & invalid scheme rejection on remote CDP & metadata endpoint
        nd_scheme = run_node_probe(
            "scrape",
            config={"browserRemote": "ftp://127.0.0.1:9222/devtools/browser/1"},
            args={"url": "https://example.com", "options": {"engine": "browser"}},
            timeout=ctx.timeout,
        )
        assert nd_scheme.returncode == 0 and nd_scheme.ok is False
        assert nd_scheme.error_code == "INVALID_REQUEST"
        assert "unknown" not in (nd_scheme.error_message or "").lower()

        nd_ssrf_http = run_node_probe(
            "scrape",
            config={"allowPrivateNetwork": False},
            args={"url": "http://169.254.169.254/latest/meta-data/", "options": {"engine": "http"}},
            timeout=ctx.timeout,
        )
        assert nd_ssrf_http.returncode == 0 and nd_ssrf_http.ok is False
        assert nd_ssrf_http.error_code == "SSRF_BLOCKED"

        nd_ssrf_ws = run_node_probe(
            "scrape",
            config={"browserRemote": "ws://169.254.169.254/devtools/browser/1", "allowPrivateNetwork": False},
            args={"url": "https://example.com", "options": {"engine": "browser", "timeout": 1500}},
            timeout=ctx.timeout,
        )
        assert nd_ssrf_ws.returncode == 0 and nd_ssrf_ws.ok is False
        assert nd_ssrf_ws.error_code in ("SSRF_BLOCKED", "INVALID_REQUEST"), (
            f"Expected SSRF_BLOCKED or INVALID_REQUEST for private browserRemote, "
            f"got {nd_ssrf_ws.error_code!r}: {nd_ssrf_ws.error_message}"
        )
        assert "unknown" not in (nd_ssrf_ws.error_message or "").lower()


@register_test("T4-16", "T4-16", 4, "scenarios", "Uncertainty propagation (Compute) & observational vs RCT causality guard (Resolve + EX-04)")
def _test_t4_16(ctx: Any) -> None:
    ds = _build_observational_vs_rct_datasets()
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)

        # 1. Propagate ±sigma uncertainty via Compute Calc/Learn
        obs_calc = assert_api_ok(
            cli.compute(
                "calc",
                payload={
                    "op": "mean_with_uncertainty",
                    "samples": [{"value": v, "sigma": s} for v, s in ds["observational"]["samples"]],
                },
            )
        )
        assert_close(_find_number(obs_calc, {"mean", "value"}) or 0.0, ds["observational"]["expected_mean"], rel_tol=1e-6, label="obs_mean")
        assert_close(_find_number(obs_calc, {"sigma", "uncertainty", "errorBound"}) or 0.0, ds["observational"]["expected_sigma"], rel_tol=1e-5, label="obs_sigma")
        assert_no_excluded_leak(obs_calc, "EX-04_world")

        rct_calc = assert_api_ok(
            cli.compute(
                "calc",
                payload={
                    "op": "treatment_effect_with_uncertainty",
                    "treatment": [{"value": v, "sigma": s} for v, s in ds["rct"]["treatment"]],
                    "control": [{"value": v, "sigma": s} for v, s in ds["rct"]["control"]],
                },
            )
        )
        assert_close(_find_number(rct_calc, {"ate", "mean", "value"}) or 0.0, ds["rct"]["expected_ate"], rel_tol=1e-6, label="rct_ate")
        assert_close(_find_number(rct_calc, {"sigma", "uncertainty", "errorBound"}) or 0.0, ds["rct"]["expected_ate_sigma"], rel_tol=1e-5, label="rct_ate_sigma")

        # 2. Causality conservativeness guard in Resolve
        obs_chk = assert_api_ok(
            cli.resolve(
                "check",
                payload={
                    "claims": [ds["observational"]["causal_claim"]],
                    "documents": [{"url": "https://study.local/obs", "markdown": ds["observational"]["text"]}],
                },
            )
        )
        assert _extract_conclusion_state(obs_chk).lower() == "causalunidentifiable"

        rct_chk = assert_api_ok(
            cli.resolve(
                "check",
                payload={
                    "claims": [ds["rct"]["causal_claim"]],
                    "documents": [{"url": "https://study.local/rct", "markdown": ds["rct"]["text"]}],
                },
            )
        )
        assert _extract_conclusion_state(rct_chk).lower() == "supported"


@register_test("T4-17", "T4-17", 4, "scenarios", "Lightweight single-page embedded CLI isolation (lazy load, zero cluster listeners, bounded footprint)")
def _test_t4_17(ctx: Any) -> None:
    sample_html = fixture_path("html/rich_dom.html")
    # 1. Repeated lightweight CLI convert invocations
    durations_ms: list[float] = []
    for _ in range(10):
        res = ctx.env.run_cli(["convert", str(sample_html)], timeout=ctx.timeout)
        assert_cli_exit(res, 0)
        assert "Quarterly Performance Overview" in res.stdout
        assert_no_gpu_used(res.stdout + "\n" + res.stderr)
        durations_ms.append(res.duration_ms)
    median_ms = sorted(durations_ms)[len(durations_ms) // 2]
    assert median_ms < 2500.0, f"Single-page CLI convert median too slow ({median_ms:.1f} ms)"

    # 2. Single-page HTTP scrape works cleanly without cluster/mesh overhead
    with MockOriginServer() as origin:
        origin.add_route("/page", body=fixture_bytes("html/rich_dom.html"))
        s_res = ctx.env.run_cli(
            ["scrape", origin.url("/page"), "--engine", "http", "--allow-cidr", "127.0.0.0/8", "--format", "json"],
            timeout=ctx.timeout,
        )
        assert_cli_exit(s_res, 0)
        data = json.loads(s_res.stdout)
        assert data.get("success") is True and "Quarterly Performance Overview" in data["data"]["markdown"]

    # 3. Diagnose JSON + standalone serve opens only 1 HTTP listening port and bounded RSS
    diag = ctx.env.run_cli(["diagnose", "--json"], timeout=ctx.timeout)
    assert_cli_exit(diag, 0)
    assert_no_gpu_used(diag.stdout + "\n" + diag.stderr)
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, role="standalone") as solo:
        assert solo.pid is not None
        ports = listening_ports(solo.pid)
        assert len(ports) == 1 and solo.port in ports, f"Expected single HTTP port in standalone mode, got {ports}"
        st = proc_status(solo.pid)
        assert st["rss_bytes"] < 512 * 1024 * 1024, f"Standalone idle RSS unexpectedly bloated: {st}"


@register_test("T4-18", "T4-18", 4, "scenarios", "Reproducible offline `pagesift bench` pipeline & 1.8-2.0 benchmark traceability audit")
def _test_t4_18(ctx: Any) -> None:
    # 1. Run real `pagesift bench` on deterministic local snapshot dataset under R4 isolation
    ds_dir = ctx.env.root / "bench_dataset"
    snaps = ds_dir / "snapshots"
    snaps.mkdir(parents=True, exist_ok=True)
    out_jsonl = ctx.env.root / "bench_out.jsonl"

    rows = [
        {
            "id": "b1",
            "url": "https://bench.local/p1",
            "truth_text": "Quarterly Revenue Exceeded Expectations Across All Regions\nNet operating margin rose to twenty eight percent year over year",
            "lie_text": "Privacy Policy Cookie Preferences Copyright Footer Navigation",
            "html": (
                "<html><body><nav>Privacy Policy Cookie Preferences</nav>"
                "<main><h1>Report</h1><p>Quarterly Revenue Exceeded Expectations Across All Regions.</p>"
                "<p>Net operating margin rose to twenty eight percent year over year.</p></main>"
                "<footer>Copyright Footer Navigation</footer></body></html>"
            ),
        },
        {
            "id": "b2",
            "url": "https://bench.local/p2",
            "truth_text": "Deterministic Incremental Graph Sync Preserves Evidence Lineage\nContextPack retains table headers within strict token budgets",
            "lie_text": "Subscribe Newsletter Terms Of Service Advertisement",
            "html": (
                "<html><body><header>Subscribe Newsletter Terms Of Service</header>"
                "<article><h1>Sync</h1><p>Deterministic Incremental Graph Sync Preserves Evidence Lineage.</p>"
                "<p>ContextPack retains table headers within strict token budgets.</p></article>"
                "<aside>Advertisement</aside></body></html>"
            ),
        },
    ]
    with (ds_dir / "1-0-0.csv").open("w", encoding="utf-8", newline="") as f, (snaps / "meta.jsonl").open("w", encoding="utf-8") as mf:
        w = csv.DictWriter(f, fieldnames=["id", "url", "truth_text", "lie_text"])
        w.writeheader()
        for r in rows:
            w.writerow({k: r[k] for k in ("id", "url", "truth_text", "lie_text")})
            (snaps / f"{r['id']}.html").write_text(r["html"], encoding="utf-8")
            mf.write(json.dumps({"id": r["id"], "final_url": r["url"], "content_type": "text/html", "error": None}) + "\n")

    b_res = ctx.env.run_cli(["bench", str(ds_dir), "--runs", "2", "--out", str(out_jsonl)], timeout=ctx.timeout)
    assert_cli_exit(b_res, 0)
    assert_no_gpu_used(b_res.stdout + "\n" + b_res.stderr)
    assert out_jsonl.is_file()
    out_lines = [json.loads(line) for line in out_jsonl.read_text(encoding="utf-8").splitlines() if line.strip()]
    assert len(out_lines) == 2 and all(it.get("found") is True for it in out_lines), f"Unexpected bench output: {out_lines}"

    # 2. Verify docs/benchmarks.md & 4-lang READMEs document 1.8 Mesh / 1.9 Compute / 2.0 Runtime benchmarks with directions
    bm_path = REPO_ROOT / "docs" / "benchmarks.md"
    assert bm_path.is_file(), "Missing docs/benchmarks.md"
    bm_text = bm_path.read_text(encoding="utf-8")
    bm_lower = bm_text.lower()
    for required in ("1.8", "mesh", "compute", "runtime"):
        assert required in bm_lower, f"docs/benchmarks.md missing {required!r} benchmark coverage"
    assert ("↑" in bm_text or "higher is better" in bm_lower) and ("↓" in bm_text or "lower is better" in bm_lower), (
        "docs/benchmarks.md must specify metric direction (↑/↓)"
    )

    readme_en = (REPO_ROOT / "README.md").read_text(encoding="utf-8")
    assert "docs/benchmarks.md" in readme_en and ("↑" in readme_en or "↓" in readme_en), (
        "README.md performance section must link docs/benchmarks.md with metric directions"
    )


@register_test("T4-19", "T4-19", 4, "scenarios", "High-stress malformed mixed-format durability & bounded RSS stability")
def _test_t4_19(ctx: Any) -> None:
    valid_pdf = fixture_bytes("docs/valid_2page.pdf")
    valid_docx = fixture_bytes("docs/valid_minimal.docx")
    rich_html = fixture_bytes("html/rich_dom.html")
    trunc_utf8 = fixture_bytes("html/truncated_utf8.bin")
    nested_html = fixture_bytes("html/nested_1000.html")
    corrupt_pdf = fixture_bytes("docs/corrupt_xref.pdf")
    zip_bomb_docx = fixture_bytes("docs/zip_bomb_meta.docx")
    zstd_bomb = fixture_bytes("docs/zstd_bomb.zst")
    zstd_corrupt = fixture_bytes("docs/zstd_corrupt.zst")

    duration_s = min(max(6.0, ctx.timeout * 0.25), 15.0)
    concurrency = 32

    with MockOriginServer() as origin, ServeProcess(
        data_dir=ctx.env.data_dir,
        bin_path=ctx.bin_path,
        allow_cidrs=["127.0.0.0/8"],
        no_cache=True,
        extra_args=["--no-politeness"],
    ) as srv:
        origin.add_route("/rich", body=rich_html)
        cli0 = srv.client(timeout=ctx.timeout)
        base_pdf = assert_api_ok(cli0.parse_multipart(valid_pdf, filename="base.pdf", content_type="application/pdf"))
        base_pdf_hash = hashlib.sha256(base_pdf["data"]["markdown"].encode("utf-8")).hexdigest()
        base_html = assert_api_ok(cli0.scrape(origin.url("/rich"), formats=["markdown"]))
        base_html_hash = hashlib.sha256(base_html["data"]["markdown"].encode("utf-8")).hexdigest()

        assert srv.pid is not None
        rss_start = proc_status(srv.pid)["rss_bytes"]
        rss_samples: list[int] = [rss_start]
        errors: list[str] = []
        valid_checked = 0
        malformed_checked = 0
        lock = threading.Lock()
        stop_at = time.monotonic() + duration_s

        def worker(wid: int) -> None:
            nonlocal valid_checked, malformed_checked
            c = srv.client(timeout=min(10.0, ctx.timeout * 0.5))
            step = wid
            while time.monotonic() < stop_at:
                kind = step % 9
                step += 1
                try:
                    if kind == 0:
                        r = c.parse_multipart(valid_pdf, filename="ok.pdf", content_type="application/pdf")
                        b = assert_api_ok(r)
                        h = hashlib.sha256(b["data"]["markdown"].encode("utf-8")).hexdigest()
                        if h != base_pdf_hash:
                            raise AssertionError("PDF hash mismatch under stress")
                        with lock:
                            valid_checked += 1
                    elif kind == 1:
                        r = c.scrape(origin.url("/rich"), formats=["markdown"])
                        b = assert_api_ok(r)
                        h = hashlib.sha256(b["data"]["markdown"].encode("utf-8")).hexdigest()
                        if h != base_html_hash:
                            raise AssertionError("HTML hash mismatch under stress")
                        with lock:
                            valid_checked += 1
                    elif kind == 2:
                        r = c.parse_multipart(valid_docx, filename="ok.docx", content_type="application/vnd.openxmlformats-officedocument.wordprocessingml.document")
                        assert_api_ok(r)
                        with lock:
                            valid_checked += 1
                    elif kind == 3:
                        r = c.parse_multipart(corrupt_pdf, filename="bad.pdf", content_type="application/pdf")
                        if not (400 <= r.status < 500):
                            raise AssertionError(f"corrupt_xref.pdf expected 4xx, got {r.status}")
                        with lock:
                            malformed_checked += 1
                    elif kind == 4:
                        r = c.parse_multipart(zip_bomb_docx, filename="bomb.docx", content_type="application/vnd.openxmlformats-officedocument.wordprocessingml.document")
                        if not (400 <= r.status < 500):
                            raise AssertionError(f"zip_bomb_meta.docx expected 4xx, got {r.status}")
                        with lock:
                            malformed_checked += 1
                    elif kind == 5:
                        r = c.parse_multipart(zstd_bomb, filename="bomb.zst", content_type="application/zstd")
                        if not (400 <= r.status < 500):
                            raise AssertionError(f"zstd_bomb.zst expected 4xx, got {r.status}")
                        with lock:
                            malformed_checked += 1
                    elif kind == 6:
                        r = c.parse_multipart(zstd_corrupt, filename="corrupt.zst", content_type="application/zstd")
                        if not (400 <= r.status < 500):
                            raise AssertionError(f"zstd_corrupt.zst expected 4xx, got {r.status}")
                        with lock:
                            malformed_checked += 1
                    elif kind == 7:
                        r = c.parse_multipart(trunc_utf8, filename="trunc.html", content_type="text/html")
                        if r.status >= 500:
                            raise AssertionError(f"truncated_utf8.bin caused 5xx: {r.status}")
                        with lock:
                            malformed_checked += 1
                    else:
                        r = c.parse_multipart(nested_html, filename="nested.html", content_type="text/html")
                        if r.status >= 500:
                            raise AssertionError(f"nested_1000.html caused 5xx: {r.status}")
                        with lock:
                            malformed_checked += 1
                except Exception as exc:
                    with lock:
                        if len(errors) < 10:
                            errors.append(f"w{wid}/k{kind}: {exc}")

        with concurrent.futures.ThreadPoolExecutor(max_workers=concurrency) as pool:
            futs = [pool.submit(worker, i) for i in range(concurrency)]
            while any(not f.done() for f in futs):
                time.sleep(0.5)
                if srv.pid is not None:
                    rss_samples.append(proc_status(srv.pid)["rss_bytes"])
            for f in futs:
                f.result()

        hz = cli0.healthz()
        assert hz.status == 200 and hz.text.strip() == "ok"
        assert not errors, f"Stress errors encountered: {errors}"
        assert valid_checked >= 20 and malformed_checked >= 20
        rss_end = proc_status(srv.pid)["rss_bytes"]
        rss_peak = max(rss_samples)
        assert rss_peak < 768 * 1024 * 1024, f"Peak RSS exceeded 768 MiB: peak={rss_peak}, end={rss_end}"


@register_test("T4-20", "T4-20", 4, "scenarios", "Pre-release compliance gates, 4-lang README & exclusion audit, and remote cleanup (--infra-live gated)")
def _test_t4_20(ctx: Any) -> None:
    failures: list[str] = []
    gate_env = _r4_masked_path_env(ctx.env.root)

    # 1. Run lightweight read-only repository gates
    gate_cmds: list[tuple[str, list[str]]] = [
        ("check_readme", [sys.executable, "-I", "scripts/check_readme.py", "--release"]),
        ("check_links", ["bash", "scripts/check_links.sh"]),
        ("check_release_1.8.0", [sys.executable, "-I", "scripts/check_release.py", "--tag", "v1.8.0"]),
        ("check_literals", ["bash", "scripts/check_literals.sh"]),
        ("check_file_length", ["bash", "scripts/check_file_length.sh"]),
        ("check_wall_clock", [sys.executable, "-I", "scripts/check_wall_clock.py"]),
        ("check_workflows", [sys.executable, "-I", "scripts/check_workflows.py"]),
        ("publish_crates_dry_run", [sys.executable, "scripts/publish_crates.py", "--dry-run"]),
    ]
    gate_timeout = max(15.0, min(30.0, ctx.timeout * 0.5))
    for label, cmd in gate_cmds:
        try:
            proc = subprocess.run(
                cmd,
                capture_output=True,
                text=True,
                cwd=str(REPO_ROOT),
                env=gate_env,
                timeout=gate_timeout,
            )
        except subprocess.TimeoutExpired:
            failures.append(f"{label} timed out after {gate_timeout:.1f}s")
            continue
        if proc.returncode != 0:
            failures.append(f"{label} exited {proc.returncode}: {(proc.stderr or proc.stdout).strip()[:240]}")

    # 2. Verify private/local-only files are excluded from git tracking
    tracked = subprocess.run(
        ["git", "ls-files"],
        capture_output=True,
        text=True,
        cwd=str(REPO_ROOT),
        env=gate_env,
        timeout=10.0,
    )
    assert tracked.returncode == 0
    tracked_lines = set(tracked.stdout.splitlines())
    for forbidden_path in ("AGENTS.md", "CLAUDE.md"):
        if forbidden_path in tracked_lines:
            failures.append(f"Forbidden file tracked in git: {forbidden_path}")
    if any(p.startswith("tasks/") for p in tracked_lines):
        failures.append("Private tasks/ directory tracked in git")

    # 3. Verify 4-lang READMEs keep sponsors, include visualization, target 1.8.0, and obey EX-05_docs
    for rel in ("README.md", "docs/README.zh-CN.md", "docs/README.ja.md", "docs/README.es.md"):
        p = REPO_ROOT / rel
        txt = p.read_text(encoding="utf-8")
        if "<!-- section: sponsors -->" not in txt or "proxy-seller.com" not in txt:
            failures.append(f"{rel}: missing sponsors section/link")
        if "```mermaid" not in txt and "<svg" not in txt and "chart" not in txt.lower():
            failures.append(f"{rel}: missing visualization (mermaid/svg/chart)")
        try:
            assert_no_excluded_leak(txt, "EX-05_docs")
        except AssertionError as exc:
            failures.append(f"{rel}: {exc}")

    # 4. R4 workspace cleanliness check
    ws_ver = tomllib.loads((REPO_ROOT / "Cargo.toml").read_text(encoding="utf-8"))["workspace"]["package"]["version"]
    if ws_ver != "1.8.0":
        failures.append(f"Cargo.toml workspace version is {ws_ver!r}, expected '1.8.0'")

    if ctx.infra_live:
        # Check Colab pool & remote hosts have 0 leftover sessions/containers when --infra-live is passed
        for alias in ("aiseek-main", "aiseek-vps2", "oracle-tokyo", "aiseek-jp"):
            ssh_cmd = ["ssh"]
            if alias == "aiseek-jp":
                ssh_cmd.append("-4")
            ssh_cmd.extend(["-o", "BatchMode=yes", "-o", "ConnectTimeout=5", alias, "docker ps -q --filter name=pagesift-e2e"])
            p = subprocess.run(
                ssh_cmd,
                capture_output=True,
                text=True,
                timeout=10.0,
                env=gate_env,
            )
            if p.returncode == 0 and p.stdout.strip():
                failures.append(f"{alias}: leftover pagesift-e2e containers: {p.stdout.strip()}")

    assert not failures, "Pre-release compliance audit failed:\n  - " + "\n  - ".join(failures)
