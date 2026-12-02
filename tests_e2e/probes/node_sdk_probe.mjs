#!/usr/bin/env node
/**
 * Opaque-box Node.js SDK probe for PageSift 1.8 E2E suite.
 * Uses Node built-ins (fs, path, module) only.
 */

'use strict';

// Enforce R4 before loading native addon.
process.env.CUDA_VISIBLE_DEVICES = '';
process.env.PAGESIFT_GPU = 'off';
process.env.PAGESIFT_CONFIG = '';

import fs from 'fs';
import path from 'path';
import { fileURLToPath } from 'url';
import { createRequire } from 'module';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);

function emit(obj, exitCode = 0) {
  process.stdout.write(JSON.stringify(obj) + '\n');
  process.exit(exitCode);
}

function readRssBytes() {
  try {
    const txt = fs.readFileSync('/proc/self/status', 'utf8');
    for (const line of txt.split('\n')) {
      if (line.startsWith('VmRSS:')) {
        const parts = line.slice(6).trim().split(/\s+/);
        if (parts[0]) {
          return Number.parseInt(parts[0], 10) * 1024;
        }
      }
    }
  } catch {
    // ignore non-procfs platforms
  }
  return 0;
}

function pageToPlain(page) {
  if (!page) return null;
  const plain = typeof page.toJSON === 'function' ? page.toJSON() : {};
  if (typeof page.markdown === 'string' && plain.markdown === undefined) plain.markdown = page.markdown;
  if (plain.metadata === undefined && page.metadata) plain.metadata = page.metadata;
  return plain;
}

function normalizeError(err, version) {
  const msg = err && err.message ? String(err.message) : String(err);
  let code = err && typeof err.code === 'string' ? err.code : '';
  if (!code) {
    const m = /^([A-Z][A-Z0-9_]+):\s*/.exec(msg);
    if (m) code = m[1];
  }
  if (!code) {
    code = err && err.name === 'TypeError' ? 'INVALID_REQUEST' : 'INTERNAL_ERROR';
  }
  return {
    ok: false,
    binding: 'node',
    version,
    error_type: (err && err.name) || 'Error',
    error_code: code,
    error_message: msg,
    details: err && err.details !== undefined ? err.details : null,
    retry_after: err && err.retryAfter !== undefined ? err.retryAfter : null,
  };
}

async function main() {
  let pagesift;
  try {
    const req = createRequire(__filename);
    const pkgPath = path.resolve(__dirname, '../../crates/pagesift-node');
    pagesift = req(pkgPath);
  } catch (err) {
    emit(
      {
        ok: false,
        binding: 'node',
        version: null,
        error_type: 'MissingBinding',
        error_code: 'NODE_BINDING_LOAD_ERROR',
        error_message: err && err.message ? String(err.message) : String(err),
      },
      2,
    );
    return;
  }

  const ver = typeof pagesift.version === 'string' ? pagesift.version : String(pagesift.version || 'unknown');

  let reqObj;
  try {
    const raw = fs.readFileSync(0, 'utf8');
    reqObj = raw.trim() ? JSON.parse(raw) : {};
    if (!reqObj || typeof reqObj !== 'object' || Array.isArray(reqObj)) {
      throw new Error('stdin JSON must be an object');
    }
  } catch (err) {
    emit(
      {
        ok: false,
        binding: 'node',
        version: ver,
        error_type: 'InvalidRequest',
        error_code: 'INVALID_REQUEST',
        error_message: `invalid probe stdin JSON: ${err.message || err}`,
      },
      2,
    );
    return;
  }

  const op = String(reqObj.op || '').trim();
  const config = reqObj.config;
  const args = reqObj.args || {};
  const t0 = performance.now();

  try {
    let result;
    if (op === 'version') {
      result = {
        version: ver,
        bindingTarget: pagesift.__napiBindingTarget || null,
      };
    } else if (op === 'convert' || op === 'convertAsync') {
      let input;
      if (args.input_b64 !== undefined && args.input_b64 !== null) {
        const buf = Buffer.from(String(args.input_b64), 'base64');
        const offset = Number(args.offset || 0);
        if (offset > 0) {
          // Construct an unaligned subarray / Uint8Array view at byte offset
          const ab = new ArrayBuffer(buf.length);
          const u8 = new Uint8Array(ab);
          buf.copy(u8);
          input = new Uint8Array(ab, offset);
        } else {
          input = buf;
        }
      } else {
        input = String(args.html || '');
      }
      const convOpts = {};
      if (args.url !== undefined) convOpts.url = args.url;
      if (args.onlyMainContent !== undefined) convOpts.onlyMainContent = Boolean(args.onlyMainContent);
      else if (args.only_main_content !== undefined) convOpts.onlyMainContent = Boolean(args.only_main_content);
      if (args.formats !== undefined) convOpts.formats = args.formats;
      const page =
        op === 'convertAsync'
          ? await pagesift.convertAsync(input, Object.keys(convOpts).length ? convOpts : undefined)
          : pagesift.convert(input, Object.keys(convOpts).length ? convOpts : undefined);
      result = pageToPlain(page);
    } else if (op === 'convertMany') {
      const items = (args.htmls || []).map((x) => String(x));
      const convOpts = args.options || undefined;
      const pages = await pagesift.convertMany(items, convOpts);
      result = { documents: pages.map(pageToPlain) };
    } else if (op === 'arena_stress') {
      const iters = Number(args.iterations || 1000);
      const warmup = Number(args.warmup || 50);
      const sampleHtml = String(
        args.html ||
          '<html><head><title>Arena</title></head><body><main><h1>Item</h1><p>Alpha beta gamma.</p></main></body></html>',
      );
      for (let i = 0; i < warmup; i++) {
        void pagesift.convert(sampleHtml).markdown;
      }
      const rssStart = readRssBytes();
      for (let i = 0; i < iters; i++) {
        const p = pagesift.convert(`${sampleHtml}<!-- ${i} -->`);
        void p.markdown;
      }
      const rssEnd = readRssBytes();
      result = {
        iterations: iters,
        rss_start_bytes: rssStart,
        rss_end_bytes: rssEnd,
        rss_delta_bytes: rssEnd - rssStart,
      };
    } else {
      // Pass camelCase config VERBATIM to Scraper(config) so unknown fields fail authentically!
      const scraper = config !== undefined ? new pagesift.Scraper(config) : new pagesift.Scraper();
      try {
        if (op === 'scrape') {
          const opts = args.options || undefined;
          const page = await scraper.scrape(String(args.url), opts);
          result = pageToPlain(page);
        } else if (op === 'scrapeMany') {
          const opts = args.options || undefined;
          const items = await scraper.scrapeMany(Array.from(args.urls || []), opts);
          result = {
            items: items.map((it) => ({
              index: it.index,
              url: it.url,
              page: it.page ? pageToPlain(it.page) : null,
              error: it.error || null,
            })),
          };
        } else if (op === 'concurrent_scrape') {
          const urls = Array.from(args.urls || []);
          const opts = args.options || undefined;
          const pages = await Promise.all(urls.map((u) => scraper.scrape(String(u), opts)));
          result = { documents: pages.map(pageToPlain) };
        } else if (op === 'parse') {
          let buf;
          if (args.file_path) {
            buf = fs.readFileSync(String(args.file_path));
          } else if (args.data_b64 !== undefined && args.data_b64 !== null) {
            buf = Buffer.from(String(args.data_b64), 'base64');
          } else {
            buf = Buffer.alloc(0);
          }
          const offset = Number(args.offset || 0);
          if (offset > 0 && buf.length >= offset) {
            const ab = new ArrayBuffer(buf.length);
            const u8 = new Uint8Array(ab);
            buf.copy(u8);
            buf = new Uint8Array(ab, offset);
          }
          const page = await scraper.parse(buf, String(args.filename || 'doc.bin'), args.options || undefined);
          result = pageToPlain(page);
        } else if (op === 'parseStream') {
          const files = (args.files || []).map((it) => {
            const data = it.file_path
              ? fs.readFileSync(String(it.file_path))
              : Buffer.from(String(it.data_b64 || ''), 'base64');
            return {
              data,
              filename: String(it.filename),
              contentType: it.contentType,
              url: it.url,
            };
          });
          const out = [];
          for await (const it of scraper.parseStream(files, args.options || undefined)) {
            out.push({
              index: it.index,
              url: it.url,
              page: it.page ? pageToPlain(it.page) : null,
              error: it.error || null,
            });
          }
          result = { items: out };
        } else if (op === 'crawl') {
          const stream = scraper.crawl(String(args.url), args.options || undefined);
          const items = [];
          const cancelAfter = args.cancelAfter !== undefined ? Number(args.cancelAfter) : null;
          for await (const item of stream) {
            items.push({
              url: item.url,
              page: item.page ? pageToPlain(item.page) : null,
              error: item.error || null,
            });
            if (cancelAfter !== null && items.length >= cancelAfter) {
              stream.cancel();
              break;
            }
          }
          result = {
            items,
            summary: stream.summary || null,
            pages: stream.pages,
            errors: stream.errors,
          };
        } else if (op === 'map') {
          const links = await scraper.map(String(args.url), args.options || undefined);
          result = { links };
        } else if (op === 'sync') {
          result = await scraper.sync(args);
        } else if (op === 'queryGraph') {
          result = await scraper.queryGraph(args);
        } else if (op === 'context') {
          result = await scraper.context(args);
        } else if (op === 'resolve') {
          result = await scraper.resolve(args);
        } else if (op === 'mesh' || op === 'compute' || op === 'runtime') {
          if (typeof scraper[op] !== 'function') {
            emit(
              {
                ok: false,
                binding: 'node',
                version: ver,
                error_type: 'UnsupportedOption',
                error_code: 'UNSUPPORTED_OPTION',
                error_message: `Node Scraper does not yet expose '${op}'`,
              },
              0,
            );
            return;
          }
          result = await scraper[op](args);
        } else {
          emit(
            {
              ok: false,
              binding: 'node',
              version: ver,
              error_type: 'InvalidRequest',
              error_code: 'INVALID_REQUEST',
              error_message: `Unsupported probe op: ${JSON.stringify(op)}`,
            },
            0,
          );
          return;
        }
      } finally {
        try {
          await scraper.close();
        } catch {
          // ignore close errors during error propagation
        }
      }
    }

    const elapsedMs = Math.round((performance.now() - t0) * 1000) / 1000;
    emit(
      {
        ok: true,
        binding: 'node',
        version: ver,
        result,
        elapsed_ms: elapsedMs,
      },
      0,
    );
  } catch (err) {
    emit(normalizeError(err, ver), 0);
  }
}

main().catch((err) => {
  emit(normalizeError(err, null), 2);
});
