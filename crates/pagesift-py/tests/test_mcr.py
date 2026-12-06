"""1.8 Mesh, 1.9 Compute, and 2.0 Runtime Python binding tests (sync & async)."""

from __future__ import annotations

import asyncio
import gc

import pytest

import pagesift


def test_mesh_sync_and_async(tmp_path):
    with pagesift.Scraper(store_path=tmp_path) as s:
        peer = s.mesh(
            action="link_peers",
            node_id="py-peer-1",
            endpoint_url="https://peer1.example/v2/mesh",
            domains=["finance"],
        )
        assert peer["success"] is True
        assert peer["peer"]["nodeId"] == "py-peer-1"

        discovered = s.mesh({"action": "link_discover"})
        assert discovered["success"] is True
        assert any(n["nodeId"] == "py-peer-1" for n in discovered["nodes"])

        put_res = s.mesh(
            action="memory_put",
            memory_id="py-mem-1",
            entity_scope=["AAPL"],
            payload={"metric": "revenue", "value": 94.9},
        )
        assert put_res["success"] is True

        queried = s.mesh(action="memory_query", query="revenue")
        assert queried["success"] is True
        assert len(queried["entries"]) >= 1

        with pytest.raises(pagesift.InvalidRequest):
            s.mesh(action="no_such_mesh_op")

    del s
    gc.collect()

    async def verify_async():
        async with pagesift.Scraper(store_path=tmp_path) as s:
            stats = await s.amesh(action="memory_stats")
            assert stats["success"] is True
            assert stats["entryCount"] >= 1

    asyncio.run(verify_async())


def test_compute_sync_and_async(tmp_path):
    def run_sync():
        with pagesift.Scraper(store_path=tmp_path) as s:
            calc = s.compute(
                action="calc",
                op="growth_rate",
                metric="capex",
                base_period="2025Q2",
                curr_period="2025Q3",
                base=100.0,
                curr=135.0,
                unit="ratio",
            )
            assert calc["success"] is True
            assert abs(calc["value"] - 0.35) < 1e-9

            with pytest.raises(pagesift.PagesiftError) as exc:
                s.compute(
                    action="scenario",
                    scenario_id="py-scen-iso",
                    evidence_kind="evidence",
                )
            assert exc.value.code == "ASSERTION_FAILED"

    run_sync()
    gc.collect()

    async def verify_async():
        async with pagesift.Scraper(store_path=tmp_path) as s:
            status = await s.acompute({"action": "learn_status"})
            assert status["success"] is True

    asyncio.run(verify_async())


def test_runtime_sync_and_async(server, tmp_path):
    article_url = f"{server}/article"
    goal = "Paragraph 0 of a normal article, with enough words to read like real prose that someone wrote for people rather than for robots or crawlers."

    def run_sync():
        with pagesift.Scraper(
            allow_private_network=True,
            request_interval_ms=0,
            store_path=tmp_path,
        ) as s:
            compiled = s.runtime(
                action="compile",
                task_id="py-rt-compile",
                goal=goal,
                target_urls=[article_url],
                allowed_hosts=["127.0.0.1"],
                route_mode="Native",
            )
            assert compiled["success"] is True
            assert compiled["taskId"] == "py-rt-compile"
            assert isinstance(compiled["plan"], dict)

            submitted = s.runtime(
                action="submit",
                task_id="py-rt-1",
                goal=goal,
                target_urls=[article_url],
                allowed_hosts=["127.0.0.1"],
                route_mode="Native",
            )
            assert submitted["success"] is True
            assert submitted["status"] == "Done"
            assert submitted["taskId"] == "py-rt-1"

            got = s.runtime(action="get", task_id="py-rt-1")
            assert got["success"] is True
            assert got["taskId"] == "py-rt-1"

            blocked = s.runtime(
                action="submit",
                task_id="py-rt-blocked",
                goal="Disallowed host check",
                target_urls=[article_url],
                allowed_hosts=["public.invalid"],
                route_mode="Native",
            )
            assert blocked["success"] is True
            assert blocked["status"] == "Blocked"

            with pytest.raises(pagesift.PagesiftError) as exc:
                s.runtime(action="get", task_id="py-missing-task")
            assert exc.value.code == "NOT_FOUND"

    run_sync()
    gc.collect()

    async def verify_async():
        async with pagesift.Scraper(
            allow_private_network=True,
            request_interval_ms=0,
            store_path=tmp_path,
        ) as s:
            tasks = await s.aruntime({"action": "tasks"})
            assert tasks["success"] is True
            assert len(tasks["tasks"]) >= 1

    asyncio.run(verify_async())


def test_mcr_requires_store_path_and_mapping(scraper):
    with pytest.raises(pagesift.UnsupportedOption):
        scraper.mesh(action="link_discover")
    with pytest.raises(pagesift.UnsupportedOption):
        scraper.compute(action="learn_status")
    with pytest.raises(pagesift.UnsupportedOption):
        scraper.runtime(action="tasks")

    with pytest.raises(TypeError):
        scraper.mesh("not-a-mapping")  # type: ignore[arg-type]
    with pytest.raises(TypeError):
        scraper.compute("not-a-mapping")  # type: ignore[arg-type]
    with pytest.raises(TypeError):
        scraper.runtime("not-a-mapping")  # type: ignore[arg-type]
