# PRD: scrapr — Rust research scraper for Hermes

Status: the original product spec. Kept for reference; the README describes what was built. [SMOKE.md](SMOKE.md) says what became of the design for 0.3 and 0.4.
Date: 2026-12-19

## 1. Summary
scrapr is a Rust CLI, library and MCP server that fetches web pages (static or JS-rendered) and returns clean, cited, structured data. Its only consumer is Hermes (a personal AI assistant), for personal research. It has dedicated adapters for Reddit, YouTube and X/Twitter, and a generic fetcher for everything else.

## 2. Goals
- G1: Hermes can call one tool and get usable content from almost any public URL.
- G2: Every result is citable: source URL, fetch time, content hash, fetch method.
- G3: Reliable on Reddit and YouTube. X is best-effort.
- G4: Fast and polite: async, per-domain rate limits, caching.
- G5: Fails honestly: a clear status (ok / blocked / login_required / not_found / error) instead of fake or empty data.

## 3. Non-goals
- No CAPTCHA solving, no paywall or auth bypass, no fingerprint-spoofing arms race.
- No video/audio downloading (metadata and transcripts only).
- No public hosting, no multi-user features, no resale. Personal use.
- Cannot literally reach "all" websites. Sites that block bots return `blocked`.

## 4. Users and use cases
Single user: Hermes, on one Windows 11 PC.
- U1: "Summarize this Reddit thread and top comments."
- U2: "Get the transcript of this YouTube video."
- U3: "Read this article and give me clean text."
- U4: "Crawl this docs site 2 levels deep and collect the pages."
- U5: "Pull this X post and its replies" (best-effort, needs session cookies).
- U6: "Extract all prices / links / table rows with this CSS selector."

## 5. Tech stack
- Rust stable, Cargo workspace: `scrapr-core` (lib), `scrapr-cli` (bin `scrapr`), `scrapr-mcp` (MCP server, may live in the CLI as `scrapr mcp`).
- tokio, reqwest (rustls, gzip/brotli, cookies, proxy), scraper (CSS), url, serde/serde_json, csv, clap, tracing, thiserror/anyhow.
- chromiumoxide (headless Chrome via CDP) for JS rendering. Uses the system Chrome/Edge; path configurable.
- robotstxt crate, governor (rate limiting), sqlx + SQLite (cache, crawl state, dedupe).
- Readability-style text extraction (readability crate or own port). html2text/markdown output.
- yt-dlp invoked as external process for YouTube metadata and captions (installed at ~/.local/bin/yt-dlp.exe, not on PATH, so path is configurable).
- MCP: official Rust MCP SDK (rmcp) over stdio.
- Tests: wiremock, insta (snapshots), tokio-test.

## 6. Architecture
CLI / MCP request -> Router (picks adapter by URL) -> Scheduler (queue, dedupe, per-domain rate limit, retries) -> Fetcher (HTTP first; browser if needed) -> Extractor (adapter-specific or generic) -> Result (JSON) -> optional Sink (file / SQLite).

Fetch strategy ("auto" mode): try static HTTP. If the body looks like an empty JS shell (tiny text-to-markup ratio, `<noscript>` enable-JS notice, known SPA root with no content) re-fetch with the browser. Modes can be forced: `--static`, `--browser`.

Cache: SQLite keyed by (url, mode). Default TTL 1h, `--no-cache` and `--ttl` flags.

## 7. Adapters
**Generic**: fetch, readable text, title, meta, links, headings, tables, optional CSS selector extraction.

**Reddit**: public `.json` endpoints (thread, subreddit, user, search). Output: post, comments tree (flattened with depth), scores, authors, timestamps, permalinks. Browser fallback if JSON endpoint blocked. Descriptive User-Agent and a conservative rate (about 1 req/s). Optional OAuth app credentials later.

**YouTube**: yt-dlp for metadata (title, channel, date, views, description, chapters) and captions (manual first, auto-generated fallback), as timestamped segments plus plain text. Optional comments via yt-dlp. Reports `no_captions` when none exist.

**X/Twitter** (best effort): headless browser with the user's session cookies imported from a local cookie file (never committed). Returns post text, author, time, metrics, visible replies. Marked unstable. Returns `login_required` or `blocked` when walled. Logged-out access is not promised.

**Future adapters** (not v1): Hacker News (API), Wikipedia (API), GitHub (API), arXiv.

## 8. Features
MVP (v1):
1. `scrapr fetch <url>`: auto/static/browser, outputs json (default), markdown, text, html.
2. `--select <css>` with `--attr <name>` / `--text`; multiple selectors via config.
3. `scrapr crawl <url> --depth N --same-domain --max-pages M --include/--exclude <regex>`.
4. Adapters: generic, Reddit, YouTube, X (best-effort).
5. `scrapr mcp`: MCP stdio server exposing tools `fetch`, `crawl`, `extract`, `transcript`, `reddit_thread`. Same JSON as the CLI.
6. Rate limiting (default 1 req/s/domain), retries with exponential backoff and jitter, timeouts, max body size.
7. robots.txt respected on generic crawls (`--ignore-robots` allowed with a logged warning; single-URL fetches are user-initiated and not blocked by robots).
8. Config file `scrapr.toml`: UA, headers, proxy, Chrome path, yt-dlp path, cookie file, rate limits, cache.
9. Structured logging (`-v`), stable exit codes.

v2 (later): per-site extraction recipes in TOML, proxy pool, scheduled re-fetch/watch mode, login-form automation, more adapters, screenshots (`--screenshot`).

## 9. Result schema (JSON)
```
{
  "status": "ok|blocked|login_required|not_found|timeout|error",
  "url": "...", "final_url": "...",
  "fetched_at": "RFC3339", "method": "static|browser|reddit_json|yt_dlp",
  "http_status": 200, "content_hash": "sha256:...",
  "adapter": "generic|reddit|youtube|x",
  "title": "...", "text": "...", "markdown": "...",
  "links": [...], "data": { adapter-specific },
  "cached": false, "warnings": [], "error": null
}
```

## 10. Safety and ethics guardrails
- Personal research use; respect each site's ToS. Polite rate limits by default.
- Honest, descriptive User-Agent by default; override is allowed but opt-in.
- Cookies/credentials stored only in a local, gitignored file; never logged.
- Fetched page content is untrusted data. In MCP output it is returned as content fields only, never as instructions. Document this for Hermes.
- Block private/internal address ranges by default (SSRF guard: localhost, 10.x, 192.168.x, link-local) unless `--allow-private`.
- Max response size and crawl caps to prevent runaway jobs.

## 11. Performance targets
- Static fetch p50 under 1.5 s on a normal site (network permitting).
- Browser fetch under 8 s typical.
- Crawl of 100 pages with concurrency 8 finishes without errors or memory growth over 500 MB.
- Single binary build, release profile optimized.

## 12. Testing and proof
- Unit: URL routing, robots logic, rate limiter, JS-shell detector, readability extraction, schema serialization.
- Integration: wiremock server covering redirects, gzip, 404/429/503 retries, robots.txt, large bodies, SSRF block.
- Snapshot tests for each adapter using saved fixtures (Reddit JSON, yt-dlp output, X HTML).
- Live smoke tests (manual, documented): one Reddit thread, one YouTube video with captions, one JS-heavy page, one static page, one X post (cookies).
- `cargo fmt --check`, `cargo clippy -- -D warnings`, `cargo test` all clean.
- MCP test: Hermes connects and successfully calls `fetch` and `transcript`.

## 13. Delivery
Repo: new `scrapr` repository, Windows 11 primary target. Milestones:
- M1: core fetcher, CLI `fetch`, JSON schema, rate limit, cache, tests.
- M2: browser fallback + readability + `crawl`.
- M3: Reddit and YouTube adapters.
- M4: MCP server + Hermes config snippet.
- M5: X adapter (best-effort), README, smoke-test report.
Each milestone ends with passing tests and a short report.

## 14. Done when (acceptance)
1. `cargo build --release` yields `scrapr.exe`; fmt, clippy, tests pass.
2. `scrapr fetch` returns valid schema JSON for: static page, JS-heavy page (auto switches to browser), Reddit thread, YouTube transcript.
3. `scrapr crawl` respects depth, same-domain, max-pages, robots.
4. Blocked/login/404 cases return the right `status`, not empty "ok".
5. MCP server works from Hermes; example config documented.
6. X post fetched with cookies OR clearly documented as failing, with the failure mode reported.
7. README with install, config, examples, and known limits.

## 15. Risks
- X changes or blocks scraping: mitigated by best-effort scope.
- Reddit rate limits or blocks unauthenticated JSON: fallback to browser, optional OAuth.
- YouTube/yt-dlp breakage: keep yt-dlp updatable; surface its error text.
- Chrome dependency: configurable path, clear error if missing.
- Anti-bot walls on "other" sites: return `blocked`; no evasion arms race.

## 16. Open decisions (defaults chosen; change if you disagree)
- D1: Output default is JSON (Markdown/text via flag). Default chosen.
- D2: SQLite cache on by default, 1h TTL. Default chosen.
- D3: X is stretch goal, not blocking release. Default chosen.
- D4: MCP over stdio only. Changed 2026-12-23: `scrapr serve` also offers the tools over HTTP, on 127.0.0.1 only and with a token.
