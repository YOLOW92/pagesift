#!/usr/bin/env python3
"""Opaque-box Python SDK probe for PageSift 1.8 E2E suite (runs under benchmarks/venv/bin/python)."""

from __future__ import annotations

import asyncio
import base64
import concurrent.futures
import json
import os
import sys
import time
from pathlib import Path
from typing import Any

# Enforce R4 before importing native extension.
os.environ["CUDA_VISIBLE_DEVICES"] = ""
os.environ["PAGESIFT_GPU"] = "off"
os.environ["PAGESIFT_CONFIG"] = ""


def _emit(payload: dict[str, Any], exit_code: int = 0) -> int:
    sys.stdout.write(json.dumps(payload, ensure_ascii=False) + "\n")
    sys.stdout.flush()
    return exit_code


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


def _json_safe(obj: Any) -> Any:
    if obj is None or isinstance(obj, (bool, int, float, str)):
        return obj
    if isinstance(obj, (bytes, bytearray, memoryview)):
        return base64.b64encode(bytes(obj)).decode("ascii")
    if isinstance(obj, dict):
        return {str(k): _json_safe(v) for k, v in obj.items()}
    if isinstance(obj, (list, tuple)):
        return [_json_safe(v) for v in obj]
    if hasattr(obj, "code") and isinstance(obj, Exception):
        return {
            "code": getattr(obj, "code", "INTERNAL_ERROR"),
            "message": str(getattr(obj, "message", str(obj))),
            "details": _json_safe(getattr(obj, "details", None)),
            "retry_after": getattr(obj, "retry_after", None),
        }
    return str(obj)


def _doc_to_dict(doc: Any) -> dict[str, Any]:
    raw = doc.to_dict() if hasattr(doc, "to_dict") else {}
    out = _json_safe(raw)
    if isinstance(out, dict):
        # Ensure key fields exist consistently even if omitted by to_dict()
        if "content_hash" not in out and hasattr(doc, "content_hash"):
            out["content_hash"] = doc.content_hash
        if "engine" not in out and hasattr(doc, "engine"):
            out["engine"] = doc.engine
        if "canonical_url" not in out and hasattr(doc, "canonical_url"):
            out["canonical_url"] = doc.canonical_url
        if "error_code" not in out and hasattr(doc, "error_code"):
            out["error_code"] = doc.error_code
        if "error_message" not in out and hasattr(doc, "error_message"):
            out["error_message"] = doc.error_message
    return out


_CONFIG_KEY_MAP = {
    "userAgent": "user_agent",
    "allowPrivateNetwork": "allow_private_network",
    "allowCidrs": "allow_cidrs",
    "proxy": "proxy",
    "requestIntervalMs": "request_interval_ms",
    "perHostConcurrency": "per_host_concurrency",
    "maxConcurrency": "max_concurrency",
    "browserExecutable": "browser_executable",
    "browserUrl": "browser_url",
    "browserRemote": "browser_url",
    "browserEngine": "browser_engine",
    "maxBrowsers": "max_browsers",
    "storePath": "store_path",
    "ocr": "ocr",
    "ocrQuality": "ocr_quality",
    "ocrFormulas": "ocr_formulas",
    "modelsDir": "models_dir",
    "gpu": "gpu",
}


def _map_config(cfg: dict[str, Any] | None) -> dict[str, Any]:
    if not cfg:
        return {}
    mapped: dict[str, Any] = {}
    for k, v in cfg.items():
        if v is None:
            continue
        target = _CONFIG_KEY_MAP.get(k, k)
        if target in mapped and k == "browserUrl" and "browserRemote" in cfg:
            continue
        mapped[target] = v
    return mapped


def _extract_scrape_opts(args: dict[str, Any]) -> dict[str, Any]:
    opts: dict[str, Any] = {}
    raw_opts = args.get("options") if isinstance(args.get("options"), dict) else args
    opt_map = {
        "formats": "formats",
        "onlyMainContent": "only_main_content",
        "only_main_content": "only_main_content",
        "engine": "engine",
        "timeout": "timeout",
        "waitFor": "wait_for",
        "wait_for": "wait_for",
        "headers": "headers",
        "includeTags": "include_tags",
        "include_tags": "include_tags",
        "excludeTags": "exclude_tags",
        "exclude_tags": "exclude_tags",
        "ignoreRobotsTxt": "ignore_robots_txt",
        "ignore_robots_txt": "ignore_robots_txt",
        "mobile": "mobile",
        "languages": "languages",
        "proxy": "proxy",
        "ifNoneMatch": "if_none_match",
        "if_none_match": "if_none_match",
        "ifModifiedSince": "if_modified_since",
        "if_modified_since": "if_modified_since",
        "extractSchema": "extract_schema",
        "extract_schema": "extract_schema",
        "maxAge": "max_age",
        "max_age": "max_age",
        "parsers": "parsers",
        "graph": "graph",
    }
    for k, target in opt_map.items():
        if k in raw_opts and raw_opts[k] is not None:
            opts[target] = raw_opts[k]
    return opts


def main() -> int:
    try:
        import pagesift
    except Exception as exc:
        return _emit(
            {
                "ok": False,
                "binding": "python",
                "version": None,
                "error_type": "MissingBinding",
                "error_code": "PY_BINDING_IMPORT_ERROR",
                "error_message": str(exc),
            },
            exit_code=2,
        )

    ver = str(getattr(pagesift, "__version__", "unknown"))

    try:
        raw_in = sys.stdin.read()
        req = json.loads(raw_in) if raw_in.strip() else {}
        if not isinstance(req, dict):
            raise ValueError("stdin JSON must be an object")
    except Exception as exc:
        return _emit(
            {
                "ok": False,
                "binding": "python",
                "version": ver,
                "error_type": "InvalidRequest",
                "error_code": "INVALID_REQUEST",
                "error_message": f"invalid probe stdin JSON: {exc}",
            },
            exit_code=2,
        )

    op = str(req.get("op", "")).strip()
    config = req.get("config") or {}
    args = req.get("args") or {}

    t0 = time.monotonic()
    try:
        if op == "version":
            res: Any = {"version": ver}
        elif op == "convert":
            if "html_b64" in args:
                raw_b = base64.b64decode(args["html_b64"])
                offset = int(args.get("offset", 0))
                if offset > 0:
                    mv = memoryview(raw_b)[offset:]
                    html_str = bytes(mv).decode("utf-8", "replace")
                else:
                    html_str = raw_b.decode("utf-8", "replace")
            else:
                html_str = str(args.get("html", ""))
            doc = pagesift.convert(
                html_str,
                url=args.get("url"),
                only_main_content=bool(args.get("only_main_content", args.get("onlyMainContent", True))),
            )
            res = _doc_to_dict(doc)
        elif op == "arena_stress":
            iters = int(args.get("iterations", 1000))
            warmup = int(args.get("warmup", 50))
            sample_html = str(
                args.get(
                    "html",
                    "<html><head><title>Arena</title></head><body><main><h1>Item</h1><p>Alpha beta gamma.</p></main></body></html>",
                )
            )
            for _ in range(warmup):
                _ = pagesift.convert(sample_html).markdown
            rss_start = _read_rss_bytes()
            for i in range(iters):
                d = pagesift.convert(f"{sample_html}<!-- {i} -->")
                _ = d.markdown
            rss_end = _read_rss_bytes()
            res = {
                "iterations": iters,
                "rss_start_bytes": rss_start,
                "rss_end_bytes": rss_end,
                "rss_delta_bytes": rss_end - rss_start,
            }
        else:
            mapped_cfg = _map_config(config)
            with pagesift.Scraper(**mapped_cfg) as scraper:
                if op == "scrape":
                    opts = _extract_scrape_opts(args)
                    if args.get("async"):
                        doc = asyncio.run(scraper.ascrape(str(args["url"]), **opts))
                    else:
                        doc = scraper.scrape(str(args["url"]), **opts)
                    res = _doc_to_dict(doc)
                elif op == "scrape_many":
                    opts = _extract_scrape_opts(args)
                    conc = int(args.get("concurrency", 16))
                    docs = scraper.scrape_many(list(args.get("urls", [])), concurrency=conc, **opts)
                    res = {"documents": [_doc_to_dict(d) for d in docs]}
                elif op == "parse":
                    if "file_path" in args and args["file_path"]:
                        raw_bytes: bytes | bytearray | memoryview = Path(args["file_path"]).read_bytes()
                    elif "data_b64" in args and args["data_b64"] is not None:
                        raw_bytes = base64.b64decode(args["data_b64"])
                    else:
                        raw_bytes = b""
                    offset = int(args.get("offset", 0))
                    if offset > 0:
                        raw_bytes = memoryview(raw_bytes)[offset:]
                    opts = _extract_scrape_opts(args)
                    doc = scraper.parse(
                        raw_bytes,
                        str(args.get("filename", "doc.bin")),
                        content_type=args.get("content_type", args.get("contentType")),
                        url=args.get("url"),
                        **opts,
                    )
                    res = _doc_to_dict(doc)
                elif op == "parse_many":
                    files = []
                    for item in args.get("files", []):
                        if "file_path" in item:
                            b = Path(item["file_path"]).read_bytes()
                        else:
                            b = base64.b64decode(item.get("data_b64", ""))
                        files.append((b, str(item["filename"])))
                    opts = _extract_scrape_opts(args)
                    conc = int(args.get("concurrency", 16))
                    docs = list(scraper.parse_many(files, concurrency=conc, **opts))
                    res = {"documents": [_doc_to_dict(d) for d in docs]}
                elif op == "crawl":
                    opts = _extract_scrape_opts(args)
                    crawl_iter = scraper.crawl(
                        str(args["url"]),
                        limit=args.get("limit"),
                        max_depth=args.get("max_depth", args.get("maxDepth")),
                        include_paths=args.get("include_paths", args.get("includePaths")),
                        exclude_paths=args.get("exclude_paths", args.get("excludePaths")),
                        crawl_entire_domain=bool(args.get("crawl_entire_domain", args.get("crawlEntireDomain", False))),
                        allow_subdomains=args.get("allow_subdomains", args.get("allowSubdomains")),
                        sitemap=str(args.get("sitemap", "include")),
                        query=args.get("query"),
                        adaptive=bool(args.get("adaptive", False)),
                        max_concurrency=args.get("max_concurrency", args.get("maxConcurrency")),
                        **opts,
                    )
                    docs_out = []
                    cancel_after = args.get("cancel_after")
                    for idx, d in enumerate(crawl_iter, start=1):
                        docs_out.append(_doc_to_dict(d))
                        if cancel_after is not None and idx >= int(cancel_after):
                            crawl_iter.cancel()
                            break
                    res = {
                        "documents": docs_out,
                        "summary": _json_safe(crawl_iter.summary),
                        "pages": crawl_iter.pages,
                        "errors": crawl_iter.errors,
                    }
                elif op == "map":
                    links = scraper.map(
                        str(args["url"]),
                        limit=args.get("limit"),
                        search=args.get("search"),
                        sitemap=str(args.get("sitemap", "include")),
                        ignore_robots_txt=bool(args.get("ignore_robots_txt", args.get("ignoreRobotsTxt", False))),
                    )
                    res = {"links": _json_safe(links)}
                elif op == "sync":
                    res = _json_safe(scraper.sync(args))
                elif op == "query_graph":
                    res = _json_safe(scraper.query_graph(args))
                elif op == "context":
                    res = _json_safe(scraper.context(args))
                elif op == "resolve":
                    res = _json_safe(scraper.resolve(args))
                elif op == "concurrent_scrape":
                    urls = list(args.get("urls", []))
                    threads = int(args.get("threads", max(1, len(urls))))
                    opts = _extract_scrape_opts(args)

                    def _one(u: str) -> dict[str, Any]:
                        return _doc_to_dict(scraper.scrape(u, **opts))

                    with concurrent.futures.ThreadPoolExecutor(max_workers=threads) as pool:
                        docs_out = list(pool.map(_one, urls))
                    res = {"documents": docs_out}
                elif op in ("mesh", "compute", "runtime"):
                    fn = getattr(scraper, op, None)
                    if fn is None:
                        return _emit(
                            {
                                "ok": False,
                                "binding": "python",
                                "version": ver,
                                "error_type": "UnsupportedOption",
                                "error_code": "UNSUPPORTED_OPTION",
                                "error_message": f"Python Scraper does not yet expose '{op}'",
                            },
                            exit_code=0,
                        )
                    res = _json_safe(fn(args))
                else:
                    return _emit(
                        {
                            "ok": False,
                            "binding": "python",
                            "version": ver,
                            "error_type": "InvalidRequest",
                            "error_code": "INVALID_REQUEST",
                            "error_message": f"Unsupported probe op: {op!r}",
                        },
                        exit_code=0,
                    )

        elapsed_ms = round((time.monotonic() - t0) * 1000.0, 3)
        return _emit(
            {
                "ok": True,
                "binding": "python",
                "version": ver,
                "result": res,
                "elapsed_ms": elapsed_ms,
            },
            exit_code=0,
        )
    except pagesift.PagesiftError as exc:
        return _emit(
            {
                "ok": False,
                "binding": "python",
                "version": ver,
                "error_type": type(exc).__name__,
                "error_code": getattr(exc, "code", "INTERNAL_ERROR"),
                "error_message": getattr(exc, "message", str(exc)),
                "details": _json_safe(getattr(exc, "details", None)),
                "retry_after": getattr(exc, "retry_after", None),
            },
            exit_code=0,
        )
    except (TypeError, ValueError) as exc:
        return _emit(
            {
                "ok": False,
                "binding": "python",
                "version": ver,
                "error_type": type(exc).__name__,
                "error_code": "INVALID_REQUEST",
                "error_message": str(exc),
            },
            exit_code=0,
        )
    except Exception as exc:
        return _emit(
            {
                "ok": False,
                "binding": "python",
                "version": ver,
                "error_type": type(exc).__name__,
                "error_code": getattr(exc, "code", "INTERNAL_ERROR"),
                "error_message": str(exc),
            },
            exit_code=0,
        )


if __name__ == "__main__":
    raise SystemExit(main())
