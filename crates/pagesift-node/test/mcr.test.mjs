import { test, before, after } from 'node:test'
import assert from 'node:assert/strict'
import { mkdtempSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { Scraper, PagesiftError } from '../index.js'
import { startServer } from './server.mjs'

let srv
before(async () => {
  srv = await startServer()
})
after(() => srv.close())

test('mesh supports object and JSON string payloads with persistent storePath', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'pagesift-node-mesh-'))
  const s = new Scraper({ storePath: dir })
  try {
    const peer = await s.mesh({
      action: 'link_peers',
      nodeId: 'node-peer-1',
      endpointUrl: 'https://peer1.example/v2/mesh',
      domains: ['finance'],
    })
    assert.equal(peer.success, true)
    assert.equal(peer.peer.nodeId, 'node-peer-1')

    const discovered = await s.mesh(JSON.stringify({ action: 'link_discover' }))
    assert.equal(discovered.success, true)
    assert.ok(discovered.nodes.some((n) => n.nodeId === 'node-peer-1'))

    const put = await s.mesh({
      action: 'memory_put',
      memoryId: 'node-mem-1',
      entityScope: ['AAPL'],
      payload: { metric: 'revenue', value: 94.9 },
    })
    assert.equal(put.success, true)

    const queried = await s.mesh(JSON.stringify({ action: 'memory_query', query: 'revenue' }))
    assert.equal(queried.success, true)
    assert.ok(queried.entries.length >= 1)

    const stats = await s.mesh({ action: 'memory_stats' })
    assert.equal(stats.success, true)
    assert.ok(stats.entryCount >= 1)

    await assert.rejects(
      () => s.mesh('{unclosed'),
      (e) => e instanceof PagesiftError && e.code === 'INVALID_REQUEST',
    )
    await assert.rejects(
      () => s.mesh('[1,2,3]'),
      (e) => e instanceof PagesiftError && e.code === 'INVALID_REQUEST',
    )
    await assert.rejects(
      () => s.mesh({ action: 'no_such_mesh_op' }),
      (e) => e instanceof PagesiftError && e.code === 'INVALID_REQUEST',
    )
  } finally {
    await s.close()
    try {
      rmSync(dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 })
    } catch {}
  }
})

test('compute runs deterministic calculations and enforces scenario isolation', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'pagesift-node-compute-'))
  const s = new Scraper({ storePath: dir })
  try {
    const calc = await s.compute({
      action: 'calc',
      op: 'growth_rate',
      metric: 'capex',
      basePeriod: '2025Q2',
      currPeriod: '2025Q3',
      base: 100.0,
      curr: 135.0,
      unit: 'ratio',
    })
    assert.equal(calc.success, true)
    assert.ok(Math.abs(calc.value - 0.35) < 1e-9)

    const learn = await s.compute(JSON.stringify({ action: 'learn_status' }))
    assert.equal(learn.success, true)

    await assert.rejects(
      () =>
        s.compute({
          action: 'scenario',
          scenarioId: 'node-scen-iso',
          evidenceKind: 'evidence',
        }),
      (e) => e instanceof PagesiftError && e.code === 'ASSERTION_FAILED',
    )
  } finally {
    await s.close()
    try {
      rmSync(dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 })
    } catch {}
  }
})

test('runtime compiles, submits, fetches local pages, enforces allowedHosts, and lists tasks', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'pagesift-node-runtime-'))
  const s = new Scraper({
    allowPrivateNetwork: true,
    requestIntervalMs: 0,
    storePath: dir,
  })
  try {
    const articleUrl = `${srv.base}/article`
    const goal = 'First paragraph with a relative link.'
    const compiled = await s.runtime({
      action: 'compile',
      taskId: 'node-rt-compile',
      goal,
      targetUrls: [articleUrl],
      allowedHosts: ['127.0.0.1'],
      routeMode: 'Native',
    })
    assert.equal(compiled.success, true)
    assert.equal(compiled.taskId, 'node-rt-compile')
    assert.equal(typeof compiled.plan, 'object')

    const submitted = await s.runtime(
      JSON.stringify({
        action: 'submit',
        taskId: 'node-rt-1',
        goal,
        targetUrls: [articleUrl],
        allowedHosts: ['127.0.0.1'],
        routeMode: 'Native',
      }),
    )
    assert.equal(submitted.success, true)
    assert.equal(submitted.status, 'Done')
    assert.equal(submitted.taskId, 'node-rt-1')

    const got = await s.runtime({ action: 'get', taskId: 'node-rt-1' })
    assert.equal(got.success, true)
    assert.equal(got.taskId, 'node-rt-1')

    const tasks = await s.runtime({ action: 'tasks' })
    assert.equal(tasks.success, true)
    assert.ok(Array.isArray(tasks.tasks) && tasks.tasks.length >= 1)

    const blocked = await s.runtime({
      action: 'submit',
      taskId: 'node-rt-blocked',
      goal: 'Disallowed host check',
      targetUrls: [articleUrl],
      allowedHosts: ['public.invalid'],
      routeMode: 'Native',
    })
    assert.equal(blocked.success, true)
    assert.equal(blocked.status, 'Blocked')

    await assert.rejects(
      () => s.runtime({ action: 'get', taskId: 'node-missing-task' }),
      (e) => e instanceof PagesiftError && e.code === 'NOT_FOUND',
    )
  } finally {
    await s.close()
    try {
      rmSync(dir, { recursive: true, force: true, maxRetries: 10, retryDelay: 100 })
    } catch {}
  }
})

test('mesh, compute, and runtime require storePath and reject calls after close', async () => {
  const s = new Scraper({ allowPrivateNetwork: true })
  try {
    await assert.rejects(
      () => s.mesh({ action: 'link_discover' }),
      (e) => e instanceof PagesiftError && e.code === 'UNSUPPORTED_OPTION',
    )
    await assert.rejects(
      () => s.compute({ action: 'learn_status' }),
      (e) => e instanceof PagesiftError && e.code === 'UNSUPPORTED_OPTION',
    )
    await assert.rejects(
      () => s.runtime({ action: 'tasks' }),
      (e) => e instanceof PagesiftError && e.code === 'UNSUPPORTED_OPTION',
    )
  } finally {
    await s.close()
  }

  await assert.rejects(
    () => s.mesh({ action: 'link_discover' }),
    (e) => e instanceof PagesiftError && e.code === 'INVALID_REQUEST',
  )
  await assert.rejects(
    () => s.compute({ action: 'learn_status' }),
    (e) => e instanceof PagesiftError && e.code === 'INVALID_REQUEST',
  )
  await assert.rejects(
    () => s.runtime({ action: 'tasks' }),
    (e) => e instanceof PagesiftError && e.code === 'INVALID_REQUEST',
  )
})
