"""Milestone E1 opaque-box E2E suite: SPEC-R1-01..04, SPEC-R2-01, SPEC-R5-02A (64 tests + self-tests)."""

from __future__ import annotations

import base64
import concurrent.futures
import json
import math
import os
import re
import shutil
import subprocess
import sys
import threading
import time
import tomllib
import zipfile
from pathlib import Path
from typing import Any

from fixtures import (
    build_simd_boundary_samples,
    build_single_line_large_html,
    fixture_bytes,
    fixture_path,
    fixture_text,
    make_base64_cases,
    make_valid_png_1x1,
    verify_static_fixtures,
)
from harness.api_client import ApiClient, HttpResponse, ServeProcess
from harness.assertions import (
    assert_api_error,
    assert_api_ok,
    assert_cli_exit,
    assert_json_has,
    assert_no_gpu_used,
    register_self_test,
    register_test,
)
from harness.env import (
    REPO_ROOT,
    locate_ffi_lib,
    locate_node_bin,
    locate_py_venv_python,
    proc_status,
    r4_env,
    reserve_tcp_port,
)
from harness.mock_cdp import MockCdpServer
from harness.mock_origin import MockOriginServer, RouteResponse
from probes import PROBES_DIR, ProbeResponse, run_ffi_probe, run_node_probe, run_py_probe


# ---------------------------------------------------------------------------
# Local Helpers
# ---------------------------------------------------------------------------

def _assert_probe_ok(resp: ProbeResponse, *, label: str = "probe") -> Any:
    if not resp.ok or resp.returncode != 0:
        raise AssertionError(
            f"{label} ({resp.binding}) failed: rc={resp.returncode}, "
            f"code={resp.error_code}, type={resp.error_type}, msg={resp.error_message}, "
            f"stderr={resp.raw_stderr[:400]}"
        )
    return resp.result


def _wait_for_job(cli: ApiClient, job_id: str, *, kind: str, timeout: float = 25.0) -> dict[str, Any]:
    deadline = time.monotonic() + timeout
    last_body: dict[str, Any] = {}
    while time.monotonic() < deadline:
        r = cli.job_status(job_id, kind=kind)
        body = assert_api_ok(r)
        last_body = body
        status = str(body.get("status", "")).lower()
        if status in ("completed", "failed", "cancelled"):
            return body
        time.sleep(0.05)
    raise AssertionError(f"Job {kind}/{job_id} did not finish in {timeout}s; last={last_body}")


def _parse_cargo_lock_packages(lock_path: Path) -> dict[str, list[str]]:
    data = tomllib.loads(lock_path.read_text(encoding="utf-8"))
    pkgs: dict[str, list[str]] = {}
    for pkg in data.get("package", []):
        name = str(pkg.get("name", ""))
        ver = str(pkg.get("version", ""))
        if name:
            pkgs.setdefault(name, []).append(ver)
    return pkgs


def _read_yolow_versions(yolow_root: Path) -> dict[str, str]:
    versions: dict[str, str] = {}
    for sub in ("yolow64", "yolowzstd", "yolowdoc", "yolowsyntax"):
        toml_p = yolow_root / sub / "Cargo.toml"
        data = tomllib.loads(toml_p.read_text(encoding="utf-8"))
        versions[sub] = str(data["package"]["version"])
    for sub, crate_names in (
        ("yolowhtml", ("yolowhtml", "yolowhtml-dom")),
        ("yolowpdf", ("yolowpdf", "yolowpdf-ocr", "yolowpdf-gpu", "yolowpdf-infer")),
    ):
        root_toml = tomllib.loads((yolow_root / sub / "Cargo.toml").read_text(encoding="utf-8"))
        ws_ver = str((root_toml.get("workspace") or {}).get("package", {}).get("version", ""))
        for cname in crate_names:
            c_toml = yolow_root / sub / "crates" / cname / "Cargo.toml"
            if c_toml.is_file():
                cd = tomllib.loads(c_toml.read_text(encoding="utf-8"))
                pkg_ver = cd.get("package", {}).get("version")
                versions[cname] = ws_ver if isinstance(pkg_ver, dict) else str(pkg_ver or ws_ver)
    return versions


def _find_any_number(obj: Any, keys: set[str]) -> float | None:
    if isinstance(obj, dict):
        for k, v in obj.items():
            if k in keys and isinstance(v, (int, float)) and not isinstance(v, bool):
                return float(v)
            sub = _find_any_number(v, keys)
            if sub is not None:
                return sub
    elif isinstance(obj, list):
        for item in obj:
            sub = _find_any_number(item, keys)
            if sub is not None:
                return sub
    return None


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
        if isinstance(obj.get("state"), str):
            return obj["state"]
        for v in obj.values():
            if isinstance(v, (dict, list)):
                found = _extract_conclusion_state(v)
                if found:
                    return found
    elif isinstance(obj, list):
        for it in obj:
            found = _extract_conclusion_state(it)
            if found:
                return found
    return ""


# ---------------------------------------------------------------------------
# Suite Self-Tests (--self-test)
# ---------------------------------------------------------------------------

@register_self_test("r1_fixtures_integrity", "Verify deterministic fixtures and on-demand generators")
def _selftest_fixtures(ctx: Any) -> None:
    verify_static_fixtures()

    pdf = fixture_bytes("docs/valid_2page.pdf")
    assert pdf.startswith(b"%PDF-1.4\n") and b"xref\n" in pdf and b"%%EOF" in pdf
    assert b"/Count 2" in pdf and b"PageSift Q3 Revenue Report" in pdf

    docx_p = fixture_path("docs/valid_minimal.docx")
    with zipfile.ZipFile(docx_p, "r") as zf:
        names = set(zf.namelist())
        assert {"[Content_Types].xml", "word/document.xml", "word/media/image1.png"}.issubset(names)

    zst = fixture_bytes("docs/zstd_bomb.zst")
    assert zst[:4] == b"\x28\xb5\x2f\xfd" and zst[4:5] == b"\xe0" and len(zst) == 16

    png = fixture_bytes("docs/valid_1x1.png")
    assert png == make_valid_png_1x1() and png.startswith(b"\x89PNG\r\n\x1a\n")

    b64 = make_base64_cases()
    assert len(b64["invalid_cases"]) >= 4

    large = build_single_line_large_html(size_bytes=512 * 1024, entity_count=1000)
    assert b"\n" not in large and large.count(b"&amp;") == 1000

    simd = build_simd_boundary_samples()
    assert [s[0] for s in simd] == [0, 1, 15, 16, 31, 32, 63, 64, 4095, 4096, 4097]


@register_self_test("r1_probes_protocol", "Verify Python, Node, and FFI probe JSON protocol & R4 guard")
def _selftest_probes(ctx: Any) -> None:
    py_v = run_py_probe("version", timeout=ctx.timeout)
    py_vres = _assert_probe_ok(py_v, label="py version")
    assert py_v.binding == "python" and py_vres["version"]

    py_c = run_py_probe("convert", args={"html": "<h1>Probe</h1><p>Body</p>"}, timeout=ctx.timeout)
    py_cres = _assert_probe_ok(py_c, label="py convert")
    assert "Probe" in (py_cres.get("markdown") or "")

    nd_v = run_node_probe("version", timeout=ctx.timeout)
    nd_vres = _assert_probe_ok(nd_v, label="node version")
    assert nd_v.binding == "node" and nd_vres["version"]

    nd_c = run_node_probe("convert", args={"html": "<h1>Probe</h1><p>Body</p>"}, timeout=ctx.timeout)
    nd_cres = _assert_probe_ok(nd_c, label="node convert")
    assert "Probe" in (nd_cres.get("markdown") or "")

    ffi_v = run_ffi_probe("version", timeout=ctx.timeout)
    if locate_ffi_lib() is None:
        assert ffi_v.returncode == 2
        assert ffi_v.ok is False and ffi_v.error_code == "FFI_LIB_NOT_FOUND"
    else:
        ffi_vres = _assert_probe_ok(ffi_v, label="ffi version")
        assert ffi_v.binding == "ffi" and ffi_vres["version"]

    # Direct invocation with polluted PAGESIFT_CONFIG must overwrite to "" and succeed cleanly.
    polluted_env = dict(os.environ)
    polluted_env["CUDA_VISIBLE_DEVICES"] = ""
    polluted_env["PAGESIFT_GPU"] = "off"
    polluted_env["PAGESIFT_CONFIG"] = "/nonexistent/bad.toml"

    py_bin = locate_py_venv_python()
    assert py_bin is not None, "Python SDK venv not found at benchmarks/venv/bin/python"
    py_polluted = subprocess.run(
        [str(py_bin), str(PROBES_DIR / "py_sdk_probe.py")],
        input=b'{"op":"version"}\n',
        capture_output=True,
        env=polluted_env,
        cwd=str(REPO_ROOT),
        timeout=ctx.timeout,
    )
    assert py_polluted.returncode == 0, (
        f"py_sdk_probe.py failed under polluted PAGESIFT_CONFIG: rc={py_polluted.returncode}, "
        f"stderr={py_polluted.stderr.decode('utf-8', 'replace')[:400]}"
    )
    py_polluted_payload = json.loads(py_polluted.stdout.decode("utf-8", "replace").strip().splitlines()[-1])
    assert py_polluted_payload.get("ok") is True and py_polluted_payload.get("result", {}).get("version"), (
        f"py_sdk_probe.py returned non-ok under polluted PAGESIFT_CONFIG: {py_polluted_payload}"
    )

    py_env_chk = subprocess.run(
        [
            str(py_bin),
            "-c",
            (
                "import io, os, runpy, sys\n"
                "sys.stdin = io.StringIO('{\"op\":\"version\"}\\n')\n"
                "try:\n"
                "    runpy.run_path(sys.argv[1], run_name='__main__')\n"
                "except SystemExit:\n"
                "    pass\n"
                "assert os.environ.get('PAGESIFT_CONFIG') == '', repr(os.environ.get('PAGESIFT_CONFIG'))\n"
            ),
            str(PROBES_DIR / "py_sdk_probe.py"),
        ],
        capture_output=True,
        env=polluted_env,
        cwd=str(REPO_ROOT),
        timeout=ctx.timeout,
    )
    assert py_env_chk.returncode == 0, (
        f"py_sdk_probe.py did not overwrite polluted PAGESIFT_CONFIG to '': "
        f"{py_env_chk.stderr.decode('utf-8', 'replace')[:400]}"
    )

    node_bin = locate_node_bin()
    assert node_bin is not None, "Node.js binary not found on PATH or nvm"
    nd_polluted = subprocess.run(
        [node_bin, str(PROBES_DIR / "node_sdk_probe.mjs")],
        input=b'{"op":"version"}\n',
        capture_output=True,
        env=polluted_env,
        cwd=str(REPO_ROOT),
        timeout=ctx.timeout,
    )
    assert nd_polluted.returncode == 0, (
        f"node_sdk_probe.mjs failed under polluted PAGESIFT_CONFIG: rc={nd_polluted.returncode}, "
        f"stderr={nd_polluted.stderr.decode('utf-8', 'replace')[:400]}"
    )
    nd_polluted_payload = json.loads(nd_polluted.stdout.decode("utf-8", "replace").strip().splitlines()[-1])
    assert nd_polluted_payload.get("ok") is True and nd_polluted_payload.get("result", {}).get("version"), (
        f"node_sdk_probe.mjs returned non-ok under polluted PAGESIFT_CONFIG: {nd_polluted_payload}"
    )

    nd_env_chk = subprocess.run(
        [
            node_bin,
            "--input-type=module",
            "-e",
            (
                "import { pathToFileURL } from 'url';\n"
                "const origExit = process.exit;\n"
                "process.exit = (code = 0) => {\n"
                "  if (process.env.PAGESIFT_CONFIG !== '') {\n"
                "    process.stderr.write('PAGESIFT_CONFIG not cleared: ' + JSON.stringify(process.env.PAGESIFT_CONFIG));\n"
                "    origExit(3);\n"
                "  }\n"
                "  origExit(code);\n"
                "};\n"
                "await import(pathToFileURL(process.argv[1]).href);\n"
            ),
            str(PROBES_DIR / "node_sdk_probe.mjs"),
        ],
        input=b'{"op":"version"}\n',
        capture_output=True,
        env=polluted_env,
        cwd=str(REPO_ROOT),
        timeout=ctx.timeout,
    )
    assert nd_env_chk.returncode == 0, (
        f"node_sdk_probe.mjs did not overwrite polluted PAGESIFT_CONFIG to '': "
        f"rc={nd_env_chk.returncode}, stderr={nd_env_chk.stderr.decode('utf-8', 'replace')[:400]}"
    )


# ---------------------------------------------------------------------------
# Feature 1: SPEC-R1-01 — YOLOW 6-Component Alignment (12 tests)
# ---------------------------------------------------------------------------

@register_test("R1-01-T1-01", "SPEC-R1-01", 1, "yolow", "Verify Cargo.lock aligns all 6 YOLOW components with /home/yolow92/yolow")
def _test_r1_01_t1_01(ctx: Any) -> None:
    yolow_root = Path("/home/yolow92/yolow")
    assert yolow_root.is_dir(), f"Missing YOLOW reference workspace at {yolow_root}"
    expected = _read_yolow_versions(yolow_root)
    lock_pkgs = _parse_cargo_lock_packages(REPO_ROOT / "Cargo.lock")

    mismatches: list[str] = []
    for crate in ("yolow64", "yolowzstd", "yolowdoc", "yolowhtml", "yolowhtml-dom", "yolowpdf", "yolowsyntax"):
        want = expected[crate]
        have = lock_pkgs.get(crate, [])
        if have != [want]:
            mismatches.append(f"{crate}: Cargo.lock={have} != /home/yolow92/yolow={want}")
    assert not mismatches, "YOLOW version alignment mismatch: " + "; ".join(mismatches)


@register_test("R1-01-T1-02", "SPEC-R1-01", 1, "yolow", "Single global allocator pagesift-sys and zero yolow*-sys conflicts in Cargo.lock")
def _test_r1_01_t1_02(ctx: Any) -> None:
    lock_pkgs = _parse_cargo_lock_packages(REPO_ROOT / "Cargo.lock")
    for forbidden in ("yolowpdf-sys", "yolowhtml-sys"):
        assert forbidden not in lock_pkgs, f"Forbidden native sys crate present in Cargo.lock: {forbidden}"

    main_rs = (REPO_ROOT / "crates" / "pagesift" / "src" / "main.rs").read_text(encoding="utf-8")
    assert "#[global_allocator]" in main_rs and "pagesift_sys" in main_rs, (
        "Expected single #[global_allocator] backed by pagesift_sys in crates/pagesift/src/main.rs"
    )
    cargo_files = list((REPO_ROOT / "crates").glob("*/Cargo.toml"))
    for cf in cargo_files:
        txt = cf.read_text(encoding="utf-8")
        assert "yolowpdf-sys" not in txt and "yolowhtml-sys" not in txt, f"Forbidden sys dep in {cf}"


@register_test("R1-01-T1-03", "SPEC-R1-01", 1, "yolow", "Convert rich_dom.html retains table caption, hidden=until-found, <q>, canonical, and fenced code")
def _test_r1_01_t1_03(ctx: Any) -> None:
    rich = fixture_path("html/rich_dom.html")
    res = ctx.env.run_cli(
        ["convert", str(rich), "--base-url", "https://example.com/a/b"],
        timeout=ctx.timeout,
    )
    assert_cli_exit(res, 0)
    md = res.stdout
    for token in (
        "Quarterly Revenue",
        "Hidden Detail Alpha",
        "Verified fact",
        "https://example.com/docs/spec.html",
        "```rust",
        "```python",
        "```sql",
    ):
        assert token in md, f"Missing expected converted content {token!r} in:\n{md}"


@register_test("R1-01-T1-04", "SPEC-R1-01", 1, "yolow", "POST /v2/parse valid_2page.pdf extracts 2 pages, text, and deterministic contentHash")
def _test_r1_01_t1_04(ctx: Any) -> None:
    pdf_bytes = fixture_bytes("docs/valid_2page.pdf")
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        r1 = cli.parse_multipart(pdf_bytes, "report.pdf", content_type="application/pdf")
        b1 = assert_api_ok(r1)
        assert_json_has(b1, "data.markdown", "data.metadata.numPages", "data.metadata.pagesift.contentHash")
        assert b1["data"]["metadata"]["numPages"] == 2
        md = b1["data"]["markdown"]
        assert "PageSift Q3 Revenue Report" in md and "135" in md, f"Unexpected PDF markdown: {md!r}"
        assert "Appendix Notes 2026" in md, f"Missing page 2 text in PDF markdown: {md!r}"

        r2 = cli.parse_multipart(pdf_bytes, "report.pdf", content_type="application/pdf")
        b2 = assert_api_ok(r2)
        assert b1["data"]["metadata"]["pagesift"]["contentHash"] == b2["data"]["metadata"]["pagesift"]["contentHash"]


@register_test("R1-01-T1-05", "SPEC-R1-01", 1, "yolow", "POST /v2/parse valid_minimal.docx extracts heading, table, and embedded PNG attachment")
def _test_r1_01_t1_05(ctx: Any) -> None:
    docx_bytes = fixture_bytes("docs/valid_minimal.docx")
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        r = cli.parse_multipart(
            docx_bytes,
            "minimal.docx",
            options={"exportImages": True},
            content_type="application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        )
        body = assert_api_ok(r)
        assert_json_has(body, "data.markdown")
        md = body["data"]["markdown"]
        for tok in ("Executive Summary", "4200", "Margin", "28.5%"):
            assert tok in md, f"Missing DOCX text {tok!r} in:\n{md}"
        atts = body["data"].get("attachments") or []
        assert len(atts) >= 1, f"Expected embedded DOCX image attachment, got: {body['data']}"


@register_test("R1-01-T1-06", "SPEC-R1-01", 1, "yolow", "Base64 image attach byte-identical PNG & Store Zstd cache hit across serve restart")
def _test_r1_01_t1_06(ctx: Any) -> None:
    png_bytes = fixture_bytes("docs/valid_1x1.png")
    emb_html = fixture_bytes("html/embedded_images.html")
    with MockOriginServer() as origin:
        origin.add_route("/embedded_images.html", body=emb_html)
        origin.add_route("/assets/pixel.png", body=png_bytes, content_type="image/png")

        res = ctx.env.run_cli(
            [
                "scrape",
                origin.url("/embedded_images.html"),
                "--format",
                "json",
                "--image-assets",
                "attach",
                "--allow-cidr",
                "127.0.0.0/8",
            ],
            timeout=ctx.timeout,
        )
        assert_cli_exit(res, 0)
        payload = json.loads(res.stdout)
        atts = payload["data"].get("attachments") or []
        assert atts, f"Expected attached base64 image assets, got: {payload}"
        decoded = [base64.b64decode(a["data"]) for a in atts if a.get("data")]
        assert png_bytes in decoded, "Expected decoded attached PNG to match valid_1x1.png byte-for-byte"

        # Now verify Store persistence across serve restart (maxAge > 0 serves cached contentHash).
        with ctx.new_env(prefix="ps_store_rt_") as env2:
            with ServeProcess(data_dir=env2.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
                cli = srv.client(timeout=ctx.timeout)
                r1 = cli.scrape(origin.url("/embedded_images.html"), maxAge=0)
                b1 = assert_api_ok(r1)
                h1 = b1["data"]["metadata"]["pagesift"]["contentHash"]
                hits_before = origin.request_count("/embedded_images.html")

                srv.restart()
                # Change route on origin to 404 to prove restart serves from Zstd-compressed Store!
                origin.add_route("/embedded_images.html", status=404, body=b"gone")
                r2 = cli.scrape(origin.url("/embedded_images.html"), maxAge=3600000)
                b2 = assert_api_ok(r2)
                assert b2["data"]["metadata"]["pagesift"]["contentHash"] == h1
                assert origin.request_count("/embedded_images.html") == hits_before


@register_test("R1-01-T2-01", "SPEC-R1-01", 2, "yolow", "Convert truncated_utf8.bin exits 0 with warning and valid UTF-8 output")
def _test_r1_01_t2_01(ctx: Any) -> None:
    trunc = fixture_path("html/truncated_utf8.bin")
    res = ctx.env.run_cli(["convert", str(trunc)], timeout=ctx.timeout)
    assert_cli_exit(res, 0)
    assert "测试正文内容" in res.stdout, f"Expected preserved UTF-8 content, got: {res.stdout!r}"
    # Must encode cleanly as UTF-8 without surrogate errors
    res.stdout.encode("utf-8", errors="strict")
    assert "warning" in res.stderr.lower() or len(res.stderr) > 0, (
        f"Expected decoding warning on stderr for truncated UTF-8, got stderr={res.stderr!r}"
    )


@register_test("R1-01-T2-02", "SPEC-R1-01", 2, "yolow", "POST /v2/parse rejects zstd_bomb.zst (64 GiB header) cleanly with bounded RSS")
def _test_r1_01_t2_02(ctx: Any) -> None:
    bomb = fixture_bytes("docs/zstd_bomb.zst")
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        assert srv.pid is not None
        rss_before = proc_status(srv.pid)["rss_bytes"]
        r = cli.parse_multipart(bomb, "bomb.zst", content_type="application/zstd")
        assert 400 <= r.status < 500, f"Expected 4xx rejection on zstd_bomb.zst, got {r.status}: {r.text[:400]}"
        assert isinstance(r.json_body, dict) and r.json_body.get("success") is False and r.json_body.get("code")
        rss_after = proc_status(srv.pid)["rss_bytes"]
        assert (rss_after - rss_before) < 32 * 1024 * 1024, f"RSS spiked by {rss_after - rss_before} bytes"
        assert cli.healthz().status == 200


@register_test("R1-01-T2-03", "SPEC-R1-01", 2, "yolow", "Malformed Base64 data URIs in HTML handled without panic; valid assets survive")
def _test_r1_01_t2_03(ctx: Any) -> None:
    cases = make_base64_cases()
    valid_png = make_valid_png_1x1()
    imgs = "".join(
        f'<img src="data:image/png;base64,{c["input"]}" alt="{c["name"]}">'
        for c in cases["invalid_cases"]
    )
    html = (
        f"<html><head><title>BadB64</title></head><body><main><h1>Article</h1>"
        f"<p>Valid body text remains intact despite malformed embedded data URI images.</p>"
        f'<img src="/assets/pixel.png" alt="ValidHttpPng">'
        f'<img src="data:image/png;base64,{cases["valid_png_b64"]}" alt="ok">'
        f"{imgs}</main></body></html>"
    )
    with MockOriginServer() as origin:
        origin.add_route("/badb64.html", body=html)
        origin.add_route("/assets/pixel.png", body=valid_png, content_type="image/png")
        res = ctx.env.run_cli(
            ["scrape", origin.url("/badb64.html"), "--format", "json", "--image-assets", "attach", "--allow-cidr", "127.0.0.0/8"],
            timeout=ctx.timeout,
        )
        assert_cli_exit(res, 0)
        payload = json.loads(res.stdout)
        assert payload["success"] is True
        assert "Valid body text remains intact" in payload["data"]["markdown"]
        atts = payload["data"].get("attachments") or []
        assert any(base64.b64decode(a["data"]) == valid_png for a in atts if a.get("data")), (
            f"Expected valid PNG attachment to survive alongside malformed data URIs, got: {atts}"
        )


@register_test("R1-01-T2-04", "SPEC-R1-01", 2, "yolow", "nested_1000.html, corrupt_xref.pdf, and zip_bomb_meta.docx handled safely with bounded RSS")
def _test_r1_01_t2_04(ctx: Any) -> None:
    nested = fixture_bytes("html/nested_1000.html")
    bad_pdf = fixture_bytes("docs/corrupt_xref.pdf")
    zip_bomb = fixture_bytes("docs/zip_bomb_meta.docx")

    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        assert srv.pid is not None
        rss_before = proc_status(srv.pid)["rss_bytes"]

        r_nest = cli.parse_multipart(nested, "nested.html", content_type="text/html")
        assert r_nest.status in (200, 400, 413, 422), f"Unexpected nested status {r_nest.status}"
        if r_nest.status == 200:
            assert "Deep leaf content" in (r_nest.json_body or {}).get("data", {}).get("markdown", "")

        r_pdf = cli.parse_multipart(bad_pdf, "bad.pdf", content_type="application/pdf")
        assert r_pdf.status in (200, 400, 422, 502), f"Unexpected corrupt pdf status {r_pdf.status}: {r_pdf.text[:300]}"
        assert isinstance(r_pdf.json_body, dict)

        r_zb = cli.parse_multipart(
            zip_bomb,
            "bomb.docx",
            content_type="application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        )
        assert r_zb.status in (200, 400, 413, 422), f"Unexpected zip_bomb status {r_zb.status}"
        rss_after = proc_status(srv.pid)["rss_bytes"]
        assert (rss_after - rss_before) < 64 * 1024 * 1024, f"RSS spike too large: {rss_after - rss_before}"
        assert cli.healthz().status == 200


@register_test("R1-01-T2-05", "SPEC-R1-01", 2, "yolow", "64 concurrent mixed-format parse/scrape requests match baseline hashes with 0 500s")
def _test_r1_01_t2_05(ctx: Any) -> None:
    pdf_b = fixture_bytes("docs/valid_2page.pdf")
    docx_b = fixture_bytes("docs/valid_minimal.docx")
    html_b = fixture_bytes("html/rich_dom.html")

    with MockOriginServer() as origin:
        origin.add_route("/page", body=html_b)
        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"], no_cache=True) as srv:
            cli = srv.client(timeout=ctx.timeout)

            def do_kind(kind: str) -> str:
                if kind == "pdf":
                    resp = cli.parse_multipart(pdf_b, "a.pdf", content_type="application/pdf")
                elif kind == "docx":
                    resp = cli.parse_multipart(
                        docx_b,
                        "a.docx",
                        content_type="application/vnd.openxmlformats-officedocument.wordprocessingml.document",
                    )
                elif kind == "html":
                    resp = cli.parse_multipart(html_b, "a.html", content_type="text/html")
                else:
                    resp = cli.scrape(origin.url("/page"), maxAge=0)
                b = assert_api_ok(resp)
                return str(b["data"]["metadata"]["pagesift"]["contentHash"])

            baseline = {k: do_kind(k) for k in ("pdf", "docx", "html", "scrape")}
            kinds = (["pdf", "docx", "html", "scrape"] * 16)[:64]

            with concurrent.futures.ThreadPoolExecutor(max_workers=16) as pool:
                results = list(pool.map(do_kind, kinds))

            for k, h in zip(kinds, results):
                assert h == baseline[k], f"Hash mismatch under concurrency for {k}: {h} != {baseline[k]}"


@register_test("R1-01-T2-06", "SPEC-R1-01", 2, "yolow", "zstd_corrupt.zst and 0-byte upload return structured JSON error without panic")
def _test_r1_01_t2_06(ctx: Any) -> None:
    corrupt = fixture_bytes("docs/zstd_corrupt.zst")
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        r_c = cli.parse_multipart(corrupt, "corrupt.zst", content_type="application/zstd")
        assert 400 <= r_c.status < 500
        assert isinstance(r_c.json_body, dict) and r_c.json_body.get("success") is False and r_c.json_body.get("code")

        r_e = cli.parse_multipart(b"", "empty.pdf", content_type="application/pdf")
        assert 400 <= r_e.status < 500
        assert isinstance(r_e.json_body, dict) and r_e.json_body.get("success") is False and r_e.json_body.get("code")
        assert cli.healthz().status == 200


# ---------------------------------------------------------------------------
# Feature 2: SPEC-R1-02 — Adaptive Mechanism Harmony (10 tests)
# ---------------------------------------------------------------------------

@register_test("R1-02-T1-01", "SPEC-R1-02", 1, "yolow", "16 concurrent batch/scrape jobs keep server Threads bounded")
def _test_r1_02_t1_01(ctx: Any) -> None:
    with MockOriginServer() as origin:
        for i in range(4):
            origin.add_route(f"/p{i}", body=f"<html><body><h1>Page {i}</h1><p>Content {i}</p></body></html>", delay_ms=20)
        urls = [origin.url(f"/p{i}") for i in range(4)]

        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"], no_cache=True) as srv:
            cli = srv.client(timeout=ctx.timeout)
            assert srv.pid is not None
            peak_threads = 0
            peak_lock = threading.Lock()

            def submit_and_wait(_idx: int) -> None:
                nonlocal peak_threads
                r = cli.batch_scrape(urls, maxConcurrency=4)
                b = assert_api_ok(r)
                st = proc_status(srv.pid)  # type: ignore[arg-type]
                with peak_lock:
                    peak_threads = max(peak_threads, st["threads"])
                done = _wait_for_job(cli, b["id"], kind="batch/scrape", timeout=ctx.timeout)
                assert done["status"] == "completed" and len(done.get("data", [])) == 4

            with concurrent.futures.ThreadPoolExecutor(max_workers=8) as pool:
                list(pool.map(submit_and_wait, range(16)))

            st_after = proc_status(srv.pid)
            with peak_lock:
                peak_threads = max(peak_threads, st_after["threads"])
            assert peak_threads <= 128, f"Thread explosion detected: peak_threads={peak_threads}"


@register_test("R1-02-T1-02", "SPEC-R1-02", 1, "yolow", "Heavy PDF parsing in flight does not starve lightweight HTML /v2/scrape")
def _test_r1_02_t1_02(ctx: Any) -> None:
    pdf_b = fixture_bytes("docs/valid_2page.pdf")
    with MockOriginServer() as origin:
        origin.add_route("/light", body="<html><body><h1>Fast</h1><p>Quick article.</p></body></html>")
        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"], no_cache=True) as srv:
            cli = srv.client(timeout=ctx.timeout)
            with concurrent.futures.ThreadPoolExecutor(max_workers=10) as pool:
                heavy_futs = [
                    pool.submit(cli.parse_multipart, pdf_b, f"h{i}.pdf", content_type="application/pdf")
                    for i in range(8)
                ]
                t0 = time.monotonic()
                light_resp = cli.scrape(origin.url("/light"), maxAge=0)
                light_ms = (time.monotonic() - t0) * 1000.0
                assert_api_ok(light_resp)
                for f in heavy_futs:
                    assert_api_ok(f.result())
            assert light_ms < 5000.0, f"Lightweight scrape starved behind heavy PDFs: {light_ms:.1f}ms"


@register_test("R1-02-T1-03", "SPEC-R1-02", 1, "yolow", "taskset -c 0,1 diagnose --json scales quota_cores/logical & concurrency target down")
def _test_r1_02_t1_03(ctx: Any) -> None:
    if shutil.which("taskset") is None:
        raise AssertionError("taskset binary not available on host")
    r_full = ctx.env.run_cli(["diagnose", "--json"], timeout=ctx.timeout)
    assert_cli_exit(r_full, 0)
    full_d = json.loads(r_full.stdout)

    env = ctx.env.env()
    proc = subprocess.run(
        ["taskset", "-c", "0,1", str(ctx.bin_path), "diagnose", "--json"],
        capture_output=True,
        env=env,
        cwd=str(REPO_ROOT),
        timeout=ctx.timeout,
    )
    assert proc.returncode == 0, f"taskset diagnose failed: {proc.stderr.decode('utf-8', 'replace')}"
    c2_d = json.loads(proc.stdout.decode("utf-8"))
    assert_json_has(c2_d, "cpu.logical", "cpu.worker_cores", "concurrency.global_target")
    assert c2_d["cpu"]["worker_cores"] <= 2 or c2_d["cpu"]["quota_cores"] == 2 or c2_d["cpu"]["logical"] == 2
    assert c2_d["concurrency"]["global_target"] <= full_d["concurrency"]["global_target"]


@register_test("R1-02-T1-04", "SPEC-R1-02", 1, "yolow", "Memory-constrained batch execution completes cleanly without OOM and recovers")
def _test_r1_02_t1_04(ctx: Any) -> None:
    cfg = ctx.env.write_config(
        {
            "fetch": {"max_body_mb": 4},
            "browser": {"min_available_memory_mb": 64},
        }
    )
    with MockOriginServer() as origin:
        origin.add_route("/item", body="<html><body><h1>Item</h1><p>Bounded payload.</p></body></html>")
        with ServeProcess(
            data_dir=ctx.env.data_dir,
            config_path=cfg,
            bin_path=ctx.bin_path,
            allow_cidrs=["127.0.0.0/8"],
        ) as srv:
            cli = srv.client(timeout=ctx.timeout)
            r = cli.batch_scrape([origin.url("/item")] * 6, maxConcurrency=3)
            b = assert_api_ok(r)
            done = _wait_for_job(cli, b["id"], kind="batch/scrape", timeout=ctx.timeout)
            assert done["status"] == "completed" and done["completed"] == 6
            # Recovery probe
            r_rec = cli.scrape(origin.url("/item"), maxAge=0)
            assert_api_ok(r_rec)


@register_test("R1-02-T1-05", "SPEC-R1-02", 1, "yolow", "deadline/timeout=1000 aborts /slow?delay_ms=5000 promptly with 408 TIMEOUT")
def _test_r1_02_t1_05(ctx: Any) -> None:
    with MockOriginServer() as origin:
        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"], no_cache=True) as srv:
            cli = srv.client(timeout=ctx.timeout)
            t0 = time.monotonic()
            r = cli.scrape(origin.url("/slow?delay_ms=5000"), timeout=1000)
            elapsed_ms = (time.monotonic() - t0) * 1000.0
            assert_api_error(r, "TIMEOUT", 408)
            assert elapsed_ms < 3500.0, f"Timeout took too long: {elapsed_ms:.1f}ms"
            assert cli.healthz().status == 200


@register_test("R1-02-T2-01", "SPEC-R1-02", 2, "yolow", "32 concurrent PDF parses under tight memory config avoid SIGKILL/OOM")
def _test_r1_02_t2_01(ctx: Any) -> None:
    pdf_b = fixture_bytes("docs/valid_2page.pdf")
    cfg = ctx.env.write_config({"fetch": {"max_body_mb": 2}})
    with ServeProcess(data_dir=ctx.env.data_dir, config_path=cfg, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)

        def one(_i: int) -> HttpResponse:
            return cli.parse_multipart(pdf_b, f"p{_i}.pdf", content_type="application/pdf")

        with concurrent.futures.ThreadPoolExecutor(max_workers=16) as pool:
            resps = list(pool.map(one, range(32)))

        for resp in resps:
            if resp.status == 200:
                assert_api_ok(resp)
            elif resp.status in (429, 503):
                assert isinstance(resp.json_body, dict) and resp.json_body.get("success") is False
            else:
                raise AssertionError(f"Unexpected status during tight memory burst: {resp.status} {resp.text[:300]}")
        assert cli.healthz().status == 200


@register_test("R1-02-T2-02", "SPEC-R1-02", 2, "yolow", "Single-core taskset -c 0 mixed parse + scrape completes without spin deadlock")
def _test_r1_02_t2_02(ctx: Any) -> None:
    if shutil.which("taskset") is None:
        raise AssertionError("taskset binary not available")
    pdf_p = fixture_path("docs/valid_2page.pdf")
    rich_p = fixture_path("html/rich_dom.html")
    env = ctx.env.env()
    for cmd_args in (
        ["convert", str(rich_p)],
        ["context", "ingest", "--store", str(ctx.env.store_dir), "--file", str(pdf_p), "--file", str(rich_p), "--json"],
    ):
        proc = subprocess.run(
            ["taskset", "-c", "0", str(ctx.bin_path), *cmd_args],
            capture_output=True,
            env=env,
            cwd=str(REPO_ROOT),
            timeout=ctx.timeout,
        )
        assert proc.returncode == 0, f"Single-core {cmd_args} failed: {proc.stderr.decode('utf-8', 'replace')}"


@register_test("R1-02-T2-03", "SPEC-R1-02", 2, "yolow", "Sub-minimum timeout=1 rejected with 400 INVALID_REQUEST; timeout=1000 hits 408 TIMEOUT")
def _test_r1_02_t2_03(ctx: Any) -> None:
    with MockOriginServer() as origin:
        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"], no_cache=True) as srv:
            cli = srv.client(timeout=ctx.timeout)
            r_bad = cli.scrape(origin.url("/slow?delay_ms=100"), timeout=1)
            assert_api_error(r_bad, "INVALID_REQUEST", 400)

            r_to = cli.scrape(origin.url("/slow?delay_ms=3000"), timeout=1000)
            assert_api_error(r_to, "TIMEOUT", 408)


@register_test("R1-02-T2-04", "SPEC-R1-02", 2, "yolow", "Step load 1->32->1 stabilizes Threads/RSS and recovers single-request latency")
def _test_r1_02_t2_04(ctx: Any) -> None:
    with MockOriginServer() as origin:
        origin.add_route("/step", body="<html><body><h1>Step</h1><p>Load recovery.</p></body></html>")
        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"], no_cache=True) as srv:
            cli = srv.client(timeout=ctx.timeout)
            assert srv.pid is not None
            t0 = time.monotonic()
            assert_api_ok(cli.scrape(origin.url("/step"), maxAge=0))
            base_ms = (time.monotonic() - t0) * 1000.0

            with concurrent.futures.ThreadPoolExecutor(max_workers=16) as pool:
                resps = list(pool.map(lambda _i: cli.scrape(origin.url("/step"), maxAge=0), range(32)))
            for r in resps:
                assert_api_ok(r)

            time.sleep(0.3)
            st_post = proc_status(srv.pid)
            t1 = time.monotonic()
            assert_api_ok(cli.scrape(origin.url("/step"), maxAge=0))
            rec_ms = (time.monotonic() - t1) * 1000.0
            assert st_post["threads"] <= 128
            assert rec_ms < max(2000.0, base_ms * 10.0), f"Latency degraded after burst: base={base_ms:.1f}ms post={rec_ms:.1f}ms"


@register_test("R1-02-T2-05", "SPEC-R1-02", 2, "yolow", "Multi-tenant API key fairness: keyA heavy PDF flood does not starve keyB scrape")
def _test_r1_02_t2_05(ctx: Any) -> None:
    pdf_b = fixture_bytes("docs/valid_2page.pdf")
    with MockOriginServer() as origin:
        origin.add_route("/tenant-b", body="<html><body><h1>Tenant B</h1><p>Fairness check.</p></body></html>")
        with ServeProcess(
            data_dir=ctx.env.data_dir,
            bin_path=ctx.bin_path,
            api_keys=["keyA", "keyB"],
            allow_cidrs=["127.0.0.0/8"],
            no_cache=True,
        ) as srv:
            cli_a = srv.client(api_key="keyA", timeout=ctx.timeout)
            cli_b = srv.client(api_key="keyB", timeout=ctx.timeout)

            # Unauthenticated request must return 401 UNAUTHORIZED
            assert_api_error(srv.client().scrape(origin.url("/tenant-b")), "UNAUTHORIZED", 401)

            with concurrent.futures.ThreadPoolExecutor(max_workers=8) as pool:
                futs_a = [
                    pool.submit(cli_a.parse_multipart, pdf_b, f"a{i}.pdf", content_type="application/pdf")
                    for i in range(8)
                ]
                t0 = time.monotonic()
                rb = cli_b.scrape(origin.url("/tenant-b"), maxAge=0)
                b_ms = (time.monotonic() - t0) * 1000.0
                assert_api_ok(rb)
                for f in futs_a:
                    assert_api_ok(f.result())
            assert b_ms < 5000.0, f"Tenant B starved by Tenant A: {b_ms:.1f}ms"


# ---------------------------------------------------------------------------
# Feature 3: SPEC-R1-03 — Interdisciplinary Hot-Path Optimizations (10 tests)
# ---------------------------------------------------------------------------

@register_test("R1-03-T1-01", "SPEC-R1-03", 1, "yolow", "Convert consistency across CLI, Python, and Node on rich_dom and embedded_images")
def _test_r1_03_t1_01(ctx: Any) -> None:
    rich_html = fixture_text("html/rich_dom.html")
    emb_html = fixture_text("html/embedded_images.html")

    cli1 = ctx.env.run_cli(["convert", str(fixture_path("html/rich_dom.html"))], timeout=ctx.timeout)
    cli2 = ctx.env.run_cli(["convert", str(fixture_path("html/rich_dom.html"))], timeout=ctx.timeout)
    assert_cli_exit(cli1, 0)
    assert_cli_exit(cli2, 0)
    assert cli1.stdout == cli2.stdout and "Quarterly Revenue" in cli1.stdout

    py_r = _assert_probe_ok(run_py_probe("convert", args={"html": rich_html}, timeout=ctx.timeout), label="py rich")
    nd_r = _assert_probe_ok(run_node_probe("convert", args={"html": rich_html}, timeout=ctx.timeout), label="node rich")
    assert py_r["markdown"] == nd_r["markdown"] == cli1.stdout

    py_e = _assert_probe_ok(run_py_probe("convert", args={"html": emb_html}, timeout=ctx.timeout), label="py emb")
    nd_e = _assert_probe_ok(run_node_probe("convert", args={"html": emb_html}, timeout=ctx.timeout), label="node emb")
    assert py_e["markdown"] == nd_e["markdown"] and '{"k": 1}' in py_e["markdown"]


@register_test("R1-03-T1-02", "SPEC-R1-03", 1, "yolow", "Multi-page crawl convergence across 30-page MockOrigin produces 30 files + summary")
def _test_r1_03_t1_02(ctx: Any) -> None:
    with MockOriginServer() as origin:
        links = "".join(f'<a href="/p{i}">Page {i}</a> ' for i in range(1, 30))
        origin.add_route("/", body=f"<html><body><h1>Index</h1><p>{links}</p></body></html>")
        for i in range(1, 30):
            origin.add_route(f"/p{i}", body=f"<html><body><h1>Page {i}</h1><p>Body for page {i}.</p></body></html>")

        out_dir = ctx.env.root / "crawl30"
        res = ctx.env.run_cli(
            ["crawl", origin.url("/"), "--limit", "40", "--out", str(out_dir), "--allow-cidr", "127.0.0.0/8"],
            timeout=ctx.timeout,
        )
        assert_cli_exit(res, 0)
        summary = json.loads((out_dir / "summary.json").read_text(encoding="utf-8"))
        assert summary["pages"] == 30, f"Expected 30 crawled pages, got: {summary}"
        assert summary["stopReason"] == "exhausted", f"Unexpected summary: {summary}"


@register_test("R1-03-T1-03", "SPEC-R1-03", 1, "yolow", "Focused adaptive crawl captures relevant pages and stops below limit=40")
def _test_r1_03_t1_03(ctx: Any) -> None:
    with MockOriginServer() as origin:
        rel_links = "".join(f'<a href="/rel/{i}">Quarterly margin {i}</a> ' for i in range(1, 7))
        noise_links = "".join(f'<a href="/noise/{i}">Gardening tip {i}</a> ' for i in range(1, 35))
        origin.add_route("/", body=f"<html><body><h1>Portal</h1><p>{rel_links}{noise_links}</p></body></html>")
        for i in range(1, 7):
            origin.add_route(
                f"/rel/{i}",
                body=f"<html><body><h1>Quarterly Margin Report {i}</h1><p>Quarterly margin rose to {20 + i}% with strong operating leverage.</p></body></html>",
            )
        for i in range(1, 35):
            origin.add_route(
                f"/noise/{i}",
                body=f"<html><body><h1>Garden Post {i}</h1><p>Water tomatoes every morning in summer.</p></body></html>",
            )

        out_dir = ctx.env.root / "adaptive_out"
        res = ctx.env.run_cli(
            [
                "crawl",
                origin.url("/"),
                "--query",
                "quarterly margin",
                "--adaptive",
                "--limit",
                "40",
                "--out",
                str(out_dir),
                "--allow-cidr",
                "127.0.0.0/8",
            ],
            timeout=ctx.timeout,
        )
        assert_cli_exit(res, 0)
        summary = json.loads((out_dir / "summary.json").read_text(encoding="utf-8"))
        assert summary["pages"] < 40, f"Adaptive crawl failed to stop early: {summary}"
        assert (summary.get("coverage") or 0) > 0, f"Expected coverage > 0: {summary}"


@register_test("R1-03-T1-04", "SPEC-R1-03", 1, "yolow", "pagesift sync transitions cleanly from 304 Not Modified ticks to active delta on price change")
def _test_r1_03_t1_04(ctx: Any) -> None:
    body_v1 = (
        "<html><head><title>SKU-1 Pricing</title></head><body><article>"
        "<h1>SKU-1 Enterprise Tier Pricing Report</h1>"
        "<p>Current annual unit price is $100.00 per seat with standard SLA support and audit logs included.</p>"
        "<p>Regional availability covers North America, Europe, and Asia Pacific commercial deployments.</p>"
        "</article></body></html>"
    )
    body_v2 = (
        "<html><head><title>SKU-1 Pricing</title></head><body><article>"
        "<h1>SKU-1 Enterprise Tier Pricing Report</h1>"
        "<p>Current annual unit price surged to $149.00 per seat with expanded enterprise SLA and dedicated compliance.</p>"
        "<p>Regional availability covers North America, Europe, and Asia Pacific commercial deployments.</p>"
        "</article></body></html>"
    )
    with MockOriginServer() as origin:
        origin.add_route("/price", body=body_v1, etag='"v1"')
        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
            cli = srv.client(timeout=ctx.timeout)
            c_resp = cli.sources_create({"id": "src-price", "seeds": [origin.url("/price")], "allowBrowser": False})
            assert_api_ok(c_resp, expected_status=200)

            s1 = assert_api_ok(cli.sources_sync("src-price", {"forceAll": True}))
            assert s1["delta"]["stats"]["requestsExecuted"] >= 1, f"Expected requestsExecuted >= 1: {s1}"

            # 5 consecutive 304 Not Modified ticks
            for _ in range(5):
                s_unchanged = assert_api_ok(cli.sources_sync("src-price", {"forceAll": True}))
                st = s_unchanged["delta"]["stats"]
                assert st["conditional304Hits"] >= 1 and st["substantiveUpdates"] == 0, (
                    f"Expected 304 hit with 0 substantive updates: {s_unchanged}"
                )

            # Now inject a substantive change with new ETag
            origin.add_route("/price", body=body_v2, etag='"v2"')
            s_changed = assert_api_ok(cli.sources_sync("src-price", {"forceAll": True}))
            st2 = s_changed["delta"]["stats"]
            assert st2["substantiveUpdates"] >= 1 or len(s_changed["delta"].get("modifiedResources", [])) >= 1, (
                f"Expected substantive update on price change: {s_changed}"
            )


@register_test("R1-03-T1-05", "SPEC-R1-03", 1, "yolow", "Cold-start shrinkage & post-threshold activation contrast in resolve/context learn")
def _test_r1_03_t1_05(ctx: Any) -> None:
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        assert_api_ok(
            cli.context(
                "ingest",
                payload={
                    "sourceId": "cold-src",
                    "persist": True,
                    "documents": [{"url": "https://cold.example/1", "markdown": "Alpha beta gamma is 42."}],
                },
            )
        )
        r = cli.resolve(
            "learn",
            payload={
                "action": "learn",
                "enabled": True,
                "feedback": [
                    {"domain": "cold_bucket", "rawScore": 1.0, "groundedSupported": True, "groundedCorrect": True, "isHardGroundTruth": True},
                    {"domain": "cold_bucket", "rawScore": 1.0, "groundedSupported": True, "groundedCorrect": True, "isHardGroundTruth": True},
                ],
            },
        )
        body = assert_api_ok(r)
        _all_numbers_finite(body)
        assert body.get("acceptedFeedback") == 2, f"Expected 2 accepted resolve feedback samples: {body}"
        assert body.get("summary", {}).get("totalHardSamples") == 2, (
            f"Expected totalHardSamples == 2 in resolve learn summary: {body}"
        )

        # Baseline N=0 (learnEnabled=True): must remain unapplied and strictly in (0, 1).
        srch_0 = assert_api_ok(
            cli.context(
                "search",
                payload={
                    "sourceIds": ["cold-src"],
                    "query": "Alpha beta gamma",
                    "domain": "cold_bucket",
                    "learnEnabled": True,
                },
            )
        )
        _all_numbers_finite(srch_0)
        report_0 = srch_0.get("report", {})
        assert report_0.get("learnApplied") is False, f"Expected baseline N=0 learnApplied=False: {srch_0}"
        cal_0 = _find_any_number(report_0.get("dimensions", {}), {"calibratedConfidence"})
        assert cal_0 is not None and 0.0 < cal_0 < 1.0, (
            f"Expected finite baseline N=0 calibratedConfidence in (0, 1): {srch_0}"
        )

        # Cold-start N=2 positive observations: sampleCount increments (1, 2), still damped (learnApplied=False).
        for idx in range(2):
            cl = assert_api_ok(
                cli.context(
                    "learn",
                    payload={
                        "action": "learn",
                        "enabled": True,
                        "feedback": {
                            "domain": "cold_bucket",
                            "rawScore": 1.0,
                            "groundedCorrect": True,
                            "isHardGroundTruth": True,
                        },
                    },
                )
            )
            _all_numbers_finite(cl)
            assert cl.get("learn", {}).get("sampleCount") == idx + 1, f"Unexpected context learn state: {cl}"

        srch_2 = assert_api_ok(
            cli.context(
                "search",
                payload={
                    "sourceIds": ["cold-src"],
                    "query": "Alpha beta gamma",
                    "domain": "cold_bucket",
                    "learnEnabled": True,
                },
            )
        )
        _all_numbers_finite(srch_2)
        report_2 = srch_2.get("report", {})
        assert report_2.get("learnApplied") is False, (
            f"Expected cold-start 2-observation context search to remain damped (learnApplied=False): {srch_2}"
        )
        cal_2 = _find_any_number(report_2.get("dimensions", {}), {"calibratedConfidence"})
        assert cal_2 is not None and 0.0 < cal_2 < 1.0, (
            f"Cold-start 2-observation shrinkage collapsed or missing calibratedConfidence: {srch_2}"
        )

        # Post-threshold N=16 (14 more positive observations, sampleCount == 16): learning activates & raises confidence.
        for idx in range(2, 16):
            cl = assert_api_ok(
                cli.context(
                    "learn",
                    payload={
                        "action": "learn",
                        "enabled": True,
                        "feedback": {
                            "domain": "cold_bucket",
                            "rawScore": 1.0,
                            "groundedCorrect": True,
                            "isHardGroundTruth": True,
                        },
                    },
                )
            )
            _all_numbers_finite(cl)
            assert cl.get("learn", {}).get("sampleCount") == idx + 1, f"Unexpected context learn state: {cl}"

        srch_16 = assert_api_ok(
            cli.context(
                "search",
                payload={
                    "sourceIds": ["cold-src"],
                    "query": "Alpha beta gamma",
                    "domain": "cold_bucket",
                    "learnEnabled": True,
                },
            )
        )
        _all_numbers_finite(srch_16)
        report_16 = srch_16.get("report", {})
        assert report_16.get("learnApplied") is True, (
            f"Expected post-threshold N=16 context search to apply learning (learnApplied=True): {srch_16}"
        )
        cal_16 = _find_any_number(report_16.get("dimensions", {}), {"calibratedConfidence"})
        assert cal_16 is not None and math.isfinite(cal_16) and cal_16 < 1.0, (
            f"Expected finite non-collapsed N=16 calibratedConfidence < 1.0: {srch_16}"
        )
        assert cal_16 > cal_2, (
            f"Expected N=16 calibratedConfidence ({cal_16}) > N=2 cold-start ({cal_2}); N=0={cal_0}"
        )


@register_test("R1-03-T2-01", "SPEC-R1-03", 2, "yolow", "Non-stationary sawtooth latency crawl completes 100% without controller failure")
def _test_r1_03_t2_01(ctx: Any) -> None:
    with MockOriginServer() as origin:
        origin.configure_sawtooth(fast_ms=5, slow_ms=120, period=4)
        links = "".join(f'<a href="/sawtooth?n={i}">S{i}</a> ' for i in range(1, 16))
        origin.add_route("/", body=f"<html><body><h1>Sawtooth</h1><p>{links}</p></body></html>")
        out_dir = ctx.env.root / "sawtooth_out"
        res = ctx.env.run_cli(
            ["crawl", origin.url("/"), "--limit", "16", "--out", str(out_dir), "--allow-cidr", "127.0.0.0/8"],
            timeout=ctx.timeout,
        )
        assert_cli_exit(res, 0)
        summary = json.loads((out_dir / "summary.json").read_text(encoding="utf-8"))
        assert summary["pages"] >= 10, f"Expected sawtooth crawl progress, got: {summary}"


@register_test("R1-03-T2-02", "SPEC-R1-03", 2, "yolow", "Zero-variance / 1-sample statistical learn inputs yield finite JSON (zero NaN/Inf/500)")
def _test_r1_03_t2_02(ctx: Any) -> None:
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        r_ctx = cli.context(
            "learn",
            payload={"action": "learn", "enabled": True, "feedback": {"rawScore": 0.5, "groundedCorrect": True, "isHardGroundTruth": True}},
        )
        _all_numbers_finite(assert_api_ok(r_ctx))

        r_res = cli.resolve(
            "learn",
            payload={
                "action": "learn",
                "enabled": True,
                "feedback": [
                    {"domain": "const", "rawScore": 0.5, "groundedSupported": True, "isHardGroundTruth": True}
                    for _ in range(5)
                ],
            },
        )
        _all_numbers_finite(assert_api_ok(r_res))


@register_test("R1-03-T2-03", "SPEC-R1-03", 2, "yolow", "SIMD byte-scan alignment boundaries (0..4097B with multi-byte UTF-8) preserve text")
def _test_r1_03_t2_03(ctx: Any) -> None:
    samples = build_simd_boundary_samples()
    for n, token, html in samples:
        py_res = _assert_probe_ok(run_py_probe("convert", args={"html": html}, timeout=ctx.timeout), label=f"py simd {n}")
        nd_res = _assert_probe_ok(run_node_probe("convert", args={"html": html}, timeout=ctx.timeout), label=f"node simd {n}")
        py_md = py_res.get("markdown") or ""
        nd_md = nd_res.get("markdown") or ""
        assert py_md == nd_md, f"Python vs Node mismatch at SIMD boundary {n}"
        if token:
            assert token in py_md, f"Token truncated at SIMD boundary {n}: expected {token[:30]!r} in {py_md[:60]!r}"


@register_test("R1-03-T2-04", "SPEC-R1-03", 2, "yolow", "Arena reuse stability: 2000 sequential convert calls keep VmRSS delta < 16 MiB")
def _test_r1_03_t2_04(ctx: Any) -> None:
    py_st = _assert_probe_ok(
        run_py_probe("arena_stress", args={"iterations": 2000, "warmup": 50}, timeout=ctx.timeout),
        label="py arena_stress",
    )
    assert py_st["rss_delta_bytes"] < 16 * 1024 * 1024, f"Python arena RSS leak: {py_st}"

    nd_st = _assert_probe_ok(
        run_node_probe("arena_stress", args={"iterations": 2000, "warmup": 50}, timeout=ctx.timeout),
        label="node arena_stress",
    )
    assert nd_st["rss_delta_bytes"] < 16 * 1024 * 1024, f"Node arena RSS leak: {nd_st}"


@register_test("R1-03-T2-05", "SPEC-R1-03", 2, "yolow", "Dependency audit: zero banned third-party parser/compression/browser crates & cargo deny")
def _test_r1_03_t2_05(ctx: Any) -> None:
    lock_pkgs = _parse_cargo_lock_packages(REPO_ROOT / "Cargo.lock")
    banned = {"scraper", "readability", "zstd", "zstd-sys", "pdf-extract", "headless_chrome", "chromiumoxide"}
    found = sorted(banned.intersection(lock_pkgs))
    assert not found, f"Banned external crates found in Cargo.lock: {found}"

    if shutil.which("cargo-deny") is not None:
        # gate: need=verify .github/deny.toml dependency gate; done=not yet run in E1; merge=single cargo deny call
        proc = subprocess.run(
            ["cargo", "deny", "--config", ".github/deny.toml", "check"],
            capture_output=True,
            env=r4_env(),
            cwd=str(REPO_ROOT),
            timeout=ctx.timeout,
        )
        assert proc.returncode == 0, (
            f"cargo deny failed (rc={proc.returncode}): {proc.stdout.decode('utf-8', 'replace')[:400]} "
            f"{proc.stderr.decode('utf-8', 'replace')[:400]}"
        )


# ---------------------------------------------------------------------------
# Feature 4: SPEC-R1-04 — Safe `unsafe` Architecture & Memory Safety (10 tests)
# ---------------------------------------------------------------------------

@register_test("R1-04-T1-01", "SPEC-R1-04", 1, "yolow", "Public Rust crates expose zero pub unsafe fn and every unsafe block has // SAFETY:")
def _test_r1_04_t1_01(ctx: Any) -> None:
    public_crates = ("pagesift-core", "pagesift", "pagesift-api", "pagesift-graph", "pagesift-store", "pagesift-content")
    for cname in public_crates:
        src_dir = REPO_ROOT / "crates" / cname / "src"
        if not src_dir.is_dir():
            continue
        for rs in src_dir.rglob("*.rs"):
            if rs.name.endswith("_tests.rs") or "tests" in rs.parts:
                continue
            txt = rs.read_text(encoding="utf-8", errors="replace")
            if re.search(r"\bpub\s+unsafe\s+fn\b", txt):
                raise AssertionError(f"Public unsafe fn exposed in {rs}")

    # Check every `unsafe { ... }` block in non-FFI/binding crates carries a nearby `// SAFETY:` comment
    exempt = {"pagesift-ffi", "pagesift-py", "pagesift-node"}
    for crate_dir in sorted((REPO_ROOT / "crates").iterdir()):
        if not crate_dir.is_dir() or crate_dir.name in exempt:
            continue
        src_dir = crate_dir / "src"
        if not src_dir.is_dir():
            continue
        for rs in src_dir.rglob("*.rs"):
            if rs.name.endswith("_tests.rs") or "tests" in rs.parts:
                continue
            lines = rs.read_text(encoding="utf-8", errors="replace").splitlines()
            for idx, line in enumerate(lines):
                stripped = line.strip()
                if stripped.startswith("//"):
                    continue
                if re.search(r"\bunsafe\s*\{", stripped):
                    window = "\n".join(lines[max(0, idx - 6) : min(len(lines), idx + 2)])
                    assert "SAFETY:" in window, f"Missing // SAFETY: invariant near {rs}:{idx + 1}: {stripped}"


@register_test("R1-04-T1-02", "SPEC-R1-04", 1, "yolow", "Unaligned slice/offset UTF-8 buffer passed to Python & Node matches aligned input 100%")
def _test_r1_04_t1_02(ctx: Any) -> None:
    html = "<html><head><title>Align</title></head><body><main><h1>Aligned 测试 🚀</h1><p>Data.</p></main></body></html>"
    padded = b"\xff" + html.encode("utf-8")
    b64_padded = base64.b64encode(padded).decode("ascii")

    py_aligned = _assert_probe_ok(run_py_probe("convert", args={"html": html}, timeout=ctx.timeout), label="py aligned")
    py_unaligned = _assert_probe_ok(
        run_py_probe("convert", args={"html_b64": b64_padded, "offset": 1}, timeout=ctx.timeout),
        label="py unaligned",
    )
    assert py_aligned["markdown"] == py_unaligned["markdown"]

    nd_aligned = _assert_probe_ok(run_node_probe("convert", args={"html": html}, timeout=ctx.timeout), label="node aligned")
    nd_unaligned = _assert_probe_ok(
        run_node_probe("convert", args={"input_b64": b64_padded, "offset": 1}, timeout=ctx.timeout),
        label="node unaligned",
    )
    assert nd_aligned["markdown"] == nd_unaligned["markdown"] == py_aligned["markdown"]


@register_test("R1-04-T1-03", "SPEC-R1-04", 1, "yolow", "16-thread concurrent Scraper in Python (GIL release) & Node Promise.all complete cleanly")
def _test_r1_04_t1_03(ctx: Any) -> None:
    with MockOriginServer() as origin:
        urls = []
        for i in range(16):
            p = f"/c/{i}"
            origin.add_route(p, body=f"<html><body><h1>Doc {i}</h1><p>Payload {i}</p></body></html>")
            urls.append(origin.url(p))

        py_store = str(ctx.env.root / "py_store")
        py_res = _assert_probe_ok(
            run_py_probe(
                "concurrent_scrape",
                config={"allowCidrs": ["127.0.0.0/8"], "storePath": py_store, "requestIntervalMs": 0, "perHostConcurrency": 16},
                args={"urls": urls, "threads": 16},
                timeout=ctx.timeout,
            ),
            label="py concurrent_scrape",
        )
        assert len(py_res["documents"]) == 16
        for i, doc in enumerate(py_res["documents"]):
            assert doc["success"] is True and f"Doc {i}" in doc["markdown"]

        nd_store = str(ctx.env.root / "nd_store")
        nd_res = _assert_probe_ok(
            run_node_probe(
                "concurrent_scrape",
                config={"allowCidrs": ["127.0.0.0/8"], "storePath": nd_store, "requestIntervalMs": 0, "perHostConcurrency": 16},
                args={"urls": urls},
                timeout=ctx.timeout,
            ),
            label="node concurrent_scrape",
        )
        assert len(nd_res["documents"]) == 16
        for i, pg in enumerate(nd_res["documents"]):
            assert f"Doc {i}" in pg["markdown"]


@register_test("R1-04-T1-04", "SPEC-R1-04", 1, "yolow", "C FFI lifecycle_stress (1000 converts + 50 engine new/free) leaks zero memory")
def _test_r1_04_t1_04(ctx: Any) -> None:
    resp = run_ffi_probe(
        "lifecycle_stress",
        args={"convert_iterations": 1000, "engine_iterations": 50},
        timeout=ctx.timeout,
    )
    res = _assert_probe_ok(resp, label="ffi lifecycle_stress")
    assert res["convert_iterations"] == 1000 and res["engine_iterations"] == 50
    assert res["rss_delta_bytes"] < 32 * 1024 * 1024, f"FFI RSS delta too high: {res}"


@register_test("R1-04-T1-05", "SPEC-R1-04", 1, "yolow", "Parallel Python & Node workers run parse + context + resolve with consistent schemas")
def _test_r1_04_t1_05(ctx: Any) -> None:
    pdf_p = str(fixture_path("docs/valid_2page.pdf"))
    doc_corpus = [{"url": "https://example.org/q3", "markdown": "Acme revenue in 2025 was $120M.", "title": "Q3"}]

    def worker_py(_i: int) -> dict[str, Any]:
        p = _assert_probe_ok(run_py_probe("parse", args={"file_path": pdf_p, "filename": "q3.pdf"}, timeout=ctx.timeout))
        c = _assert_probe_ok(run_py_probe("context", args={"action": "pack", "query": "revenue", "documents": doc_corpus}, timeout=ctx.timeout))
        r = _assert_probe_ok(
            run_py_probe(
                "resolve",
                args={"action": "check", "claims": ["Acme revenue in 2025 was $120M"], "documents": doc_corpus},
                timeout=ctx.timeout,
            )
        )
        return {"p": p, "c": c, "r": r}

    def worker_nd(_i: int) -> dict[str, Any]:
        p = _assert_probe_ok(run_node_probe("parse", args={"file_path": pdf_p, "filename": "q3.pdf"}, timeout=ctx.timeout))
        c = _assert_probe_ok(run_node_probe("context", args={"action": "pack", "query": "revenue", "documents": doc_corpus}, timeout=ctx.timeout))
        r = _assert_probe_ok(
            run_node_probe(
                "resolve",
                args={"action": "check", "claims": ["Acme revenue in 2025 was $120M"], "documents": doc_corpus},
                timeout=ctx.timeout,
            )
        )
        return {"p": p, "c": c, "r": r}

    with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
        f_py = [pool.submit(worker_py, i) for i in range(2)]
        f_nd = [pool.submit(worker_nd, i) for i in range(2)]
        py_outs = [f.result() for f in f_py]
        nd_outs = [f.result() for f in f_nd]

    assert all("PageSift Q3 Revenue Report" in o["p"]["markdown"] for o in py_outs + nd_outs)
    assert all(o["c"].get("success") is True for o in py_outs + nd_outs)
    assert all(_extract_conclusion_state(o["r"]).lower() == "supported" for o in py_outs + nd_outs), (
        f"Unexpected resolve states: {[_extract_conclusion_state(o['r']) for o in py_outs + nd_outs]}"
    )


@register_test("R1-04-T2-01", "SPEC-R1-04", 2, "yolow", "Empty '' and 0-byte inputs handled safely across CLI, Python, Node, and C FFI")
def _test_r1_04_t2_01(ctx: Any) -> None:
    cli_res = ctx.env.run_cli(["convert", "-"], stdin_bytes=b"", timeout=ctx.timeout)
    assert_cli_exit(cli_res, 0)

    py_conv = _assert_probe_ok(run_py_probe("convert", args={"html": ""}, timeout=ctx.timeout), label="py empty convert")
    assert py_conv.get("markdown", "") == ""

    py_parse = run_py_probe("parse", args={"data_b64": "", "filename": "empty.bin"}, timeout=ctx.timeout)
    assert py_parse.returncode == 0 and (py_parse.ok or py_parse.error_code in ("INVALID_REQUEST", "UNSUPPORTED_OPTION"))

    nd_conv = _assert_probe_ok(run_node_probe("convert", args={"html": ""}, timeout=ctx.timeout), label="node empty convert")
    assert nd_conv.get("markdown", "") == ""

    nd_parse = run_node_probe("parse", args={"data_b64": "", "filename": "empty.bin"}, timeout=ctx.timeout)
    assert nd_parse.returncode == 0 and (nd_parse.ok or nd_parse.error_code in ("INVALID_REQUEST", "UNSUPPORTED_OPTION"))

    ffi_conv = _assert_probe_ok(run_ffi_probe("convert", args={"html": ""}, timeout=ctx.timeout), label="ffi empty convert")
    assert ffi_conv.get("success") is True


@register_test("R1-04-T2-02", "SPEC-R1-04", 2, "yolow", "2MB single_line_large.html (50k &amp;) and nested_1000.html complete without stack overflow")
def _test_r1_04_t2_02(ctx: Any) -> None:
    large_bytes = build_single_line_large_html(size_bytes=2 * 1024 * 1024, entity_count=50_000)
    large_path = ctx.env.root / "single_line_large.html"
    large_path.write_bytes(large_bytes)

    r1 = ctx.env.run_cli(["convert", str(large_path)], timeout=ctx.timeout)
    assert_cli_exit(r1, 0)
    assert "&" in r1.stdout

    r2 = ctx.env.run_cli(["convert", str(fixture_path("html/nested_1000.html"))], timeout=ctx.timeout)
    assert_cli_exit(r2, 0)
    assert "Deep leaf content" in r2.stdout


@register_test("R1-04-T2-03", "SPEC-R1-04", 2, "yolow", "C FFI null_safety: NULL pointers and invalid UTF-8 return INVALID_REQUEST without crash")
def _test_r1_04_t2_03(ctx: Any) -> None:
    resp = run_ffi_probe("null_safety", timeout=ctx.timeout)
    res = _assert_probe_ok(resp, label="ffi null_safety")
    assert len(res["checks"]) >= 6


@register_test("R1-04-T2-04", "SPEC-R1-04", 2, "yolow", "Mid-flight cancellation race on HTTP/Python/Node crawl leaves server healthy with zero UAF")
def _test_r1_04_t2_04(ctx: Any) -> None:
    with MockOriginServer() as origin:
        links = "".join(f'<a href="/slow-page/{i}">P{i}</a> ' for i in range(1, 20))
        origin.add_route("/", body=f"<html><body><h1>Root</h1>{links}</body></html>")
        for i in range(1, 20):
            origin.add_route(f"/slow-page/{i}", body=f"<html><body><h1>P{i}</h1></body></html>", delay_ms=100)

        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"], no_cache=True) as srv:
            cli = srv.client(timeout=ctx.timeout)
            started = [assert_api_ok(cli.crawl(origin.url("/"), limit=20))["id"] for _ in range(4)]
            time.sleep(0.15)
            for jid in started:
                rc = cli.job_cancel(jid, kind="crawl")
                assert rc.status in (200, 404), f"Unexpected cancel status {rc.status}: {rc.text}"
            assert cli.healthz().status == 200

        # Also test Python & Node stream cancel mid-crawl
        py_c = _assert_probe_ok(
            run_py_probe(
                "crawl",
                config={"allowCidrs": ["127.0.0.0/8"], "requestIntervalMs": 0},
                args={"url": origin.url("/"), "limit": 20, "cancel_after": 2},
                timeout=ctx.timeout,
            ),
            label="py crawl cancel",
        )
        assert len(py_c["documents"]) <= 3

        nd_c = _assert_probe_ok(
            run_node_probe(
                "crawl",
                config={"allowCidrs": ["127.0.0.0/8"], "requestIntervalMs": 0},
                args={"url": origin.url("/"), "options": {"limit": 20}, "cancelAfter": 2},
                timeout=ctx.timeout,
            ),
            label="node crawl cancel",
        )
        assert len(nd_c["items"]) <= 3


@register_test("R1-04-T2-05", "SPEC-R1-04", 2, "yolow", "Repo gates check_file_length.sh and check_literals.sh pass (exit 0)")
def _test_r1_04_t2_05(ctx: Any) -> None:
    for script in ("scripts/check_file_length.sh", "scripts/check_literals.sh"):
        proc = subprocess.run(
            ["bash", script],
            capture_output=True,
            env=r4_env(),
            cwd=str(REPO_ROOT),
            timeout=ctx.timeout,
        )
        assert proc.returncode == 0, (
            f"{script} failed (rc={proc.returncode}):\n"
            f"{proc.stdout.decode('utf-8', 'replace')[:600]}\n"
            f"{proc.stderr.decode('utf-8', 'replace')[:600]}"
        )


# ---------------------------------------------------------------------------
# Feature 5: SPEC-R2-01 — 1.5–1.7 Deepening (Loop / Context / Resolve) (12 tests)
# ---------------------------------------------------------------------------

@register_test("R2-01-T1-01", "SPEC-R2-01", 1, "baseline", "1.5 Loop changepoint detection & broken-source isolation preserves observations")
def _test_r2_01_t1_01(ctx: Any) -> None:
    feed_v1 = (
        "<html><head><title>Pricing Feed</title></head><body><article>"
        "<h1>Enterprise Hardware Unit Price</h1>"
        "<p>Standard unit price is $50.00 per module across all regional warehouses and fulfillment hubs.</p>"
        "</article></body></html>"
    )
    feed_v2 = (
        "<html><head><title>Pricing Feed</title></head><body><article>"
        "<h1>Enterprise Hardware Unit Price</h1>"
        "<p>New regime unit price is $88.00 per module across all regional warehouses and fulfillment hubs.</p>"
        "</article></body></html>"
    )
    rec_v1 = (
        "<html><head><title>Recovery Feed</title></head><body><article>"
        "<h1>Recovery Sensor Observation</h1>"
        "<p>Initial verified observation is $10.00 per unit for Q3 audit baseline storage.</p>"
        "</article></body></html>"
    )
    with MockOriginServer() as origin:
        origin.add_route("/feed", body=feed_v1, etag='"e1"')
        origin.add_route("/broken", status=500, body="internal server error")
        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
            cli = srv.client(timeout=ctx.timeout)
            assert_api_ok(cli.sources_create({"id": "s-cp", "seeds": [origin.url("/feed")], "allowBrowser": False}))
            assert_api_ok(cli.sources_sync("s-cp", {"forceAll": True}))
            for _ in range(6):
                d0 = assert_api_ok(cli.sources_sync("s-cp", {"forceAll": True}))
                st0 = d0["delta"]["stats"]
                assert st0["conditional304Hits"] >= 1 and st0["substantiveUpdates"] == 0, f"Unexpected 304 delta: {d0}"

            origin.add_route("/feed", body=feed_v2, etag='"e2"')
            d1 = assert_api_ok(cli.sources_sync("s-cp", {"forceAll": True}))
            st1 = d1["delta"]["stats"]
            assert st1["substantiveUpdates"] >= 1 or len(d1["delta"].get("modifiedResources", [])) >= 1, (
                f"Expected substantive update on regime change: {d1}"
            )

            # Create and break a second source: initial 200 then 500 must not erase prior state
            origin.add_route("/rec", body=rec_v1)
            assert_api_ok(cli.sources_create({"id": "s-rec", "seeds": [origin.url("/rec")], "allowBrowser": False}))
            assert_api_ok(cli.sources_sync("s-rec", {"forceAll": True}))
            origin.add_route("/rec", status=500, body="err")
            assert_api_ok(cli.sources_sync("s-rec", {"forceAll": True}))
            st = assert_api_ok(cli.sources_state("s-rec"))
            assert len(st["state"].get("resources", [])) >= 1


@register_test("R2-01-T1-02", "SPEC-R2-01", 1, "baseline", "1.5 Loop 410 Gone retires resource while 503 preserves prior observation")
def _test_r2_01_t1_02(ctx: Any) -> None:
    with MockOriginServer() as origin:
        origin.add_route("/doc-gone", body="<html><body><h1>Gone Soon</h1><p>Fact A.</p></body></html>")
        origin.add_route("/doc-temp", body="<html><body><h1>Temp Down</h1><p>Fact B.</p></body></html>")
        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
            cli = srv.client(timeout=ctx.timeout)
            assert_api_ok(cli.sources_create({"id": "src-gone", "seeds": [origin.url("/doc-gone")], "allowBrowser": False}))
            assert_api_ok(cli.sources_create({"id": "src-temp", "seeds": [origin.url("/doc-temp")], "allowBrowser": False}))
            assert_api_ok(cli.sources_sync("src-gone", {"forceAll": True}))
            assert_api_ok(cli.sources_sync("src-temp", {"forceAll": True}))

            origin.add_route("/doc-gone", status=410, body="gone")
            origin.add_route("/doc-temp", status=503, body="unavailable")
            d_gone = assert_api_ok(cli.sources_sync("src-gone", {"forceAll": True}))
            d_temp = assert_api_ok(cli.sources_sync("src-temp", {"forceAll": True}))

            st_gone = assert_api_ok(cli.sources_state("src-gone"))
            st_temp = assert_api_ok(cli.sources_state("src-temp"))
            gone_txt = json.dumps(d_gone) + json.dumps(st_gone)
            assert "gone" in gone_txt.lower() or d_gone["delta"].get("deletedCount", 0) >= 1 or st_gone["state"]["resources"][0].get("gone") is True
            assert len(st_temp["state"].get("resources", [])) >= 1, f"503 erased prior resource: {st_temp}"
            assert d_temp["delta"].get("deletedCount", 0) == 0


@register_test("R2-01-T1-03", "SPEC-R2-01", 1, "baseline", "1.6 Context unit split/merge lineage & tokenizerVersion bump triggers fullRebuild")
def _test_r2_01_t1_03(ctx: Any) -> None:
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        url = "https://example.org/policy"
        r1 = assert_api_ok(
            cli.context(
                "ingest",
                payload={
                    "sourceId": "ctx-sm",
                    "persist": True,
                    "specStamp": {"dataVersion": 1, "algorithmVersion": 1, "tokenizerVersion": 1, "modelId": "default", "evidencePolicyVersion": 1},
                    "documents": [{"url": url, "markdown": "# Policy\n\nAlpha rule applies to EU and US accounts."}],
                },
            )
        )
        assert r1["liveUnitCount"] >= 1

        # Split into 2 paragraphs
        r2 = assert_api_ok(
            cli.context(
                "ingest",
                payload={
                    "sourceId": "ctx-sm",
                    "persist": True,
                    "specStamp": {"dataVersion": 1, "algorithmVersion": 1, "tokenizerVersion": 1, "modelId": "default", "evidencePolicyVersion": 1},
                    "documents": [{"url": url, "markdown": "# Policy\n\nAlpha rule applies to EU accounts.\n\nAlpha rule applies to US accounts."}],
                },
            )
        )
        assert r2["liveUnitCount"] >= 2

        # Merge back
        r3 = assert_api_ok(
            cli.context(
                "ingest",
                payload={
                    "sourceId": "ctx-sm",
                    "persist": True,
                    "specStamp": {"dataVersion": 1, "algorithmVersion": 1, "tokenizerVersion": 1, "modelId": "default", "evidencePolicyVersion": 1},
                    "documents": [{"url": url, "markdown": "# Policy\n\nAlpha rule applies to EU and US accounts."}],
                },
            )
        )
        assert r3["liveUnitCount"] >= 1

        # Bump tokenizerVersion -> triggers fullRebuild mode
        r4 = assert_api_ok(
            cli.context(
                "ingest",
                payload={
                    "sourceId": "ctx-sm",
                    "persist": True,
                    "specStamp": {"dataVersion": 1, "algorithmVersion": 1, "tokenizerVersion": 2, "modelId": "default", "evidencePolicyVersion": 1},
                    "documents": [{"url": url, "markdown": "# Policy\n\nAlpha rule applies to EU and US accounts."}],
                },
            )
        )
        d4_txt = json.dumps(r4).lower()
        assert "fullrebuild" in d4_txt or "full_rebuild" in d4_txt or r4["delta"].get("rebuildMode") == "fullRebuild", (
            f"Expected fullRebuild on tokenizerVersion bump: {r4}"
        )


@register_test("R2-01-T1-04", "SPEC-R2-01", 1, "baseline", "1.6 ContextPack retains MustKeep table headers & conflicts within budgetTokens=192")
def _test_r2_01_t1_04(ctx: Any) -> None:
    docs = [
        {
            "url": "https://vendor-a.example/spec",
            "originRoot": "vendor-a.example",
            "originIndependent": True,
            "markdown": "# Pricing\n\n| Tier | Price |\n|---|---|\n| Pro | $50/mo |\n",
        },
        {
            "url": "https://vendor-b.example/audit",
            "originRoot": "vendor-b.example",
            "originIndependent": True,
            "markdown": "# Audit\n\nPro tier price is $65/mo not $50/mo.\n",
        },
    ]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        r = cli.context(
            "pack",
            payload={
                "query": "Pro tier price",
                "documents": docs,
                "budgetTokens": 192,
                "mustKeepTableHeaders": True,
                "mustKeepConflicts": True,
            },
        )
        body = assert_api_ok(r)
        txt = json.dumps(body)
        assert "Tier" in txt and "Price" in txt
        pack_obj = body.get("pack", body)
        used = _find_any_number(pack_obj, {"totalTokens", "tokensUsed", "usedTokens", "estimatedTokens"})
        assert used is not None, f"Missing token usage field in ContextPack response: {body}"
        assert used <= 192, f"ContextPack exceeded budgetTokens=192: {used}"
        eff_budget = _find_any_number(pack_obj, {"effectiveBudgetTokens"})
        assert eff_budget is not None and eff_budget <= 192, f"Missing or oversized effectiveBudgetTokens: {body}"


@register_test("R2-01-T1-05", "SPEC-R2-01", 1, "baseline", "1.7 Resolve reconciles closed_observed_set when lower-price competitor enters")
def _test_r2_01_t1_05(ctx: Any) -> None:
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        assert_api_ok(
            cli.context(
                "ingest",
                payload={
                    "sourceId": "mkt-s",
                    "persist": True,
                    "documents": [
                        {"url": "https://market.example/a", "markdown": "Vendor A price is $100. Vendor A is the cheapest observed vendor."}
                    ],
                },
            )
        )
        assert_api_ok(
            cli.context(
                "ingest",
                payload={
                    "sourceId": "mkt-z",
                    "persist": True,
                    "documents": [
                        {"url": "https://market.example/z", "markdown": "Vendor Z SLA uptime is 99.9%."}
                    ],
                },
            )
        )
        c_a = assert_api_ok(
            cli.resolve(
                "check",
                payload={
                    "conclusionId": "conc-cheapest",
                    "sourceIds": ["mkt-s"],
                    "claims": ["Vendor A is the cheapest observed vendor"],
                    "domainKind": "closed_observed_set",
                    "persist": True,
                },
            )
        )
        assert _extract_conclusion_state(c_a).lower() == "supported", f"Expected initial supported: {c_a}"

        c_z = assert_api_ok(
            cli.resolve(
                "check",
                payload={
                    "conclusionId": "conc-z",
                    "sourceIds": ["mkt-z"],
                    "claims": ["Vendor Z SLA uptime is 99.9%"],
                    "persist": True,
                },
            )
        )
        assert _extract_conclusion_state(c_z).lower() == "supported"

        # Now ingest cheaper Vendor B into mkt-s while Vendor A doc remains
        assert_api_ok(
            cli.context(
                "ingest",
                payload={
                    "sourceId": "mkt-s",
                    "persist": True,
                    "documents": [
                        {"url": "https://market.example/a", "markdown": "Vendor A price is $100. Vendor A is the cheapest observed vendor."},
                        {"url": "https://market.example/b", "markdown": "Vendor B price is $70. Vendor B is cheaper than Vendor A, so Vendor A is not the cheapest observed vendor."},
                    ],
                },
            )
        )
        rec = assert_api_ok(cli.resolve("reconcile", payload={"sourceIds": ["mkt-s"], "mode": "incremental"}))
        assert "conc-cheapest" in (rec.get("report", {}).get("scopeImpactedConclusionIds") or []), (
            f"Expected conc-cheapest in scopeImpactedConclusionIds: {rec}"
        )
        assert_api_ok(cli.resolve("revalidate", payload={"sourceId": "mkt-s", "mode": "incremental"}))

        g_a = assert_api_ok(cli.resolve("conclusions/conc-cheapest", method="GET"))
        st_a = _extract_conclusion_state(g_a).lower()
        assert st_a in ("refuted", "conflicted", "observationdegraded", "needshumanreview"), (
            f"Expected conc-cheapest to invalidate after cheaper Vendor B entered, got {st_a}: {g_a}"
        )
        g_z = assert_api_ok(cli.resolve("conclusions/conc-z", method="GET"))
        assert _extract_conclusion_state(g_z).lower() == "supported"


@register_test("R2-01-T1-06", "SPEC-R2-01", 1, "baseline", "1.5-1.7 SDK parity: Python & Node produce identical Resolve ConclusionState")
def _test_r2_01_t1_06(ctx: Any) -> None:
    corpus = [
        {"url": "https://study.example/obs", "markdown": "Coffee consumption correlates with higher productivity in an observational survey."}
    ]
    req_causal = {"action": "check", "claims": ["Coffee consumption causes higher productivity"], "documents": corpus}
    req_fact = {"action": "check", "claims": ["Coffee consumption correlates with higher productivity"], "documents": corpus}

    py_causal = _assert_probe_ok(run_py_probe("resolve", args=req_causal, timeout=ctx.timeout))
    nd_causal = _assert_probe_ok(run_node_probe("resolve", args=req_causal, timeout=ctx.timeout))
    assert _extract_conclusion_state(py_causal).lower() == _extract_conclusion_state(nd_causal).lower() == "causalunidentifiable"

    py_fact = _assert_probe_ok(run_py_probe("resolve", args=req_fact, timeout=ctx.timeout))
    nd_fact = _assert_probe_ok(run_node_probe("resolve", args=req_fact, timeout=ctx.timeout))
    assert _extract_conclusion_state(py_fact).lower() == _extract_conclusion_state(nd_fact).lower() == "supported"


@register_test("R2-01-T2-01", "SPEC-R2-01", 2, "baseline", "1.5 Loop budget-exhausted censoring (maxRequests=1) does not mark uncrawled pages failed")
def _test_r2_01_t2_01(ctx: Any) -> None:
    with MockOriginServer() as origin:
        links = "".join(f'<a href="/sub/{i}">Sub {i}</a> ' for i in range(1, 5))
        origin.add_route("/", body=f"<html><body><h1>Root</h1>{links}<p>Directory hub with multiple linked subpages.</p></body></html>")
        for i in range(1, 5):
            origin.add_route(f"/sub/{i}", body=f"<html><body><h1>Sub {i}</h1><p>Detailed subpage {i} content.</p></body></html>")

        with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path, allow_cidrs=["127.0.0.0/8"]) as srv:
            cli = srv.client(timeout=ctx.timeout)
            assert_api_ok(cli.sources_create({"id": "src-bud", "seeds": [origin.url("/")], "allowBrowser": False}))
            d = assert_api_ok(cli.sources_sync("src-bud", {"forceAll": True, "maxRequests": 1}))
            stats = d["delta"]["stats"]
            assert stats["requestsExecuted"] <= 1, f"Expected <=1 requestsExecuted: {d}"
            assert stats.get("transientFailures", 0) == 0 and len(d["delta"].get("disappearedResources", [])) == 0


@register_test("R2-01-T2-02", "SPEC-R2-01", 2, "baseline", "1.5 Loop/Relocate structural similarity anti-trap refuses wrong identity binding")
def _test_r2_01_t2_02(ctx: Any) -> None:
    v1 = fixture_path("html/layout_v1.html")
    # Build v2 where SKU-101 is removed so --identity data-sku must refuse guessing SKU-102!
    v2_missing = ctx.env.root / "layout_v2_missing_sku101.html"
    v2_missing.write_text(
        "<!DOCTYPE html><html><head><title>V2</title></head><body>"
        '<div class="card" data-sku="SKU-999"><span class="val price">$99.99</span></div>'
        "</body></html>",
        encoding="utf-8",
    )
    res = ctx.env.run_cli(
        [
            "relocate",
            str(v2_missing),
            "--original",
            str(v1),
            "--selector",
            ".product-card[data-sku='SKU-101']",
            "--identity",
            "data-sku",
        ],
        timeout=ctx.timeout,
    )
    out = (res.stdout + "\n" + res.stderr).lower()
    assert "sku-999" not in out or "missing" in out or "ambiguous" in out or "not found" in out or res.returncode != 0, (
        f"Relocate wrongly bound SKU-101 to SKU-999: {out}"
    )


@register_test("R2-01-T2-03", "SPEC-R2-01", 2, "baseline", "1.6 Context duplicate identical paragraphs mark lineage ambiguous on edit")
def _test_r2_01_t2_03(ctx: Any) -> None:
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        url = "https://example.org/dup"
        assert_api_ok(
            cli.context(
                "ingest",
                payload={
                    "sourceId": "dup-src",
                    "persist": True,
                    "documents": [{"url": url, "markdown": "# Doc\n\nStandard clause text.\n\nStandard clause text."}],
                },
            )
        )
        r2 = assert_api_ok(
            cli.context(
                "ingest",
                payload={
                    "sourceId": "dup-src",
                    "persist": True,
                    "documents": [{"url": url, "markdown": "# Doc\n\nModified clause text.\n\nStandard clause text."}],
                },
            )
        )
        units = assert_api_ok(cli.context("units", payload={"sourceId": "dup-src"}))
        deltas = assert_api_ok(cli.context("deltas/poll", payload={"sourceId": "dup-src", "consumerId": "dup-check"}))
        combined_txt = json.dumps({"ingest": r2, "units": units, "deltas": deltas}).lower()
        assert "ambiguous" in combined_txt, (
            f"Expected explicit 'ambiguous' lineage/transition marker when editing one of two identical paragraphs; "
            f"got transitions={r2.get('delta', {}).get('unitTransitions')}, units={units.get('units')}"
        )


@register_test("R2-01-T2-04", "SPEC-R2-01", 2, "baseline", "1.6/1.7 Temporal asOf cutoff prevents future leakage")
def _test_r2_01_t2_04(ctx: Any) -> None:
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        assert_api_ok(
            cli.context(
                "ingest",
                payload={
                    "sourceId": "temp-src",
                    "persist": True,
                    "documents": [{"url": "https://t.example/p", "markdown": "Product X price is $100.", "observedAtMs": 1000}],
                },
            )
        )
        assert_api_ok(
            cli.context(
                "ingest",
                payload={
                    "sourceId": "temp-src",
                    "persist": True,
                    "documents": [{"url": "https://t.example/p", "markdown": "Product X price is $250.", "observedAtMs": 2000}],
                },
            )
        )
        s_pre = assert_api_ok(
            cli.context("search", payload={"sourceIds": ["temp-src"], "query": "Product X price", "asOfMs": 500})
        )
        assert "$250" not in json.dumps(s_pre) and "$100" not in json.dumps(s_pre), f"Pre-creation leak at asOf=500: {s_pre}"

        s_mid = assert_api_ok(
            cli.context("search", payload={"sourceIds": ["temp-src"], "query": "Product X price", "asOfMs": 1500})
        )
        mid_txt = json.dumps(s_mid)
        assert "$100" in mid_txt and "$250" not in mid_txt, f"Future 2000 fact leaked at asOf=1500: {s_mid}"


@register_test("R2-01-T2-05", "SPEC-R2-01", 2, "baseline", "1.7 Resolve incremental reconcile matches full_source parity 100%")
def _test_r2_01_t2_05(ctx: Any) -> None:
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        assert_api_ok(
            cli.context(
                "ingest",
                payload={
                    "sourceId": "par-src",
                    "persist": True,
                    "documents": [{"url": "https://par.example/1", "markdown": "Widget weight is 10 kg."}],
                },
            )
        )
        assert_api_ok(
            cli.resolve(
                "check",
                payload={"conclusionId": "c-par", "sourceIds": ["par-src"], "claims": ["Widget weight is 10 kg"], "persist": True},
            )
        )
        # Update fact to contradict claim
        assert_api_ok(
            cli.context(
                "ingest",
                payload={
                    "sourceId": "par-src",
                    "persist": True,
                    "documents": [{"url": "https://par.example/1", "markdown": "Widget weight is 25 kg, not 10 kg."}],
                },
            )
        )
        assert_api_ok(cli.resolve("reconcile", payload={"sourceIds": ["par-src"], "mode": "incremental"}))
        assert_api_ok(cli.resolve("revalidate", payload={"sourceId": "par-src", "mode": "incremental"}))
        st_inc = _extract_conclusion_state(assert_api_ok(cli.resolve("conclusions/c-par", method="GET"))).lower()

        assert_api_ok(cli.resolve("reconcile", payload={"sourceIds": ["par-src"], "mode": "full_source"}))
        assert_api_ok(cli.resolve("revalidate", payload={"sourceId": "par-src", "mode": "full"}))
        st_full = _extract_conclusion_state(assert_api_ok(cli.resolve("conclusions/c-par", method="GET"))).lower()
        assert st_inc == st_full == "refuted", f"Incremental={st_inc} != Full={st_full}"


@register_test("R2-01-T2-06", "SPEC-R2-01", 2, "baseline", "1.6 Context pack budgetInsufficient=true on budget=8 and monotonic ack idempotency")
def _test_r2_01_t2_06(ctx: Any) -> None:
    docs = [
        {"url": "https://b.example/1", "markdown": "| Col1 | Col2 |\n|---|---|\n| Long data cell alpha beta | Long data cell gamma delta |\n"}
    ]
    with ServeProcess(data_dir=ctx.env.data_dir, bin_path=ctx.bin_path) as srv:
        cli = srv.client(timeout=ctx.timeout)
        assert_api_ok(cli.context("ingest", payload={"sourceId": "ack-src", "persist": True, "documents": docs}))
        assert_api_ok(
            cli.context(
                "ingest",
                payload={"sourceId": "ack-src", "persist": True, "documents": [{"url": "https://b.example/2", "markdown": "Second unit text."}]},
            )
        )
        p = assert_api_ok(
            cli.context(
                "pack",
                payload={"query": "Long data cell", "documents": docs, "budgetTokens": 8, "mustKeepTableHeaders": True},
            )
        )
        assert p.get("budgetInsufficient") is True or p.get("pack", {}).get("budgetInsufficient") is True, (
            f"Expected budgetInsufficient=true for budgetTokens=8: {p}"
        )

        polled = assert_api_ok(cli.context("deltas/poll", payload={"sourceId": "ack-src", "consumerId": "c1"}))
        poll_obj = polled.get("poll") or polled
        deltas = poll_obj.get("deltas") or []
        inst_id = poll_obj.get("currentInstanceId")
        assert len(deltas) >= 2 and inst_id, f"Unexpected poll response: {polled}"
        high_seq = max(int(d.get("deltaSeq", 0)) for d in deltas)
        assert high_seq >= 2
        ack1 = assert_api_ok(
            cli.context(
                "deltas/ack",
                payload={"sourceId": "ack-src", "consumerId": "c1", "instanceId": inst_id, "ackedDeltaSeq": high_seq},
            )
        )
        ack2 = assert_api_ok(
            cli.context(
                "deltas/ack",
                payload={"sourceId": "ack-src", "consumerId": "c1", "instanceId": inst_id, "ackedDeltaSeq": 1},
            )
        )
        hwm1 = _find_any_number(ack1, {"ackedDeltaSeq"})
        hwm2 = _find_any_number(ack2, {"ackedDeltaSeq"})
        assert hwm1 is not None and hwm2 is not None and hwm2 >= hwm1, f"Ack regressed high-water mark: {ack1} -> {ack2}"


# ---------------------------------------------------------------------------
# Feature 6: SPEC-R5-02(A) — Node Remote CDP & Windows Platform Fixes (10 tests)
# ---------------------------------------------------------------------------

@register_test("R5-02A-T1-01", "SPEC-R5-02A", 1, "cdp", "Node.js Scraper({ browserRemote }) renders spa_dynamic.html via MockCdpServer")
def _test_r5_02a_t1_01(ctx: Any) -> None:
    spa_html = fixture_text("html/spa_dynamic.html")
    with MockOriginServer() as origin, MockCdpServer() as cdp:
        origin.add_route("/spa_dynamic.html", body=spa_html)
        cdp.link_origin(origin)
        resp = run_node_probe(
            "scrape",
            config={"browserRemote": cdp.ws_url, "allowPrivateNetwork": True},
            args={"url": origin.url("/spa_dynamic.html"), "options": {"engine": "browser", "formats": ["markdown"]}},
            timeout=ctx.timeout,
        )
        res = _assert_probe_ok(resp, label="node browserRemote scrape")
        assert "Dynamic Rendered Title" in (res.get("markdown") or "")
        assert "Client JS content loaded." in (res.get("markdown") or "")
        assert res.get("metadata", {}).get("pagesift", {}).get("engine") == "browser"


@register_test("R5-02A-T1-02", "SPEC-R5-02A", 1, "cdp", "Node.js Scraper accepts browserEngine and browserExecutable config fields")
def _test_r5_02a_t1_02(ctx: Any) -> None:
    with MockOriginServer() as origin:
        origin.add_route("/static", body="<html><body><h1>HTTP Fallback</h1><p>Content ok.</p></body></html>")
        resp = run_node_probe(
            "scrape",
            config={"browserExecutable": "/usr/bin/true", "browserEngine": "chrome", "allowPrivateNetwork": True},
            args={"url": origin.url("/static"), "options": {"engine": "http"}},
            timeout=ctx.timeout,
        )
        res = _assert_probe_ok(resp, label="node browserEngine+browserExecutable")
        assert "HTTP Fallback" in (res.get("markdown") or "")


@register_test("R5-02A-T1-03", "SPEC-R5-02A", 1, "cdp", "TypeScript index.d.ts ScraperConfig exposes browserRemote, browserExecutable, browserEngine")
def _test_r5_02a_t1_03(ctx: Any) -> None:
    dts = (REPO_ROOT / "crates" / "pagesift-node" / "index.d.ts").read_text(encoding="utf-8")
    m = re.search(r"export interface ScraperConfig\s*\{(.*?)\n\}", dts, re.DOTALL)
    assert m is not None, "Could not locate ScraperConfig in crates/pagesift-node/index.d.ts"
    block = m.group(1)
    for field in ("browserRemote", "browserExecutable", "browserEngine"):
        assert field in block, f"Missing {field!r} in ScraperConfig of crates/pagesift-node/index.d.ts"


@register_test("R5-02A-T1-04", "SPEC-R5-02A", 1, "cdp", "Rust CLI, Python SDK, and Node SDK produce identical SPA markdown via remote CDP")
def _test_r5_02a_t1_04(ctx: Any) -> None:
    spa_html = fixture_text("html/spa_dynamic.html")
    with MockOriginServer() as origin, MockCdpServer() as cdp:
        origin.add_route("/spa_dynamic.html", body=spa_html)
        cdp.link_origin(origin)

        cfg = ctx.env.write_config({"browser": {"remote": cdp.http_url}})
        cli_res = ctx.env.run_cli(
            ["scrape", origin.url("/spa_dynamic.html"), "--allow-cidr", "127.0.0.0/8", "--engine", "browser", "--format", "json"],
            use_config=True,
            config_path=cfg,
            timeout=ctx.timeout,
        )
        assert_cli_exit(cli_res, 0)
        cli_data = json.loads(cli_res.stdout)["data"]

        py_res = _assert_probe_ok(
            run_py_probe(
                "scrape",
                config={"browserUrl": cdp.ws_url, "allowPrivateNetwork": True},
                args={"url": origin.url("/spa_dynamic.html"), "engine": "browser"},
                timeout=ctx.timeout,
            ),
            label="py remote CDP",
        )
        nd_res = _assert_probe_ok(
            run_node_probe(
                "scrape",
                config={"browserRemote": cdp.ws_url, "allowPrivateNetwork": True},
                args={"url": origin.url("/spa_dynamic.html"), "options": {"engine": "browser"}},
                timeout=ctx.timeout,
            ),
            label="node remote CDP",
        )
        assert cli_data["markdown"] == py_res["markdown"] == nd_res["markdown"]


@register_test("R5-02A-T1-05", "SPEC-R5-02A", 1, "cdp", "check_workflows.py passes and release.yml binaries matrix includes Windows target")
def _test_r5_02a_t1_05(ctx: Any) -> None:
    proc = subprocess.run(
        [sys.executable, "-I", "scripts/check_workflows.py"],
        capture_output=True,
        env=r4_env(),
        cwd=str(REPO_ROOT),
        timeout=ctx.timeout,
    )
    assert proc.returncode == 0, f"check_workflows.py failed: {proc.stderr.decode('utf-8', 'replace')}"
    rel_yml = (REPO_ROOT / ".github" / "workflows" / "release.yml").read_text(encoding="utf-8")
    m = re.search(r"binaries:.*?matrix:\s*include:(.*?)\n\s*runs-on:", rel_yml, re.DOTALL)
    assert m is not None, "Could not locate binaries matrix in .github/workflows/release.yml"
    assert "x86_64-pc-windows-msvc" in m.group(1), (
        "Missing x86_64-pc-windows-msvc in .github/workflows/release.yml binaries release matrix"
    )


@register_test("R5-02A-T2-01", "SPEC-R5-02A", 2, "cdp", "Node browserRemote illegal scheme and SSRF metadata endpoint rejected cleanly")
def _test_r5_02a_t2_01(ctx: Any) -> None:
    r_scheme = run_node_probe(
        "scrape",
        config={"browserRemote": "ftp://127.0.0.1:9222/devtools/browser/1"},
        args={"url": "https://example.com", "options": {"engine": "browser"}},
        timeout=ctx.timeout,
    )
    assert r_scheme.returncode == 0 and r_scheme.ok is False, (
        f"Expected Node rejection for illegal browserRemote scheme (rc={r_scheme.returncode}, ok={r_scheme.ok}): "
        f"code={r_scheme.error_code}, msg={r_scheme.error_message}, stderr={r_scheme.raw_stderr[:300]}"
    )
    assert r_scheme.error_code in ("INVALID_REQUEST", "UNSUPPORTED_OPTION"), (
        f"Unexpected error_code for illegal browserRemote scheme: {r_scheme.error_code!r} "
        f"(msg={r_scheme.error_message}, stderr={r_scheme.raw_stderr[:300]})"
    )
    assert "unknown" not in (r_scheme.error_message or "").lower(), (
        f"browserRemote rejected as unknown option instead of illegal scheme: {r_scheme.error_message}"
    )

    r_ssrf = run_node_probe(
        "scrape",
        config={"browserRemote": "ws://169.254.169.254/devtools/browser/1", "allowPrivateNetwork": False},
        args={"url": "https://example.com", "options": {"engine": "browser", "timeout": 1500}},
        timeout=ctx.timeout,
    )
    assert r_ssrf.returncode == 0 and r_ssrf.ok is False, (
        f"Expected Node rejection for SSRF browserRemote (rc={r_ssrf.returncode}, ok={r_ssrf.ok}): "
        f"code={r_ssrf.error_code}, msg={r_ssrf.error_message}, stderr={r_ssrf.raw_stderr[:300]}"
    )
    assert r_ssrf.error_code in ("SSRF_BLOCKED", "INVALID_REQUEST", "UPSTREAM_ERROR"), (
        f"Unexpected error_code for SSRF browserRemote: {r_ssrf.error_code!r} "
        f"(msg={r_ssrf.error_message}, stderr={r_ssrf.raw_stderr[:300]})"
    )
    assert "unknown" not in (r_ssrf.error_message or "").lower(), (
        f"browserRemote rejected as unknown option instead of SSRF/endpoint check: {r_ssrf.error_message}"
    )


@register_test("R5-02A-T2-02", "SPEC-R5-02A", 2, "cdp", "Node unreachable remote CDP endpoint fails cleanly within < 5s without hanging")
def _test_r5_02a_t2_02(ctx: Any) -> None:
    closed_port = reserve_tcp_port()
    t0 = time.monotonic()
    resp = run_node_probe(
        "scrape",
        config={"browserRemote": f"ws://127.0.0.1:{closed_port}/devtools/browser/1", "allowPrivateNetwork": True},
        args={"url": "https://example.com", "options": {"engine": "browser", "timeout": 2000}},
        timeout=10.0,
    )
    elapsed = time.monotonic() - t0
    assert resp.returncode == 0 and resp.ok is False, (
        f"Expected Node failure for unreachable remote CDP (rc={resp.returncode}, ok={resp.ok}): "
        f"code={resp.error_code}, msg={resp.error_message}, stderr={resp.raw_stderr[:300]}"
    )
    assert "unknown" not in (resp.error_message or "").lower(), (
        f"browserRemote rejected as unknown option: {resp.error_message}"
    )
    assert elapsed < 5.0, f"Unreachable remote CDP hung for {elapsed:.2f}s"


@register_test("R5-02A-T2-03", "SPEC-R5-02A", 2, "cdp", "Node nonexistent browserExecutable throws clean PagesiftError on browser scrape")
def _test_r5_02a_t2_03(ctx: Any) -> None:
    with MockOriginServer() as origin:
        origin.add_route("/p", body="<html><body><div id='app'>Loading</div></body></html>")
        resp = run_node_probe(
            "scrape",
            config={"browserExecutable": "/nonexistent/path/to/chrome", "allowPrivateNetwork": True},
            args={"url": origin.url("/p"), "options": {"engine": "browser", "timeout": 2000}},
            timeout=ctx.timeout,
        )
        assert resp.returncode == 0 and resp.ok is False, (
            f"Expected Node rejection for nonexistent browserExecutable (rc={resp.returncode}, ok={resp.ok}): "
            f"code={resp.error_code}, msg={resp.error_message}, stderr={resp.raw_stderr[:300]}"
        )
        assert "unknown" not in (resp.error_message or "").lower(), (
            f"browserExecutable rejected as unknown option: {resp.error_message}"
        )


@register_test("R5-02A-T2-04", "SPEC-R5-02A", 2, "cdp", "Mutually exclusive browserRemote + browserExecutable rejected in Node & Python")
def _test_r5_02a_t2_04(ctx: Any) -> None:
    py_resp = run_py_probe(
        "scrape",
        config={"browserUrl": "ws://127.0.0.1:9222/x", "browserExecutable": "/usr/bin/true"},
        args={"url": "https://example.com"},
        timeout=ctx.timeout,
    )
    assert py_resp.returncode == 0 and py_resp.ok is False, (
        f"Expected Python rejection for mutually exclusive browserUrl+browserExecutable "
        f"(rc={py_resp.returncode}, ok={py_resp.ok}): "
        f"code={py_resp.error_code}, msg={py_resp.error_message}, stderr={py_resp.raw_stderr[:300]}"
    )
    assert py_resp.error_code == "INVALID_REQUEST", (
        f"Expected INVALID_REQUEST from Python mutual-exclusion check, got {py_resp.error_code!r} "
        f"(msg={py_resp.error_message}, stderr={py_resp.raw_stderr[:300]})"
    )

    nd_resp = run_node_probe(
        "scrape",
        config={"browserRemote": "ws://127.0.0.1:9222/x", "browserExecutable": "/usr/bin/true"},
        args={"url": "https://example.com"},
        timeout=ctx.timeout,
    )
    assert nd_resp.returncode == 0 and nd_resp.ok is False, (
        f"Expected Node rejection for mutually exclusive browserRemote+browserExecutable "
        f"(rc={nd_resp.returncode}, ok={nd_resp.ok}): "
        f"code={nd_resp.error_code}, msg={nd_resp.error_message}, stderr={nd_resp.raw_stderr[:300]}"
    )
    assert nd_resp.error_code == "INVALID_REQUEST", (
        f"Expected INVALID_REQUEST from Node mutual-exclusion check, got {nd_resp.error_code!r} "
        f"(msg={nd_resp.error_message}, stderr={nd_resp.raw_stderr[:300]})"
    )
    assert "unknown" not in (nd_resp.error_message or "").lower(), (
        f"Expected mutual-exclusion error, got unknown-field rejection: {nd_resp.error_message}"
    )


@register_test("R5-02A-T2-05", "SPEC-R5-02A", 2, "cdp", "Node 8 concurrent remote CDP scrapes via Promise.all render distinct pages cleanly")
def _test_r5_02a_t2_05(ctx: Any) -> None:
    with MockOriginServer() as origin, MockCdpServer() as cdp:
        urls = []
        for i in range(8):
            p = f"/spa/{i}"
            origin.add_route(
                p,
                body=f"<html><body><div id='app'>Loading</div><script>document.getElementById('app').innerHTML='<h1>SPA {i}</h1><p>Item {i}</p>';</script></body></html>",
            )
            urls.append(origin.url(p))
        cdp.link_origin(origin)

        resp = run_node_probe(
            "concurrent_scrape",
            config={"browserRemote": cdp.ws_url, "allowPrivateNetwork": True, "requestIntervalMs": 0, "perHostConcurrency": 8},
            args={"urls": urls, "options": {"engine": "browser"}},
            timeout=ctx.timeout,
        )
        res = _assert_probe_ok(resp, label="node 8 concurrent remote CDP")
        docs = res["documents"]
        assert len(docs) == 8
        for i, doc in enumerate(docs):
            assert f"SPA {i}" in doc["markdown"] and f"Item {i}" in doc["markdown"]
