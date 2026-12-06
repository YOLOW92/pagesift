/*
 * pagesift.h: C ABI of libpagesift. JSON in, JSON out.
 *
 * Strings are NUL-terminated UTF-8. Every function that returns `char *` hands back a JSON
 * string the caller must release with pagesift_string_free() (not free()).
 *
 * Errors are data, not return codes:
 *   - every JSON result has a boolean "success";
 *   - on failure it also has "error_code" (e.g. "INVALID_REQUEST", "UNSUPPORTED_OPTION",
 *     "ROBOTS_DISALLOWED"), "error_message" and "error": {code, message, details, retry_after};
 *   - unknown option keys are an error (INVALID_REQUEST), never silently ignored;
 *   - a Rust panic never crosses this boundary, it comes back as INTERNAL_ERROR.
 * NULL comes back only from pagesift_engine_new() on failure, or if a result cannot be allocated.
 *
 * Thread safety:
 *   - A pagesift_engine may be shared and called from any number of threads at once. Create one
 *     and reuse it: it owns the connection pool, per-host rate limits and the browser pool.
 *   - Calls block the calling thread until done; concurrency runs on an internal tokio runtime
 *     shared by all engines (started on first use). Do not fork() after the first call.
 *   - pagesift_engine_free() must not race with any other call on the same engine.
 *   - pagesift_convert() and pagesift_version() need no engine and are always thread-safe.
 *   - Arguments are only read during the call; nothing is retained.
 *
 * Option keys are the same as the Python bindings (snake_case). options_json may be NULL.
 */
#ifndef PAGESIFT_H
#define PAGESIFT_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct PagesiftEngine pagesift_engine;

/* Version, e.g. "1.0.0". Static string: do not free. */
const char *pagesift_version(void);

/* Releases a string returned by this library. NULL is a no-op. */
void pagesift_string_free(char *s);

/*
 * Creates an engine. config_json may be NULL. Keys, all optional: user_agent,
 * allow_private_network (default false; needed for localhost), allow_cidrs, proxy,
 * request_interval_ms (1000), per_host_concurrency (2), max_concurrency (64), browser_executable,
 * browser_url, max_browsers (2), store_path, ocr (false), ocr_quality, ocr_formulas, models_dir, gpu.
 *
 * On failure returns NULL and, when error_out is not NULL, stores a JSON error string there
 * (release it with pagesift_string_free). *error_out is NULL on success.
 */
pagesift_engine *pagesift_engine_new(const char *config_json, char **error_out);

/* Shuts down the browser pool and frees the engine. NULL is a no-op. */
void pagesift_engine_free(pagesift_engine *engine);

/*
 * Scrape options, accepted by pagesift_scrape, pagesift_parse, pagesift_batch, pagesift_crawl:
 * formats (array of markdown, html, raw_html, links, images, graph), only_main_content (true),
 * engine (http, browser, auto), timeout (ms), wait_for (ms), headers, include_tags, exclude_tags,
 * ignore_robots_txt, mobile, languages, proxy, if_none_match, if_modified_since, export_images,
 * extract_schema (object), max_age (ms), parsers (array), graph (bool or object).
 *
 * Document JSON: index, url, final_url, success, status_code, markdown, html, raw_html, links,
 * images, extract, graph, metadata (including canonical_url when present),
 * attachments ([{id, format, bytes, hash, source, data}], data is base64),
 * error_code, error_message, error, engine, content_hash, raw_hash, text_hash, elapsed_ms, timings,
 * warnings, ocr, redirect_chain, etag, last_modified, not_modified.
 */

/* Scrapes one page. Returns a Document. */
char *pagesift_scrape(const pagesift_engine *engine, const char *url, const char *options_json);

/*
 * Parses a file held in memory (PDF, HTML, Office, EPUB, CSV, text...). Returns a Document.
 * The type is detected from the content, then filename, then content_type. data may be NULL when
 * len is 0. Extra option keys: content_type, url (base for relative links; never fetched).
 */
char *pagesift_parse(const pagesift_engine *engine, const uint8_t *data, size_t len,
                     const char *filename, const char *options_json);

/* Converts HTML to Markdown. Returns a Document. Option keys: url, only_main_content (true). */
char *pagesift_convert(const char *html, const char *options_json);

/*
 * Scrapes many pages. urls_json is a JSON array of strings. Extra option key: concurrency (16).
 * Returns {"success": true, "documents": [Document...]} in input order. A failed page does not
 * fail the batch: its Document has "success": false.
 */
char *pagesift_batch(const pagesift_engine *engine, const char *urls_json,
                     const char *options_json);

/*
 * Lists a site's links. Option keys: limit, search, sitemap (include, skip, only),
 * ignore_robots_txt. Returns {"success": true, "links": [{url, title, description}...]}.
 */
char *pagesift_map(const pagesift_engine *engine, const char *url, const char *options_json);

/*
 * Crawls a site and returns when the crawl has finished; all pages are held in memory until then.
 * Extra option keys: limit, max_depth, include_paths, exclude_paths, crawl_entire_domain,
 * allow_subdomains, sitemap, query, adaptive, max_concurrency.
 * Returns {"success": true, "documents": [Document...], "summary": {stop_reason, pages, coverage,
 * term_evidence}, "graph"?: GraphSummary}. Documents are in completion order. If the crawl itself
 * fails, the result has "success": false plus the "documents" gathered so far.
 */
char *pagesift_crawl(const pagesift_engine *engine, const char *url, const char *options_json);

/*
 * Manages persistent 1.5 Loop data sources (`create`, `list`, `get`, `delete`, `run`, `state`,
 * `deltas`). Requires `store_path` in pagesift_engine_new() config_json.
 */
char *pagesift_sync(const pagesift_engine *engine, const char *request_json);

/*
 * Queries the persistent DataGraph store (`history_url` / `url`, `claims`, `conflicts`,
 * `subject`, `as_of`, `limit`, `offset`). Requires `store_path` in config_json.
 */
char *pagesift_graph_query(const pagesift_engine *engine, const char *request_json);

/*
 * Executes a 1.6 Context operation (`ingest`, `sync`, `search`, `pack`, `action`, `units`,
 * `deltas`, `ack`, `learn`). Supports stateless inline `documents` or persistent `store_path`.
 */
char *pagesift_context(const pagesift_engine *engine, const char *request_json);

/*
 * Executes a 1.7 Resolve operation (`check`, `conclusions`, `get`, `history`, `graph`,
 * `reconcile`, `revalidate`, `events`, `learn`, `delete`). Supports inline `documents` or
 * persistent `store_path`.
 */
char *pagesift_resolve(const pagesift_engine *engine, const char *request_json);

/*
 * Executes a 1.8 Mesh operation (`link_peers`, `link_discover`, `link_query`, `match_align`,
 * `match_unmerge`, `match_entities`, `bundle_export`, `bundle_import`, `bundle_verify`,
 * `memory_put`, `memory_query`, `memory_stats`, `memory_evict`, `events_subscribe`,
 * `events_publish`, `events_poll`, `events_ack`, `team_research`, `team_tasks`, `team_update`,
 * `team_synthesize`, `trust_tokens`, `trust_revoke`, `trust_audit`, `trust_aggregate`,
 * `learn_feedback`, `learn_scores`). Requires `store_path` in config_json.
 */
char *pagesift_mesh(const pagesift_engine *engine, const char *request_json);

/*
 * Executes a 1.9 Compute operation (`align`, `calc`, `update`, `scenario`, `recipes`,
 * `recipe_get`, `run`, `runs`, `learn`, `learn_status`). Requires `store_path` in config_json.
 */
char *pagesift_compute(const pagesift_engine *engine, const char *request_json);

/*
 * Executes a 2.0 Runtime operation (`compile`, `route`, `submit`, `tasks`, `get`, `pause`,
 * `cancel`, `recompile`, `resume`, `retry`, `compose`, `learn`, `learn_status`, `templates`,
 * `events`, `history`). Requires `store_path` in config_json.
 */
char *pagesift_runtime(const pagesift_engine *engine, const char *request_json);

#ifdef __cplusplus
}
#endif

#endif /* PAGESIFT_H */
