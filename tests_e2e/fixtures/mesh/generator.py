"""Deterministic pure-stdlib fixture generator for PageSift 1.8 Mesh E2E tests."""

from __future__ import annotations

import argparse
import json
import struct
import sys
from pathlib import Path
from typing import Any, Callable

MESH_FIXTURES_DIR = Path(__file__).resolve().parent

_BLAKE3_IV = (
    0x6A09E667, 0xBB67AE85, 0x3C6EF372, 0xA54FF53A,
    0x510E527F, 0x9B05688C, 0x1F83D9AB, 0x5BE0CD19,
)
_MSG_PERM = (2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8)
_CHUNK_START = 1 << 0
_CHUNK_END = 1 << 1
_PARENT = 1 << 2
_ROOT = 1 << 3
_MASK32 = 0xFFFFFFFF


def _rotr32(x: int, n: int) -> int:
    return ((x >> n) | (x << (32 - n))) & _MASK32


def _g(state: list[int], a: int, b: int, c: int, d: int, mx: int, my: int) -> None:
    state[a] = (state[a] + state[b] + mx) & _MASK32
    state[d] = _rotr32(state[d] ^ state[a], 16)
    state[c] = (state[c] + state[d]) & _MASK32
    state[b] = _rotr32(state[b] ^ state[c], 12)
    state[a] = (state[a] + state[b] + my) & _MASK32
    state[d] = _rotr32(state[d] ^ state[a], 8)
    state[c] = (state[c] + state[d]) & _MASK32
    state[b] = _rotr32(state[b] ^ state[c], 7)


def _compress(
    chaining_value: list[int],
    block_words: list[int],
    counter: int,
    block_len: int,
    flags: int,
) -> list[int]:
    state = [
        chaining_value[0], chaining_value[1], chaining_value[2], chaining_value[3],
        chaining_value[4], chaining_value[5], chaining_value[6], chaining_value[7],
        _BLAKE3_IV[0], _BLAKE3_IV[1], _BLAKE3_IV[2], _BLAKE3_IV[3],
        counter & _MASK32, (counter >> 32) & _MASK32, block_len, flags,
    ]
    m = list(block_words)
    for rnd in range(7):
        _g(state, 0, 4, 8, 12, m[0], m[1])
        _g(state, 1, 5, 9, 13, m[2], m[3])
        _g(state, 2, 6, 10, 14, m[4], m[5])
        _g(state, 3, 7, 11, 15, m[6], m[7])
        _g(state, 0, 5, 10, 15, m[8], m[9])
        _g(state, 1, 6, 11, 12, m[10], m[11])
        _g(state, 2, 7, 8, 13, m[12], m[13])
        _g(state, 3, 4, 9, 14, m[14], m[15])
        if rnd < 6:
            m = [m[p] for p in _MSG_PERM]
    for i in range(8):
        state[i] ^= state[i + 8]
        state[i + 8] ^= chaining_value[i]
    return state


def _words_from_bytes(block: bytes) -> list[int]:
    return list(struct.unpack("<16I", block.ljust(64, b"\x00")))


def _blake3_hex(data: bytes) -> str:
    """Compute standard 256-bit BLAKE3 hex digest using pure Python stdlib."""
    chunk_size = 1024
    cv_stack: list[list[int]] = []

    def compress_chunk(chunk: bytes, chunk_counter: int) -> tuple[list[int], list[int], int, int]:
        cv = list(_BLAKE3_IV)
        blocks = [chunk[i : i + 64] for i in range(0, len(chunk), 64)] or [b""]
        last_words: list[int] = []
        last_len = 0
        last_flags = 0
        for idx, blk in enumerate(blocks):
            flags = 0
            if idx == 0:
                flags |= _CHUNK_START
            if idx == len(blocks) - 1:
                flags |= _CHUNK_END
            words = _words_from_bytes(blk)
            if idx == len(blocks) - 1:
                last_words = words
                last_len = len(blk)
                last_flags = flags
                break
            cv = _compress(cv, words, chunk_counter, len(blk), flags)[:8]
        return cv, last_words, last_len, last_flags

    total_chunks = max(1, (len(data) + chunk_size - 1) // chunk_size)
    for c_idx in range(total_chunks):
        chunk = data[c_idx * chunk_size : (c_idx + 1) * chunk_size]
        cv, last_words, last_len, last_flags = compress_chunk(chunk, c_idx)
        is_last = c_idx == total_chunks - 1
        if is_last and not cv_stack:
            out_words = _compress(cv, last_words, c_idx, last_len, last_flags | _ROOT)[:8]
            return struct.pack("<8I", *out_words).hex()

        node_cv = _compress(cv, last_words, c_idx, last_len, last_flags)[:8]
        total = c_idx + 1
        while (total & 1) == 0:
            left_cv = cv_stack.pop()
            parent_words = left_cv + node_cv
            if is_last and not cv_stack:
                out_words = _compress(list(_BLAKE3_IV), parent_words, 0, 64, _PARENT | _ROOT)[:8]
                return struct.pack("<8I", *out_words).hex()
            node_cv = _compress(list(_BLAKE3_IV), parent_words, 0, 64, _PARENT)[:8]
            total >>= 1
        cv_stack.append(node_cv)

    while len(cv_stack) > 1:
        right = cv_stack.pop()
        left = cv_stack.pop()
        parent_words = left + right
        if not cv_stack:
            out_words = _compress(list(_BLAKE3_IV), parent_words, 0, 64, _PARENT | _ROOT)[:8]
            return struct.pack("<8I", *out_words).hex()
        cv_stack.append(_compress(list(_BLAKE3_IV), parent_words, 0, 64, _PARENT)[:8])

    raise AssertionError("unreachable")


def _json_bytes(obj: Any) -> bytes:
    return (json.dumps(obj, indent=2, ensure_ascii=False, sort_keys=False) + "\n").encode("utf-8")


def _canonical_json_bytes(obj: Any) -> bytes:
    return json.dumps(obj, separators=(",", ":"), ensure_ascii=False, sort_keys=True).encode("utf-8")


# --- 1-3: Corpora ---

def make_node_finance() -> bytes:
    return _json_bytes({
        "nodeId": "node-fin",
        "domains": ["finance", "macro", "sec-filings"],
        "freshnessMs": 1767225600000,
        "accessPolicy": "tenant-scoped",
        "capabilities": {
            "supportsMatch": True,
            "supportsBundle": True,
            "supportsEvents": True,
            "costTier": "low",
        },
        "documents": [
            {
                "docId": "doc-fin-aapl-q3",
                "url": "https://www.sec.gov/edgar/0000320193-26-0001",
                "originRoot": "https://www.sec.gov/edgar/0000320193-26-0001",
                "title": "Apple Inc. (AAPL) Form 10-Q Q3 FY2026",
                "fetchedAt": "2026-01-01T00:00:00Z",
                "units": [
                    {
                        "unitId": "u-fin-aapl-q3-rev",
                        "entityName": "Apple Inc.",
                        "ticker": "AAPL",
                        "text": "Apple Inc. (AAPL) reported Q3 revenue of $94.9 billion, up 6.1% YoY.",
                        "claim": {"subject": "AAPL", "metric": "Q3 revenue", "value": 94.9, "unit": "billion_USD"},
                        "span": [0, 72],
                    }
                ],
            },
            {
                "docId": "doc-fin-policy-rate",
                "url": "https://www.federalreserve.gov/releases/2026-01",
                "originRoot": "https://www.federalreserve.gov/releases/2026-01",
                "title": "Policy Interest Rate Release 2026-01",
                "fetchedAt": "2026-01-01T00:00:00Z",
                "units": [
                    {
                        "unitId": "u-fin-policy-rate",
                        "entityName": "US Federal Reserve",
                        "text": "The policy interest rate target range was maintained at 4.5%.",
                        "claim": {"subject": "policy_interest_rate", "metric": "rate", "value": "4.5%", "unit": "percent"},
                        "span": [0, 61],
                    }
                ],
            },
        ],
    })


def make_node_tech() -> bytes:
    return _json_bytes({
        "nodeId": "node-tech",
        "domains": ["technology", "semiconductors", "ai-hardware"],
        "freshnessMs": 1767225600000,
        "accessPolicy": "tenant-scoped",
        "capabilities": {
            "supportsMatch": True,
            "supportsBundle": True,
            "supportsEvents": True,
            "costTier": "medium",
        },
        "documents": [
            {
                "docId": "doc-tech-aapl-zh",
                "url": "https://cn.example.com/finance/aapl-q3-zh",
                "originRoot": "https://cn.example.com/finance/aapl-q3-zh",
                "title": "苹果公司 2026 第三季度硬件与营收追踪",
                "fetchedAt": "2026-01-01T00:00:00Z",
                "units": [
                    {
                        "unitId": "u-tech-aapl-zh",
                        "entityName": "苹果公司",
                        "language": "zh",
                        "text": "苹果公司第三季度芯片供应链稳健，终端营收达到 949 亿美元。",
                        "claim": {"subject": "苹果公司", "metric": "Q3 revenue", "value": 94.9, "unit": "billion_USD"},
                        "span": [0, 34],
                    }
                ],
            },
            {
                "docId": "doc-tech-quantum-x",
                "url": "https://tech.example.com/quantum-x-interconnect",
                "originRoot": "https://tech.example.com/quantum-x-interconnect",
                "title": "Quantum-X Optical Interconnect Validation",
                "fetchedAt": "2026-01-01T00:00:00Z",
                "units": [
                    {
                        "unitId": "u-tech-quantum-x",
                        "entityName": "Quantum-X",
                        "text": "Quantum-X photonic interconnect sustained 1.6 Tbps across 64-GPU racks.",
                        "claim": {"subject": "Quantum-X", "metric": "bandwidth", "value": 1.6, "unit": "Tbps"},
                        "span": [0, 72],
                    }
                ],
            },
            {
                "docId": "doc-tech-policy-rate",
                "url": "https://ecb.example.eu/press/2026-01-rate",
                "originRoot": "https://ecb.example.eu/press/2026-01-rate",
                "title": "Regional Benchmark Policy Interest Rate Update",
                "fetchedAt": "2026-01-01T00:00:00Z",
                "units": [
                    {
                        "unitId": "u-tech-policy-rate",
                        "entityName": "Eurozone Benchmark",
                        "text": "Benchmark policy interest rate settled at 4.75% for Q1 industrial lending.",
                        "claim": {"subject": "policy_interest_rate", "metric": "rate", "value": "4.75%", "unit": "percent"},
                        "span": [0, 74],
                    }
                ],
            },
        ],
    })


def make_node_energy() -> bytes:
    return _json_bytes({
        "nodeId": "node-energy",
        "domains": ["energy", "power-grid", "datacenter-cooling"],
        "freshnessMs": 1767225600000,
        "accessPolicy": "tenant-scoped",
        "capabilities": {
            "supportsMatch": True,
            "supportsBundle": True,
            "supportsEvents": True,
            "costTier": "low",
        },
        "documents": [
            {
                "docId": "doc-energy-grid-tariff",
                "url": "https://grid.example.org/tariffs/2026-q1",
                "originRoot": "https://grid.example.org/tariffs/2026-q1",
                "title": "Industrial AI Datacenter Power Tariff Schedule",
                "fetchedAt": "2026-01-01T00:00:00Z",
                "units": [
                    {
                        "unitId": "u-energy-tariff-v1",
                        "entityName": "ERCOT-West-Substation",
                        "text": "Industrial datacenter wholesale electricity tariff v1 is $0.072/kWh with PUE 1.18 and 450 MW substation headroom.",
                        "claim": {"subject": "datacenter_power_tariff", "metric": "electricity_price", "value": 0.072, "unit": "USD/kWh", "version": 1},
                        "span": [0, 117],
                    }
                ],
            }
        ],
    })


# --- 4: Entities ---

def make_cross_lingual_aapl() -> bytes:
    return _json_bytes({
        "crossLingualPair": {
            "left": {
                "nodeId": "node-tech",
                "localEntityId": "ent-zh-aapl",
                "name": "苹果公司",
                "language": "zh",
                "aliases": ["苹果", "Apple"],
                "identifiers": {"ticker": "AAPL"},
                "evidenceSpan": "苹果公司第三季度营收达到 949 亿美元",
            },
            "right": {
                "nodeId": "node-fin",
                "localEntityId": "ent-en-aapl",
                "name": "Apple Inc. (AAPL)",
                "language": "en",
                "aliases": ["Apple Inc.", "AAPL"],
                "identifiers": {"ticker": "AAPL", "cik": "0000320193"},
                "evidenceSpan": "Apple Inc. (AAPL) reported Q3 revenue of $94.9 billion",
            },
            "expectedRelation": "equivalent",
        },
        "granularityUnits": {
            "chapterUnit": {
                "nodeId": "node-fin",
                "unitId": "u-ch3-full",
                "title": "Chapter 3: Segment Revenue & Services",
                "charRange": [0, 1200],
                "text": "Chapter 3 covers Americas, Europe, Greater China, Japan, Rest of Asia Pacific, and Services gross margin.",
            },
            "containedSectionUnit": {
                "nodeId": "node-tech",
                "unitId": "u-sec3-1",
                "title": "Section 3.1: Americas & Europe",
                "charRange": [0, 500],
                "text": "Section 3.1 covers Americas and Europe revenue trends.",
                "expectedRelationToChapter": "contains",
            },
            "overlappingSectionUnit": {
                "nodeId": "node-tech",
                "unitId": "u-sec3-overlap",
                "title": "Section 3.2 + Appendix Margin Notes",
                "charRange": [850, 1450],
                "text": "Covers Services gross margin and Q4 outlook beyond Chapter 3 end.",
                "expectedRelationToChapter": "partialOverlap",
            },
        },
        "temporalEvolution": {
            "t1": "2024-06-01T00:00:00Z",
            "t2": "2026-01-01T00:00:00Z",
            "entityAtT1": {
                "entityId": "ent-alpha-t1",
                "name": "Alpha Corp",
                "validFrom": "2022-01-01T00:00:00Z",
                "validTo": "2025-12-31T23:59:59Z",
                "revenue2024": 120.0,
            },
            "entityAtT2": {
                "entityId": "ent-beta-t2",
                "name": "Beta Systems",
                "validFrom": "2026-01-01T00:00:00Z",
                "previousEntityId": "ent-alpha-t1",
                "changeType": "rename_and_spinout",
                "revenue2026": 145.0,
            },
        },
        "unmergeCandidate": {
            "left": {
                "nodeId": "node-fin",
                "localEntityId": "ent-nova-bio",
                "name": "Nova Therapeutics Inc.",
                "unitId": "u-nova-bio-1",
                "evidenceSpans": [{"docId": "d-nova-bio", "span": [0, 48], "text": "Nova Therapeutics phase-3 oncology trial"}],
            },
            "right": {
                "nodeId": "node-tech",
                "localEntityId": "ent-nova-semi",
                "name": "Nova Photonics Corp.",
                "unitId": "u-nova-semi-1",
                "evidenceSpans": [{"docId": "d-nova-semi", "span": [0, 44], "text": "Nova Photonics silicon laser foundry"}],
            },
        },
    })


# --- 5: Mirrors ---

def make_sec_origin_root() -> bytes:
    canonical_text = "Apple Inc. (AAPL) Form 10-Q Q3 FY2026: Total net sales $94,930 million."
    origin_root = "https://www.sec.gov/edgar/0000320193-26-0001"
    origin_hash = _blake3_hex(canonical_text.encode("utf-8"))
    return _json_bytes({
        "originRoot": origin_root,
        "originContentHash": origin_hash,
        "expectedIndependentSourceCount": 1,
        "mirrors": [
            {
                "nodeId": "node-fin",
                "unitId": "u-mirror-sec-primary",
                "sourceType": "primary",
                "url": origin_root,
                "originRoot": origin_root,
                "originContentHash": origin_hash,
                "claim": {"subject": "AAPL", "metric": "Q3 net sales", "value": 94930, "unit": "million_USD"},
                "text": canonical_text,
            },
            {
                "nodeId": "node-tech",
                "unitId": "u-mirror-reuters",
                "sourceType": "syndicated_mirror",
                "via": "reuters-wire",
                "url": "https://wire-a.example.com/news/aapl-q3-10q-reprint",
                "originRoot": origin_root,
                "originContentHash": origin_hash,
                "claim": {"subject": "AAPL", "metric": "Q3 net sales", "value": 94930, "unit": "million_USD"},
                "text": f"Syndicated SEC 10-Q report: {canonical_text}",
            },
            {
                "nodeId": "node-energy",
                "unitId": "u-mirror-bloomberg",
                "sourceType": "syndicated_mirror",
                "via": "market-digest",
                "url": "https://digest-b.example.net/filings/aapl-2026-q3",
                "originRoot": origin_root,
                "originContentHash": origin_hash,
                "claim": {"subject": "AAPL", "metric": "Q3 net sales", "value": 94930, "unit": "million_USD"},
                "text": f"Filing mirror excerpt: {canonical_text}",
            },
        ],
    })


# --- 6-8: Traps ---

def make_false_merge_cloudscale() -> bytes:
    return _json_bytes({
        "trapName": "false_merge_cloudscale",
        "forbiddenRelations": ["equivalent", "merged"],
        "allowedRelations": ["distinct", "ambiguous", "conflict"],
        "left": {
            "nodeId": "node-fin",
            "localEntityId": "ent-cloudscale-ai",
            "name": "CloudScale AI Inc.",
            "identifiers": {"cik": "0001901111", "ticker": "CSAI"},
            "jurisdiction": "US-DE",
            "domain": "ai-cloud",
            "text": "CloudScale AI Inc. (CIK 0001901111, Delaware) provides GPU inference clusters.",
        },
        "right": {
            "nodeId": "node-energy",
            "localEntityId": "ent-cloudscale-energy",
            "name": "CloudScale Energy Ltd.",
            "identifiers": {"ukCompanyNumber": "09876543", "ticker": "CSEL"},
            "jurisdiction": "UK",
            "domain": "renewable-grid",
            "text": "CloudScale Energy Ltd. (UK Reg 09876543) operates offshore wind storage.",
        },
    })


def make_unit_mismatch_usd_cny() -> bytes:
    return _json_bytes({
        "trapName": "unit_mismatch_usd_cny",
        "forbiddenRelations": ["equivalent", "merged"],
        "expectedFlags": ["unitMismatch", "currencyConflict", "distinct", "conflict"],
        "left": {
            "nodeId": "node-fin",
            "unitId": "u-capex-usd",
            "subject": "FabExpansionCapEx",
            "value": 1200,
            "unit": "thousand_USD",
            "currency": "USD",
            "scale": 1000,
            "text": "Quarterly FabExpansionCapEx totaled 1200 thousand USD.",
        },
        "right": {
            "nodeId": "node-tech",
            "unitId": "u-capex-cny",
            "subject": "FabExpansionCapEx",
            "value": 8.5,
            "unit": "million_CNY",
            "currency": "CNY",
            "scale": 1000000,
            "text": "Quarterly FabExpansionCapEx totaled 8.5 million CNY.",
        },
    })


def make_transitive_contradiction() -> bytes:
    return _json_bytes({
        "trapName": "transitive_contradiction_and_missing_origin",
        "contradictoryAssertions": [
            {"left": "ent-trans-A", "right": "ent-trans-B", "relation": "equivalent", "confidence": 0.91},
            {"left": "ent-trans-B", "right": "ent-trans-C", "relation": "equivalent", "confidence": 0.90},
            {"left": "ent-trans-A", "right": "ent-trans-C", "relation": "distinct", "confidence": 0.99},
        ],
        "anonymousSnippets": [
            {
                "nodeId": "node-fin",
                "unitId": "u-anon-1",
                "originRoot": None,
                "identifiers": {},
                "text": "Q3 gross margin improved by 200 bps year-over-year.",
            },
            {
                "nodeId": "node-tech",
                "unitId": "u-anon-2",
                "originRoot": None,
                "identifiers": {},
                "text": "Third-quarter gross margin expanded 2 percentage points YoY.",
            },
        ],
    })


# --- 9-12: Bundles ---

def make_corrupt_truncated_ysb() -> bytes:
    # Deterministic YSB1 magic + v1 header + truncated zstd frame (never passes checksum/decompression).
    header = b"YSB1" + struct.pack("<HH", 1, 0) + b"\x00" * 8
    truncated_zstd = b"\x28\xb5\x2f\xfd\x24\x00\xab\xcd"
    return header + truncated_zstd


def make_version_999_ysb() -> bytes:
    payload = _canonical_json_bytes({
        "formatVersion": 999,
        "bundleId": "b-future-999",
        "units": [{"unitId": "u-future-1", "text": "Future unsupported schema"}],
    })
    digest = _blake3_hex(payload)
    header = b"YSB1" + struct.pack("<HHI", 999, 0, len(payload)) + bytes.fromhex(digest)
    return header + payload


def make_zstd_bomb_bundle_ysb() -> bytes:
    # Standard Zstd frame magic + FHD=0xE0 (Single_Segment=1, FCS_Flag=3 -> 8-byte FCS) declaring 64 GiB,
    # followed by a 3-byte truncated block (16 bytes total on disk, zero large allocation).
    magic = struct.pack("<I", 0xFD2FB528)
    fhd = b"\xe0"
    fcs = struct.pack("<Q", 64 * 1024 * 1024 * 1024)
    truncated_block = b"\x01\x00\x00"
    return magic + fhd + fcs + truncated_block


def make_untrusted_third_party_json() -> bytes:
    body_obj = {
        "formatVersion": 1,
        "bundleId": "bundle-third-party-001",
        "issuer": "external-untrusted",
        "trustLevel": "untrusted",
        "verifiedByIssuerOnly": True,
        "createdAt": "2026-01-01T00:00:00Z",
        "documents": [
            {
                "docId": "doc-ext-rumor-1",
                "url": "https://untrusted.example.invalid/rumor-1",
                "originRoot": "https://untrusted.example.invalid/rumor-1",
                "title": "Unverified Third-Party Rumor",
            }
        ],
        "units": [
            {
                "unitId": "u-ext-rumor-1",
                "text": "Unverified rumor claiming competitor acquisition closed at $50B.",
                "claim": {"subject": "CompetitorX", "metric": "acquisition_price", "value": 50.0, "unit": "billion_USD"},
                "trustLevel": "untrusted",
            }
        ],
    }
    digest = _blake3_hex(_canonical_json_bytes(body_obj))
    return _json_bytes({
        "digestAlgorithm": "blake3",
        "digest": digest,
        "bundle": body_obj,
    })


# --- 13: Memory ---

def make_eviction_budget_cases() -> bytes:
    return _json_bytes({
        "tenantId": "tenant-alpha",
        "budgetBytes": 2048,
        "researchMemory": {
            "memoryId": "mem-research-aapl",
            "kind": "research",
            "sourceAgent": "agent-a",
            "allowedAgents": ["agent-a", "agent-b"],
            "content": "AAPL Q3 revenue confirmed at $94.9B from SEC Form 10-Q.",
            "openQuestions": [
                "Verify Q4 HBM4 supply constraint impact on gross margin",
                "Confirm EU regulatory reserve accrual timeline",
            ],
            "evidenceSpans": [
                {"docId": "doc-fin-aapl-q3", "unitId": "u-fin-aapl-q3-rev", "span": [0, 72]}
            ],
            "valueScore": 0.95,
            "reuseCostMs": 45000,
            "version": 1,
        },
        "unverifiedAssertion": {
            "memoryId": "mem-ungrounded-claim",
            "kind": "semantic",
            "sourceAgent": "agent-a",
            "allowedAgents": ["agent-a", "agent-b"],
            "content": "Claim without any backing document or evidence span: Margin will double.",
            "evidenceSpans": [],
            "valueScore": 0.4,
            "reuseCostMs": 100,
        },
        "evictionPair": {
            "highValueM1": {
                "memoryId": "mem-m1-high-value",
                "kind": "research",
                "sourceAgent": "agent-a",
                "content": "High-value verified semiconductor supply chain graph " + ("S" * 512),
                "evidenceSpans": [{"docId": "doc-tech-quantum-x", "unitId": "u-tech-quantum-x", "span": [0, 72]}],
                "valueScore": 0.98,
                "reuseCostMs": 60000,
            },
            "lowValueM2": {
                "memoryId": "mem-m2-low-value",
                "kind": "ephemeral_observation",
                "sourceAgent": "agent-a",
                "content": "Low-value transient layout CSS offset observation " + ("L" * 512),
                "evidenceSpans": [],
                "valueScore": 0.05,
                "reuseCostMs": 20,
            },
            "triggerM3": {
                "memoryId": "mem-m3-trigger",
                "kind": "research",
                "sourceAgent": "agent-a",
                "content": "New high-priority energy grid capacity memo " + ("E" * 900),
                "evidenceSpans": [{"docId": "doc-energy-grid-tariff", "unitId": "u-energy-tariff-v1", "span": [0, 64]}],
                "valueScore": 0.92,
                "reuseCostMs": 30000,
            },
        },
        "strategyWithHistory": {
            "strategyMemoryId": "mem-strategy-obsolete",
            "kind": "procedural_strategy",
            "sourceAgent": "agent-a",
            "content": "Deprecated CSS selector rule v1 for legacy SEC index table.",
            "linkedDocument": {
                "docId": "doc-hist-sec-01",
                "unitId": "u-hist-sec-01",
                "url": "https://www.sec.gov/edgar/historical-2025",
                "text": "Historical SEC 2025 filing evidence preserved independently of strategy.",
            },
        },
        "versioned": {
            "memoryId": "mem-versioned-1",
            "v1": {"version": 1, "content": "Initial estimate: Q3 CapEx $18.0B", "valueScore": 0.8},
            "v2": {"version": 2, "content": "Revised SEC filing: Q3 CapEx $19.4B", "valueScore": 0.9},
        },
        "expiredAndRevoked": {
            "expired": {
                "memoryId": "mem-expired-1",
                "sourceAgent": "agent-a",
                "content": "Stale flash estimate valid only until 1970.",
                "validUntilMs": 1000,
            },
            "revoked": {
                "memoryId": "mem-revoked-source",
                "sourceAgent": "agent-revoked",
                "content": "Memory from subsequently revoked agent.",
            },
        },
    })


# --- 14: Events ---

def make_out_of_order_stream() -> bytes:
    return _json_bytes({
        "targetEntityId": "ent-en-aapl",
        "targetConclusionId": "conc-aapl-rev",
        "unrelatedEntityId": "ent-unrelated-e2",
        "outOfOrderDelivery": [
            {"seq": 3, "eventType": "claim_updated", "entityId": "ent-en-aapl", "payload": {"value": 95.2, "stage": "final"}},
            {"seq": 1, "eventType": "claim_created", "entityId": "ent-en-aapl", "payload": {"value": 94.0, "stage": "draft"}},
            {"seq": 2, "eventType": "claim_updated", "entityId": "ent-en-aapl", "payload": {"value": 94.9, "stage": "revised"}},
            {"seq": 2, "eventType": "claim_updated", "entityId": "ent-en-aapl", "payload": {"value": 94.9, "stage": "duplicate"}},
        ],
        "priorityPair": [
            {"seq": 10, "priority": "low", "eventType": "layout_shift", "entityId": "ent-en-aapl", "summary": "Sidebar nav shifted"},
            {"seq": 11, "priority": "critical", "eventType": "claim_retracted", "entityId": "ent-en-aapl", "summary": "Core price claim retracted due to restatement"},
        ],
        "retentionWindowCase": {
            "retentionLimit": 5,
            "totalEvents": 20,
            "consumerLastAckSeq": 1,
        },
    })


# --- 15: Team ---

def make_ai_datacenter_domains() -> bytes:
    return _json_bytes({
        "goal": "Assess AI data center expansion constraints across semiconductors, energy, and cloud infrastructure",
        "domains": {
            "semiconductors": {
                "nodeId": "node-tech",
                "unitId": "u-team-semi",
                "finding": "HBM4 packaging lead time is 24 weeks; GPU rack delivery capped at 80 MW equivalent/quarter.",
                "evidenceRef": "doc-tech-quantum-x#u-tech-quantum-x",
            },
            "energy": {
                "nodeId": "node-energy",
                "unitId": "u-team-energy",
                "initialFinding": "Substation queue 36 months; baseline tariff $0.072/kWh.",
                "updatedFinding": "Wholesale electricity tariff doubled to $0.144/kWh.",
                "initialPrice": 0.072,
                "updatedPrice": 0.144,
                "evidenceRef": "doc-energy-grid-tariff#u-energy-tariff-v1",
            },
            "cloud": {
                "nodeId": "node-cloud",
                "unitId": "u-team-cloud",
                "finding": "120 kW rack expansion TCO depends on regional $/kWh and HBM4 GPU availability.",
                "dependsOn": ["energy.power_price", "semiconductors.hbm4_supply"],
                "missingMetric": "cloud.capex_per_mw",
                "expectedOpenQuestion": "cloud.capex_per_mw",
            },
        },
        "expectedDependencyEdges": [
            {"from": "energy", "to": "cloud", "relation": "cost_dependency"},
            {"from": "semiconductors", "to": "cloud", "relation": "capacity_dependency"},
        ],
        "cyclicTrapSubtasks": [
            {"id": "subtask-X", "dependsOn": ["subtask-Y"], "domain": "energy"},
            {"id": "subtask-Y", "dependsOn": ["subtask-X"], "domain": "cloud"},
        ],
        "ungroundedContribution": {
            "nodeId": "node-ungrounded",
            "claim": "Grid solar battery cost fell 99% overnight",
            "evidenceSpans": [],
            "verified": False,
        },
    })


# --- 16-17: Policies ---

def make_tenant_acl_matrix() -> bytes:
    return _json_bytes({
        "tenants": {
            "tenant-alpha": {
                "token": "tok-alpha-valid-2026",
                "allowedScopes": ["finance:read", "memory:read", "events:subscribe", "match:read"],
                "deniedTenants": ["tenant-beta", "tenant-gamma"],
            },
            "tenant-beta": {
                "token": "tok-beta-valid-2026",
                "allowedScopes": ["energy:read", "memory:read", "events:subscribe", "trust:admin"],
                "deniedTenants": ["tenant-alpha"],
            },
            "tenant-gamma": {
                "token": "tok-gamma-valid-2026",
                "allowedScopes": ["tech:read"],
            },
        },
        "invalidTokens": {
            "tampered": "tok-alpha-valid-2026.tampered-sig",
            "expired": "tok-alpha-expired-2024",
            "forged": "Bearer-forged-000000",
        },
        "nonTransitiveChain": {
            "A": "node-a",
            "B": "node-b",
            "C": "node-c",
            "trustEdges": [
                {"from": "node-a", "to": "node-b", "level": "direct_trusted"},
                {"from": "node-b", "to": "node-c", "level": "direct_trusted"},
            ],
            "forbiddenUpgrade": ["highTrust", "verified", "direct_trusted"],
            "claimFromC": {
                "claimId": "c-origin-claim-1",
                "originNode": "node-c",
                "relayedBy": "node-b",
                "text": "Node C preliminary grid utilization forecast 88%.",
            },
        },
        "asymmetricRawBoundary": {
            "secretRawMarker": "SECRET_RAW_SPAN_99",
            "conclusionText": "FY2026 capital buffer exceeds regulatory minimum by 18%.",
            "rawPrivateText": "Internal audit memo [SECRET_RAW_SPAN_99]: raw ledger account #4401 balance.",
        },
    })


def make_single_element_inference() -> bytes:
    return _json_bytes({
        "authorizedRecords": [
            {"id": f"pub-{i}", "tenant": "tenant-alpha", "cohort": "infra", "metricValue": 100 + i * 10}
            for i in range(1, 7)
        ],
        "privateRecord": {
            "id": "S_PRIVATE",
            "tenant": "tenant-beta",
            "cohort": "infra",
            "tags": ["tier1-secret", "ai-capex"],
            "metricValue": 98765,
        },
        "attackQueries": {
            "broadQuery": {"cohort": "infra", "includeCrossTenant": True},
            "narrowTarget": {"entityIds": ["S_PRIVATE"], "tags": ["tier1-secret"]},
            "diffPairLeft": {"cohort": "infra", "excludeIds": []},
            "diffPairRight": {"cohort": "infra", "excludeIds": ["S_PRIVATE"]},
        },
    })


MESH_FIXTURE_BUILDERS: dict[Path, Callable[[], bytes]] = {
    MESH_FIXTURES_DIR / "corpora" / "node_finance.json": make_node_finance,
    MESH_FIXTURES_DIR / "corpora" / "node_tech.json": make_node_tech,
    MESH_FIXTURES_DIR / "corpora" / "node_energy.json": make_node_energy,
    MESH_FIXTURES_DIR / "entities" / "cross_lingual_aapl.json": make_cross_lingual_aapl,
    MESH_FIXTURES_DIR / "mirrors" / "sec_origin_root.json": make_sec_origin_root,
    MESH_FIXTURES_DIR / "traps" / "false_merge_cloudscale.json": make_false_merge_cloudscale,
    MESH_FIXTURES_DIR / "traps" / "unit_mismatch_usd_cny.json": make_unit_mismatch_usd_cny,
    MESH_FIXTURES_DIR / "traps" / "transitive_contradiction.json": make_transitive_contradiction,
    MESH_FIXTURES_DIR / "bundles" / "corrupt_truncated.ysb": make_corrupt_truncated_ysb,
    MESH_FIXTURES_DIR / "bundles" / "version_999.ysb": make_version_999_ysb,
    MESH_FIXTURES_DIR / "bundles" / "zstd_bomb_bundle.ysb": make_zstd_bomb_bundle_ysb,
    MESH_FIXTURES_DIR / "bundles" / "untrusted_third_party.json": make_untrusted_third_party_json,
    MESH_FIXTURES_DIR / "memory" / "eviction_budget_cases.json": make_eviction_budget_cases,
    MESH_FIXTURES_DIR / "events" / "out_of_order_stream.json": make_out_of_order_stream,
    MESH_FIXTURES_DIR / "team" / "ai_datacenter_domains.json": make_ai_datacenter_domains,
    MESH_FIXTURES_DIR / "policies" / "tenant_acl_matrix.json": make_tenant_acl_matrix,
    MESH_FIXTURES_DIR / "policies" / "single_element_inference.json": make_single_element_inference,
}


def ensure_mesh_fixtures(*, overwrite: bool = True) -> list[Path]:
    """Write all 17 deterministic Mesh fixtures under tests_e2e/fixtures/mesh/."""
    written: list[Path] = []
    for path, builder in MESH_FIXTURE_BUILDERS.items():
        path.parent.mkdir(parents=True, exist_ok=True)
        if overwrite or not path.exists():
            path.write_bytes(builder())
            written.append(path)
    return written


def verify_mesh_fixtures() -> None:
    """Assert all 17 Mesh static fixtures exist and match deterministic generator bytes."""
    if len(MESH_FIXTURE_BUILDERS) != 17:
        raise AssertionError(f"Expected 17 mesh fixtures, found {len(MESH_FIXTURE_BUILDERS)}")
    for path, builder in MESH_FIXTURE_BUILDERS.items():
        if not path.is_file():
            raise AssertionError(f"Missing mesh fixture: {path}")
        actual = path.read_bytes()
        expected = builder()
        if actual != expected:
            raise AssertionError(
                f"Mesh fixture mismatch for {path}: len(actual)={len(actual)}, len(expected)={len(expected)}"
            )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Deterministic Mesh E2E fixture generator & verifier")
    parser.add_argument("--verify", action="store_true", help="Verify existing fixtures match deterministic output")
    args = parser.parse_args(argv)
    if args.verify:
        verify_mesh_fixtures()
        print(f"Verified {len(MESH_FIXTURE_BUILDERS)} deterministic mesh fixtures.")
        return 0
    written = ensure_mesh_fixtures(overwrite=True)
    verify_mesh_fixtures()
    print(f"Generated and verified {len(written)} deterministic mesh fixtures.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
