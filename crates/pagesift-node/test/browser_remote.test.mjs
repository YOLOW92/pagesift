import assert from 'node:assert/strict'
import http from 'node:http'
import net from 'node:net'
import { test } from 'node:test'

import { PagesiftError, Scraper } from '../index.js'

test('ScraperConfig rejects both browserExecutable and browserRemote', () => {
  assert.throws(
    () =>
      new Scraper({
        browserExecutable: '/usr/bin/chromium',
        browserRemote: 'ws://127.0.0.1:9222/devtools/browser/abc',
      }),
    (err) => err instanceof PagesiftError && err.code === 'INVALID_REQUEST',
  )
})

test('ScraperConfig rejects empty browserExecutable', () => {
  for (const browserExecutable of ['', '   ']) {
    assert.throws(
      () => new Scraper({ browserExecutable }),
      (err) => err instanceof PagesiftError && err.code === 'INVALID_REQUEST',
    )
  }
})

test('ScraperConfig rejects invalid browserRemote URLs', () => {
  for (const browserRemote of [
    '',
    '   ',
    'https://127.0.0.1:9222',
    'ftp://127.0.0.1:9222',
    'ws://',
    'http://',
    'not-a-url',
  ]) {
    assert.throws(
      () => new Scraper({ browserRemote }),
      (err) => err instanceof PagesiftError && err.code === 'INVALID_REQUEST',
    )
  }
})

test('ScraperConfig validates browserEngine values', () => {
  for (const browserEngine of ['', 'firefox', 'safari']) {
    assert.throws(
      () => new Scraper({ browserEngine }),
      (err) => err instanceof PagesiftError && err.code === 'INVALID_REQUEST',
    )
  }
})

test('ScraperConfig accepts valid browserRemote, browserExecutable, and browserEngine', async () => {
  for (const browserEngine of ['chrome', 'chromium', 'edge', 'lightpanda', 'moli', 'Edge']) {
    const s = new Scraper({
      browserRemote: 'ws://127.0.0.1:9222/devtools/browser/abc',
      browserEngine,
    })
    await s.close()
  }

  const execScraper = new Scraper({
    browserExecutable: 'C:\\Program Files\\Microsoft\\Edge\\Application\\msedge.exe',
    browserEngine: 'edge',
  })
  await execScraper.close()

  const httpRemoteScraper = new Scraper({
    browserRemote: 'http://127.0.0.1:9222',
  })
  await httpRemoteScraper.close()
})

test('browserRemote HTTP endpoint probes /json/version instead of launching local browser', async () => {
  let versionHits = 0
  const server = http.createServer((req, res) => {
    if (req.url === '/json/version') {
      versionHits += 1
      const addr = server.address()
      const payload = JSON.stringify({
        webSocketDebuggerUrl: `ws://127.0.0.1:${addr.port}/devtools/browser/mock`,
      })
      res.writeHead(200, {
        'content-type': 'application/json',
        'content-length': Buffer.byteLength(payload),
      })
      res.end(payload)
      return
    }
    res.writeHead(404)
    res.end('not found')
  })

  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
  try {
    const { port } = server.address()
    const scraper = new Scraper({
      allowPrivateNetwork: true,
      browserRemote: `http://127.0.0.1:${port}`,
    })
    try {
      await assert.rejects(
        () => scraper.scrape(`http://127.0.0.1:${port}/page`, { engine: 'browser', timeout: 3000 }),
        (err) => err instanceof PagesiftError && !/no .*executable found/i.test(err.message),
      )
      assert.ok(versionHits >= 1, `expected /json/version to be probed, got ${versionHits}`)
    } finally {
      await scraper.close()
    }
  } finally {
    await new Promise((resolve) => server.close(resolve))
  }
})

test('browserRemote ws:// with leading/trailing whitespace connects cleanly', async () => {
  let upgradeHits = 0
  let upgradePath = ''
  const server = http.createServer((req, res) => {
    res.writeHead(404)
    res.end('not found')
  })
  server.on('upgrade', (req, socket) => {
    upgradeHits += 1
    upgradePath = req.url ?? ''
    socket.write('HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\n')
    socket.destroy()
  })

  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
  try {
    const { port } = server.address()
    const scraper = new Scraper({
      allowPrivateNetwork: true,
      browserRemote: `  ws://127.0.0.1:${port}/devtools/browser/mock  `,
    })
    try {
      await assert.rejects(
        () => scraper.scrape(`http://127.0.0.1:${port}/page`, { engine: 'browser', timeout: 3000 }),
        (err) => err instanceof PagesiftError && !/invalid uri character/i.test(err.message),
      )
      assert.ok(upgradeHits >= 1, `expected WebSocket upgrade handshake, got ${upgradeHits}`)
      assert.equal(upgradePath, '/devtools/browser/mock')
    } finally {
      await scraper.close()
    }
  } finally {
    await new Promise((resolve) => server.close(resolve))
  }
})

test('browserRemote IPv6 http://[::1]:port probes /json/version and connects via IPv6', async (t) => {
  let versionHits = 0
  let versionHost = ''
  let upgradeHits = 0
  const server = http.createServer((req, res) => {
    if (req.url === '/json/version') {
      versionHits += 1
      versionHost = req.headers.host ?? ''
      const payload = JSON.stringify({
        webSocketDebuggerUrl: 'ws://localhost:9222/devtools/browser/ipv6-mock',
      })
      res.writeHead(200, {
        'content-type': 'application/json',
        'content-length': Buffer.byteLength(payload),
      })
      res.end(payload)
      return
    }
    res.writeHead(404)
    res.end('not found')
  })
  server.on('upgrade', (_req, socket) => {
    upgradeHits += 1
    socket.write('HTTP/1.1 503 Service Unavailable\r\nConnection: close\r\n\r\n')
    socket.destroy()
  })

  try {
    await new Promise((resolve, reject) => {
      server.once('error', reject)
      server.listen(0, '::1', resolve)
    })
  } catch (err) {
    if (err && (err.code === 'EADDRNOTAVAIL' || err.code === 'EAFNOSUPPORT')) {
      t.skip(`IPv6 loopback unavailable: ${err.code}`)
      return
    }
    throw err
  }

  try {
    const { port } = server.address()
    const scraper = new Scraper({
      allowPrivateNetwork: true,
      browserRemote: `http://[::1]:${port}`,
    })
    try {
      await assert.rejects(
        () => scraper.scrape(`http://[::1]:${port}/page`, { engine: 'browser', timeout: 3000 }),
        (err) => err instanceof PagesiftError && !/Name or service not known/i.test(err.message),
      )
      assert.ok(versionHits >= 1, `expected /json/version to be probed, got ${versionHits}`)
      assert.equal(versionHost, `[::1]:${port}`)
      assert.ok(upgradeHits >= 1, `expected rewritten IPv6 WebSocket upgrade, got ${upgradeHits}`)
    } finally {
      await scraper.close()
    }
  } finally {
    await new Promise((resolve) => server.close(resolve))
  }
})

test('nonexistent browserExecutable fails explicitly without fallback in browser and auto modes', async () => {
  const server = http.createServer((_req, res) => {
    const html = '<html><head><title>Hi</title></head><body><div id="app"></div><script>document.getElementById("app").textContent="ok"</script></body></html>'
    res.writeHead(200, { 'content-type': 'text/html', 'content-length': Buffer.byteLength(html) })
    res.end(html)
  })
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
  try {
    const { port } = server.address()
    const target = `http://127.0.0.1:${port}/page`
    const s = new Scraper({
      allowPrivateNetwork: true,
      requestIntervalMs: 0,
      browserExecutable: '/nonexistent/pagesift-missing-browser-xyz',
    })
    try {
      const checkErr = (err) =>
        err instanceof PagesiftError &&
        (err.code === 'INVALID_REQUEST' || err.code === 'UPSTREAM_ERROR') &&
        /browserExecutable|executable|does not exist/i.test(err.message)

      await assert.rejects(() => s.scrape(target, { engine: 'browser', timeout: 3000 }), checkErr)
      await assert.rejects(() => s.scrape(target, { timeout: 3000 }), checkErr)
      await assert.rejects(() => s.scrapeMany([target], { timeout: 3000 }), checkErr)
      assert.throws(() => s.crawl(target), checkErr)

      // Explicit http engine remains usable
      const httpPage = await s.scrape(target, { engine: 'http' })
      assert.equal(httpPage.metadata.statusCode, 200)
    } finally {
      await s.close()
    }
  } finally {
    await new Promise((resolve) => server.close(resolve))
  }
})

test('browserRemote rejects SSRF targets with SSRF_BLOCKED in browser and auto modes', async () => {
  for (const browserRemote of [
    'http://169.254.169.254:9222',
    'ws://169.254.169.254:9222/devtools/browser/abc',
    'http://[::a9fe:a9fe]:9222',
    'http://[fe80::1]:9222',
    'http://10.0.0.1:9222',
    'http://2130706433:9222',
    'ws://metadata.google.internal:9222',
  ]) {
    const s = new Scraper({ browserRemote })
    try {
      const isSsrf = (err) => err instanceof PagesiftError && err.code === 'SSRF_BLOCKED'
      await assert.rejects(() => s.scrape('https://example.com/', { engine: 'browser' }), isSsrf)
      await assert.rejects(() => s.scrape('https://example.com/'), isSsrf)
      await assert.rejects(() => s.scrapeMany(['https://example.com/']), isSsrf)
      assert.throws(() => s.crawl('https://example.com/'), isSsrf)
    } finally {
      await s.close()
    }
  }

  // Metadata and link-local remain blocked even when allowPrivateNetwork is true
  for (const browserRemote of [
    'http://169.254.169.254:9222',
    'http://[::a9fe:a9fe]:9222',
    'http://[fe80::1]:9222',
    'ws://metadata.google.internal:9222',
  ]) {
    const s = new Scraper({ allowPrivateNetwork: true, browserRemote })
    try {
      await assert.rejects(
        () => s.scrape('https://example.com/', { engine: 'browser' }),
        (err) => err instanceof PagesiftError && err.code === 'SSRF_BLOCKED',
      )
    } finally {
      await s.close()
    }
  }
})

test('browserRemote stalling endpoint times out promptly and never returns BUSY', async () => {
  const sockets = []
  const stallServer = net.createServer((socket) => {
    sockets.push(socket)
  })
  const pageServer = http.createServer((_req, res) => {
    res.writeHead(200, { 'content-type': 'text/html' })
    res.end('<html><body>hi</body></html>')
  })
  await new Promise((resolve) => stallServer.listen(0, '127.0.0.1', resolve))
  await new Promise((resolve) => pageServer.listen(0, '127.0.0.1', resolve))
  try {
    const { port: stallPort } = stallServer.address()
    const { port: pagePort } = pageServer.address()
    const s = new Scraper({
      allowPrivateNetwork: true,
      requestIntervalMs: 0,
      browserRemote: `ws://127.0.0.1:${stallPort}/devtools/browser/hang`,
    })
    try {
      const started = performance.now()
      await assert.rejects(
        () => s.scrape(`http://127.0.0.1:${pagePort}/page`, { engine: 'browser', timeout: 1000 }),
        (err) =>
          err instanceof PagesiftError &&
          err.code !== 'BUSY' &&
          (err.code === 'UPSTREAM_ERROR' || err.code === 'TIMEOUT'),
      )
      const elapsedMs = performance.now() - started
      assert.ok(elapsedMs < 5000, `stalling browserRemote took too long: ${elapsedMs.toFixed(0)}ms`)
    } finally {
      await s.close()
    }
  } finally {
    for (const sock of sockets) sock.destroy()
    await new Promise((resolve) => stallServer.close(resolve))
    await new Promise((resolve) => pageServer.close(resolve))
  }
})
