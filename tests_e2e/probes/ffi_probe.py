#!/usr/bin/env python3
"""Opaque-box C FFI probe for PageSift 1.8 E2E suite (pure Python 3.14 stdlib + ctypes)."""

from __future__ import annotations

import base64
import ctypes
import json
import os
import sys
import time
from pathlib import Path
from typing import Any

# Enforce R4 before loading native shared library.
os.environ["CUDA_VISIBLE_DEVICES"] = ""
os.environ["PAGESIFT_GPU"] = "off"
os.environ["PAGESIFT_CONFIG"] = ""

_REPO_ROOT = Path(__file__).resolve().parents[2]


def _emit(payload: dict[str, Any], exit_code: int = 0) -> int:
    sys.stdout.write(json.dumps(payload, ensure_ascii=False) + "\n")
    sys.stdout.flush()
    return exit_code


def _locate_lib() -> Path | None:
    env_lib = os.environ.get("PAGESIFT_FFI_LIB", "").strip()
    if env_lib:
        p = Path(env_lib)
        return p if p.is_file() else None
    for profile in ("quick", "release-fast", "release", "debug"):
        p = _REPO_ROOT / "target" / profile / "libpagesift.so"
        if p.is_file():
            return p
    return None


def _read_rss_bytes() -> int:
    try:
        for line in Path("/proc/self/status").read_text(encoding="utf-8", errors="replace").splitlines():
            if line.startswith("VmRSS:"):
                parts = line.split(":", 1)[1].strip().split()
                if parts:
                    return int(parts[0]) * 1024
    except Exception:
        pass
    return 0


class _FfiClient:
    def __init__(self, lib_path: Path) -> None:
        self.lib_path = lib_path
        self.lib = ctypes.CDLL(str(lib_path))

        # Exact C ABI signatures from crates/pagesift-ffi/include/pagesift.h
        self.lib.pagesift_version.argtypes = []
        self.lib.pagesift_version.restype = ctypes.c_char_p

        self.lib.pagesift_string_free.argtypes = [ctypes.c_void_p]
        self.lib.pagesift_string_free.restype = None

        self.lib.pagesift_engine_new.argtypes = [ctypes.c_char_p, ctypes.POINTER(ctypes.c_void_p)]
        self.lib.pagesift_engine_new.restype = ctypes.c_void_p

        self.lib.pagesift_engine_free.argtypes = [ctypes.c_void_p]
        self.lib.pagesift_engine_free.restype = None

        self.lib.pagesift_scrape.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_char_p]
        self.lib.pagesift_scrape.restype = ctypes.c_void_p

        self.lib.pagesift_parse.argtypes = [
            ctypes.c_void_p,
            ctypes.POINTER(ctypes.c_uint8),
            ctypes.c_size_t,
            ctypes.c_char_p,
            ctypes.c_char_p,
        ]
        self.lib.pagesift_parse.restype = ctypes.c_void_p

        self.lib.pagesift_convert.argtypes = [ctypes.c_char_p, ctypes.c_char_p]
        self.lib.pagesift_convert.restype = ctypes.c_void_p

        self.lib.pagesift_batch.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_char_p]
        self.lib.pagesift_batch.restype = ctypes.c_void_p

        self.lib.pagesift_map.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_char_p]
        self.lib.pagesift_map.restype = ctypes.c_void_p

        self.lib.pagesift_crawl.argtypes = [ctypes.c_void_p, ctypes.c_char_p, ctypes.c_char_p]
        self.lib.pagesift_crawl.restype = ctypes.c_void_p

        self.lib.pagesift_sync.argtypes = [ctypes.c_void_p, ctypes.c_char_p]
        self.lib.pagesift_sync.restype = ctypes.c_void_p

        self.lib.pagesift_graph_query.argtypes = [ctypes.c_void_p, ctypes.c_char_p]
        self.lib.pagesift_graph_query.restype = ctypes.c_void_p

        self.lib.pagesift_context.argtypes = [ctypes.c_void_p, ctypes.c_char_p]
        self.lib.pagesift_context.restype = ctypes.c_void_p

        self.lib.pagesift_resolve.argtypes = [ctypes.c_void_p, ctypes.c_char_p]
        self.lib.pagesift_resolve.restype = ctypes.c_void_p

    def version(self) -> str:
        raw = self.lib.pagesift_version()
        # Static string: MUST NOT free!
        return raw.decode("utf-8", "replace") if raw else "unknown"

    def take_json_str(self, ptr: int | None) -> dict[str, Any]:
        if not ptr:
            return {"success": False, "error_code": "INTERNAL_ERROR", "error_message": "FFI returned NULL pointer"}
        try:
            raw = ctypes.string_at(ptr)
            return json.loads(raw.decode("utf-8", "replace"))
        finally:
            self.lib.pagesift_string_free(ptr)

    def new_engine(self, config: dict[str, Any] | None) -> tuple[int | None, dict[str, Any] | None]:
        err_ptr = ctypes.c_void_p(0)
        cfg_bytes = json.dumps(config, ensure_ascii=False).encode("utf-8") if config else None
        eng = self.lib.pagesift_engine_new(cfg_bytes, ctypes.byref(err_ptr))
        if not eng:
            err_obj = self.take_json_str(err_ptr.value) if err_ptr.value else {
                "success": False,
                "error_code": "INTERNAL_ERROR",
                "error_message": "pagesift_engine_new returned NULL",
            }
            return None, err_obj
        if err_ptr.value:
            self.lib.pagesift_string_free(err_ptr.value)
        return int(eng), None

    def free_engine(self, eng: int | None) -> None:
        self.lib.pagesift_engine_free(eng)


def _to_c_json(obj: Any) -> bytes | None:
    if obj is None:
        return None
    return json.dumps(obj, ensure_ascii=False).encode("utf-8")


def _run_null_safety(ffi: _FfiClient) -> dict[str, Any]:
    # Must not crash on NULL frees
    ffi.lib.pagesift_string_free(None)
    ffi.lib.pagesift_engine_free(None)

    checks: list[dict[str, Any]] = []
    eng, err = ffi.new_engine({"allow_private_network": True})
    if err is not None or eng is None:
        raise RuntimeError(f"Failed to construct engine for null_safety: {err}")
    try:
        cases = [
            ("scrape_null_engine", ffi.take_json_str(ffi.lib.pagesift_scrape(None, b"https://example.com", None))),
            ("scrape_null_url", ffi.take_json_str(ffi.lib.pagesift_scrape(eng, None, None))),
            ("convert_null_html", ffi.take_json_str(ffi.lib.pagesift_convert(None, None))),
            ("parse_null_zero_len", ffi.take_json_str(ffi.lib.pagesift_parse(eng, None, 0, b"empty.txt", None))),
            ("parse_null_nonzero_len", ffi.take_json_str(ffi.lib.pagesift_parse(eng, None, 10, b"bad.txt", None))),
            ("convert_invalid_utf8", ffi.take_json_str(ffi.lib.pagesift_convert(b"\xff\xfe\x80", None))),
        ]
        for name, out in cases:
            checks.append({"case": name, "success": out.get("success"), "error_code": out.get("error_code")})
            if out.get("success") is not False or out.get("error_code") != "INVALID_REQUEST":
                raise AssertionError(f"null_safety check '{name}' expected INVALID_REQUEST, got: {out}")
    finally:
        ffi.free_engine(eng)
    return {"checks": checks}


def _run_lifecycle_stress(ffi: _FfiClient, args: dict[str, Any]) -> dict[str, Any]:
    conv_iters = int(args.get("convert_iterations", 1000))
    eng_iters = int(args.get("engine_iterations", 50))
    html = b"<!DOCTYPE html><html><head><title>FFI</title></head><body><main><p>Stress</p></main></body></html>"

    # Warmup
    for _ in range(25):
        out = ffi.take_json_str(ffi.lib.pagesift_convert(html, None))
        if out.get("success") is not True:
            raise AssertionError(f"warmup convert failed: {out}")

    rss_start = _read_rss_bytes()
    for _ in range(conv_iters):
        out = ffi.take_json_str(ffi.lib.pagesift_convert(html, None))
        if out.get("success") is not True:
            raise AssertionError(f"lifecycle_stress convert failed: {out}")

    for _ in range(eng_iters):
        eng, err = ffi.new_engine({"allow_private_network": True})
        if err is not None or eng is None:
            raise AssertionError(f"lifecycle_stress engine_new failed: {err}")
        ffi.free_engine(eng)

    rss_end = _read_rss_bytes()
    return {
        "convert_iterations": conv_iters,
        "engine_iterations": eng_iters,
        "rss_start_bytes": rss_start,
        "rss_end_bytes": rss_end,
        "rss_delta_bytes": rss_end - rss_start,
    }


def main() -> int:
    lib_path = _locate_lib()
    if lib_path is None:
        return _emit(
            {
                "ok": False,
                "binding": "ffi",
                "version": None,
                "error_type": "MissingBinding",
                "error_code": "FFI_LIB_NOT_FOUND",
                "error_message": "libpagesift.so not found; run cargo build --profile quick -p pagesift-ffi",
            },
            exit_code=2,
        )

    try:
        ffi = _FfiClient(lib_path)
        ver = ffi.version()
    except Exception as exc:
        return _emit(
            {
                "ok": False,
                "binding": "ffi",
                "version": None,
                "error_type": "MissingBinding",
                "error_code": "FFI_LIB_LOAD_ERROR",
                "error_message": str(exc),
            },
            exit_code=2,
        )

    try:
        raw_in = sys.stdin.read()
        req = json.loads(raw_in) if raw_in.strip() else {}
        if not isinstance(req, dict):
            raise ValueError("stdin JSON must be an object")
    except Exception as exc:
        return _emit(
            {
                "ok": False,
                "binding": "ffi",
                "version": ver,
                "error_type": "InvalidRequest",
                "error_code": "INVALID_REQUEST",
                "error_message": f"invalid probe stdin JSON: {exc}",
            },
            exit_code=2,
        )

    op = str(req.get("op", "")).strip()
    config = req.get("config")
    args = req.get("args") or {}

    t0 = time.monotonic()
    try:
        if op == "version":
            res: Any = {"version": ver, "lib_path": str(lib_path)}
        elif op == "convert":
            html_b = (
                base64.b64decode(args["html_b64"])
                if "html_b64" in args
                else str(args.get("html", "")).encode("utf-8")
            )
            opts_b = _to_c_json(args.get("options"))
            res = ffi.take_json_str(ffi.lib.pagesift_convert(html_b, opts_b))
        elif op == "null_safety":
            res = _run_null_safety(ffi)
        elif op == "lifecycle_stress":
            res = _run_lifecycle_stress(ffi, args)
        else:
            eng, err = ffi.new_engine(config if isinstance(config, dict) else None)
            if err is not None or eng is None:
                return _emit(
                    {
                        "ok": False,
                        "binding": "ffi",
                        "version": ver,
                        "error_type": "FfiError",
                        "error_code": (err or {}).get("error_code", "INVALID_REQUEST"),
                        "error_message": (err or {}).get("error_message", "engine creation failed"),
                        "details": (err or {}).get("error"),
                    },
                    exit_code=0,
                )
            try:
                if op == "scrape":
                    url_b = str(args["url"]).encode("utf-8") if args.get("url") is not None else None
                    res = ffi.take_json_str(ffi.lib.pagesift_scrape(eng, url_b, _to_c_json(args.get("options"))))
                elif op == "parse":
                    if "file_path" in args and args["file_path"]:
                        raw_b = Path(args["file_path"]).read_bytes()
                    elif "data_b64" in args and args["data_b64"] is not None:
                        raw_b = base64.b64decode(args["data_b64"])
                    else:
                        raw_b = b""
                    if len(raw_b) == 0:
                        data_ptr = None
                    else:
                        arr_type = ctypes.c_uint8 * len(raw_b)
                        data_ptr = arr_type.from_buffer_copy(raw_b)
                    fname_b = str(args.get("filename", "doc.bin")).encode("utf-8")
                    res = ffi.take_json_str(
                        ffi.lib.pagesift_parse(eng, data_ptr, len(raw_b), fname_b, _to_c_json(args.get("options")))
                    )
                elif op == "batch":
                    res = ffi.take_json_str(
                        ffi.lib.pagesift_batch(eng, _to_c_json(args.get("urls", [])), _to_c_json(args.get("options")))
                    )
                elif op == "map":
                    res = ffi.take_json_str(
                        ffi.lib.pagesift_map(eng, str(args["url"]).encode("utf-8"), _to_c_json(args.get("options")))
                    )
                elif op == "crawl":
                    res = ffi.take_json_str(
                        ffi.lib.pagesift_crawl(eng, str(args["url"]).encode("utf-8"), _to_c_json(args.get("options")))
                    )
                elif op == "sync":
                    res = ffi.take_json_str(ffi.lib.pagesift_sync(eng, _to_c_json(args)))
                elif op == "graph_query":
                    res = ffi.take_json_str(ffi.lib.pagesift_graph_query(eng, _to_c_json(args)))
                elif op == "context":
                    res = ffi.take_json_str(ffi.lib.pagesift_context(eng, _to_c_json(args)))
                elif op == "resolve":
                    res = ffi.take_json_str(ffi.lib.pagesift_resolve(eng, _to_c_json(args)))
                else:
                    return _emit(
                        {
                            "ok": False,
                            "binding": "ffi",
                            "version": ver,
                            "error_type": "InvalidRequest",
                            "error_code": "INVALID_REQUEST",
                            "error_message": f"Unsupported FFI probe op: {op!r}",
                        },
                        exit_code=0,
                    )
            finally:
                ffi.free_engine(eng)

        if isinstance(res, dict) and res.get("success") is False:
            return _emit(
                {
                    "ok": False,
                    "binding": "ffi",
                    "version": ver,
                    "error_type": "FfiError",
                    "error_code": res.get("error_code", "INTERNAL_ERROR"),
                    "error_message": res.get("error_message", str(res)),
                    "details": res.get("error"),
                },
                exit_code=0,
            )

        elapsed_ms = round((time.monotonic() - t0) * 1000.0, 3)
        return _emit(
            {
                "ok": True,
                "binding": "ffi",
                "version": ver,
                "result": res,
                "elapsed_ms": elapsed_ms,
            },
            exit_code=0,
        )
    except Exception as exc:
        return _emit(
            {
                "ok": False,
                "binding": "ffi",
                "version": ver,
                "error_type": type(exc).__name__,
                "error_code": "INTERNAL_ERROR",
                "error_message": str(exc),
            },
            exit_code=0,
        )


if __name__ == "__main__":
    raise SystemExit(main())
