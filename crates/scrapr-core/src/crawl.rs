//! Breadth-first crawl: follow links from a start page, politely.
//!
//! Every page goes through the normal fetch pipeline (rate limit, cache,
//! SSRF guard, browser fallback). robots.txt is honoured unless the caller
//! explicitly opts out, and the crawl is bounded by depth and page count.

use crate::engine::{FetchOptions, Scrapr, parse_target_url};
use crate::error::{Result, ScraprError};
use crate::http::{HttpError, RequestOptions};
use crate::rate::registrable_domain;
use crate::result::{FetchResult, Status, now_rfc3339};
use futures::StreamExt;
use regex::Regex;
use robotstxt::DefaultMatcher;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use url::Url;

/// Product token matched against `User-agent:` lines in robots.txt.
pub const ROBOTS_AGENT: &str = "scrapr";
pub const MAX_PAGES_LIMIT: usize = 10_000;
pub const MAX_CONCURRENCY: usize = 16;
const MAX_ROBOTS_BYTES: u64 = 512 * 1024;
const MAX_LISTED_SKIPS: usize = 50;

/// How far from the start page's site a crawl may go.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// Only the start page's host (`www.` is ignored).
    #[default]
    Host,
    /// The start page's domain, including its other subdomains.
    Domain,
    /// Any site.
    Any,
}

#[derive(Debug, Clone)]
pub struct CrawlOptions {
    /// Link hops from the start page. 0 fetches only the start page.
    pub depth: u32,
    pub max_pages: usize,
    pub scope: Scope,
    /// Only follow links whose URL matches one of these regexes.
    pub include: Vec<String>,
    /// Never follow links whose URL matches one of these regexes.
    pub exclude: Vec<String>,
    pub ignore_robots: bool,
    pub concurrency: usize,
    /// Stop starting new pages after this many seconds and return what has
    /// been fetched. `None`: no time limit.
    pub max_secs: Option<u64>,
    /// How each page is fetched.
    pub fetch: FetchOptions,
}

impl Default for CrawlOptions {
    fn default() -> Self {
        Self {
            depth: 1,
            max_pages: 20,
            scope: Scope::Host,
            include: Vec::new(),
            exclude: Vec::new(),
            ignore_robots: false,
            concurrency: 4,
            max_secs: None,
            fetch: FetchOptions::default(),
        }
    }
}

struct Filters {
    include: Vec<Regex>,
    exclude: Vec<Regex>,
}

impl CrawlOptions {
    fn filters(&self) -> Result<Filters> {
        let compile = |patterns: &[String]| -> Result<Vec<Regex>> {
            patterns
                .iter()
                .map(|p| Regex::new(p).map_err(|e| ScraprError::Pattern(p.clone(), e.to_string())))
                .collect()
        };
        Ok(Filters {
            include: compile(&self.include)?,
            exclude: compile(&self.exclude)?,
        })
    }

    /// Check the options before any request is made.
    pub fn validate(&self) -> Result<()> {
        self.filters()?;
        if self.max_pages == 0 || self.max_pages > MAX_PAGES_LIMIT {
            return Err(ScraprError::Other(format!(
                "max pages must be between 1 and {MAX_PAGES_LIMIT}"
            )));
        }
        if self.concurrency == 0 || self.concurrency > MAX_CONCURRENCY {
            return Err(ScraprError::Other(format!(
                "concurrency must be between 1 and {MAX_CONCURRENCY}"
            )));
        }
        if self.max_secs == Some(0) {
            return Err(ScraprError::Other(
                "the time limit must be at least 1 second".into(),
            ));
        }
        for s in &self.fetch.selectors {
            s.validate()?;
        }
        Ok(())
    }
}

/// One crawled page: a normal fetch result plus where it sits in the crawl.
#[derive(Debug, Clone, Serialize)]
pub struct CrawlPage {
    /// Link hops from the start page.
    pub depth: u32,
    /// The page whose link led here; `null` for the start page.
    pub parent: Option<String>,
    #[serde(flatten)]
    pub result: FetchResult,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct CrawlStats {
    pub pages_fetched: usize,
    pub pages_ok: usize,
    pub pages_failed: usize,
    /// Links that were out of scope (another site).
    pub skipped_scope: usize,
    /// Links dropped by --include / --exclude or because they are not pages.
    pub skipped_filter: usize,
    /// Pages robots.txt does not allow.
    pub skipped_robots: usize,
    /// Links that led to a page already in the output (after a redirect).
    pub skipped_duplicate: usize,
    /// Links that were in line when the page limit was reached.
    pub not_fetched_page_limit: usize,
    /// Links that were in line when the time limit was reached.
    pub not_fetched_time_limit: usize,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CrawlResult {
    /// `ok` when at least one page was fetched successfully.
    pub status: Status,
    pub url: String,
    pub started_at: String,
    pub finished_at: String,
    pub depth: u32,
    pub max_pages: usize,
    pub scope: Scope,
    pub stats: CrawlStats,
    /// URLs skipped because of robots.txt (first few).
    pub robots_disallowed: Vec<String>,
    pub warnings: Vec<String>,
    pub error: Option<String>,
    pub pages: Vec<CrawlPage>,
}

impl CrawlResult {
    fn empty(url: &str, opts: &CrawlOptions) -> Self {
        let now = now_rfc3339();
        Self {
            status: Status::Error,
            url: url.to_string(),
            started_at: now.clone(),
            finished_at: now,
            depth: opts.depth,
            max_pages: opts.max_pages,
            scope: opts.scope,
            stats: CrawlStats::default(),
            robots_disallowed: Vec::new(),
            warnings: Vec::new(),
            error: None,
            pages: Vec::new(),
        }
    }

    fn failed(url: &str, opts: &CrawlOptions, error: impl Into<String>) -> Self {
        let mut r = Self::empty(url, opts);
        r.error = Some(error.into());
        r
    }
}

enum RobotsRules {
    AllowAll,
    /// Nothing may be crawled, with the reason.
    DisallowAll(String),
    Rules(String),
}

/// robots.txt per origin, fetched once per crawl.
#[derive(Default)]
struct Robots {
    by_origin: HashMap<String, RobotsRules>,
}

impl Robots {
    /// `Ok(())` when `url` may be crawled, otherwise why not.
    async fn check(&mut self, engine: &Scrapr, url: &Url) -> std::result::Result<(), String> {
        let origin = url.origin().ascii_serialization();
        if !self.by_origin.contains_key(&origin) {
            let rules = Self::load(engine, &origin).await;
            self.by_origin.insert(origin.clone(), rules);
        }
        match &self.by_origin[&origin] {
            RobotsRules::AllowAll => Ok(()),
            RobotsRules::DisallowAll(why) => Err(why.clone()),
            RobotsRules::Rules(body) => {
                if robots_allow(body, url) {
                    Ok(())
                } else {
                    Err("disallowed by robots.txt".into())
                }
            }
        }
    }

    /// Fetch and classify robots.txt following RFC 9309: a missing file
    /// allows everything, an unreachable one allows nothing.
    async fn load(engine: &Scrapr, origin: &str) -> RobotsRules {
        let Ok(robots_url) = Url::parse(&format!("{origin}/robots.txt")) else {
            return RobotsRules::AllowAll;
        };
        let request = RequestOptions {
            max_body_bytes: Some(MAX_ROBOTS_BYTES),
            ..RequestOptions::default()
        };
        match engine.http().get(&robots_url, &request).await {
            Ok(resp) if (200..300).contains(&resp.status) => RobotsRules::Rules(resp.text()),
            Ok(resp) if (400..500).contains(&resp.status) => RobotsRules::AllowAll,
            Ok(resp) => RobotsRules::DisallowAll(format!(
                "robots.txt is unavailable (HTTP {}), so the site is treated as off limits",
                resp.status
            )),
            // The SSRF guard refuses this host. The page fetch will be
            // refused the same way and report that, which is the real
            // reason; robots.txt has nothing to do with it.
            Err(HttpError::Blocked(_)) => RobotsRules::AllowAll,
            Err(e) => RobotsRules::DisallowAll(format!(
                "robots.txt could not be fetched ({e}), so the site is treated as off limits"
            )),
        }
    }
}

/// Does this robots.txt allow scrapr to fetch `url`?
pub fn robots_allow(robots_txt: &str, url: &Url) -> bool {
    DefaultMatcher::default().one_agent_allowed_by_robots(robots_txt, ROBOTS_AGENT, url.as_str())
}

fn bare_host(url: &Url) -> String {
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    host.strip_prefix("www.").unwrap_or(&host).to_string()
}

fn in_scope(scope: Scope, start: &Url, candidate: &Url) -> bool {
    match scope {
        Scope::Any => true,
        // `port()` is `None` for a scheme's default port, so the http and
        // https versions of a site count as the same host.
        Scope::Host => bare_host(start) == bare_host(candidate) && start.port() == candidate.port(),
        Scope::Domain => {
            registrable_domain(start.host_str().unwrap_or(""))
                == registrable_domain(candidate.host_str().unwrap_or(""))
        }
    }
}

/// Links to files that are never pages are not worth a request.
fn looks_like_a_file(url: &Url) -> bool {
    const SKIP: &[&str] = &[
        "7z", "avi", "bmp", "css", "dmg", "doc", "docx", "eot", "exe", "gif", "gz", "ico", "iso",
        "jpeg", "jpg", "js", "mkv", "mov", "mp3", "mp4", "msi", "otf", "pdf", "png", "ppt", "pptx",
        "rar", "svg", "tar", "tgz", "ttf", "wav", "webm", "webp", "woff", "woff2", "xls", "xlsx",
        "zip",
    ];
    let last = url.path().rsplit('/').next().unwrap_or("");
    match last.rsplit_once('.') {
        Some((_, ext)) => SKIP.contains(&ext.to_ascii_lowercase().as_str()),
        None => false,
    }
}

/// The key a URL is de-duplicated by: the URL without its fragment.
fn dedupe_key(url: &Url) -> String {
    let mut u = url.clone();
    u.set_fragment(None);
    u.to_string()
}

impl Scrapr {
    /// Crawl from `start`. Never fails: problems are reported in the result.
    pub async fn crawl(&self, start: &str, opts: &CrawlOptions) -> CrawlResult {
        self.crawl_with(start, opts, |_| {}).await
    }

    /// Like [`Scrapr::crawl`], calling `on_page` as each page completes.
    pub async fn crawl_with<F>(
        &self,
        start: &str,
        opts: &CrawlOptions,
        mut on_page: F,
    ) -> CrawlResult
    where
        F: FnMut(&CrawlPage),
    {
        if let Err(e) = opts.validate() {
            return CrawlResult::failed(start, opts, e.to_string());
        }
        let filters = match opts.filters() {
            Ok(f) => f,
            Err(e) => return CrawlResult::failed(start, opts, e.to_string()),
        };
        let start_url = match parse_target_url(start) {
            Ok(u) => u,
            Err(e) => return CrawlResult::failed(start, opts, format!("invalid URL: {e}")),
        };

        let clock = Instant::now();
        let deadline = opts.max_secs.map(|s| clock + Duration::from_secs(s));
        let out_of_time = move || deadline.is_some_and(|d| Instant::now() >= d);
        let mut out = CrawlResult::empty(start_url.as_str(), opts);
        if opts.ignore_robots {
            tracing::warn!("robots.txt is being ignored for this crawl (--ignore-robots)");
            out.warnings
                .push("robots_ignored: robots.txt was not consulted for this crawl".into());
        }

        let mut robots = Robots::default();
        // Every URL that has been lined up or ruled out.
        let mut seen: HashSet<String> = HashSet::new();
        // Every address a page in the output answers to (as requested and
        // as finally served).
        let mut emitted: HashSet<String> = HashSet::new();
        seen.insert(dedupe_key(&start_url));
        let mut frontier: Vec<(Url, Option<String>)> = vec![(start_url.clone(), None)];
        let mut depth = 0u32;
        let mut started = 0usize;
        let mut left_over = 0usize;
        let mut timed_out = 0usize;
        let mut start_refusal: Option<String> = None;

        // One level of links at a time, so a page's depth is always its
        // shortest distance from the start page and two runs of the same
        // crawl visit the same pages in the same order.
        while !frontier.is_empty() {
            let mut batch: Vec<(Url, Option<String>)> = Vec::new();
            let mut waiting = frontier.into_iter();
            for (url, parent) in waiting.by_ref() {
                if emitted.contains(&dedupe_key(&url)) {
                    // An earlier page redirected here: already in the output.
                    out.stats.skipped_duplicate += 1;
                    continue;
                }
                if started + batch.len() >= opts.max_pages {
                    left_over += 1;
                    break;
                }
                if out_of_time() {
                    timed_out += 1;
                    continue;
                }
                if !opts.ignore_robots
                    && let Err(why) = robots.check(self, &url).await
                {
                    out.stats.skipped_robots += 1;
                    if out.robots_disallowed.len() < MAX_LISTED_SKIPS {
                        out.robots_disallowed.push(url.to_string());
                    }
                    if depth == 0 {
                        start_refusal = Some(why);
                    }
                    continue;
                }
                batch.push((url, parent));
            }
            left_over += waiting.count();
            started += batch.len();

            let mut next: Vec<(Url, Option<String>)> = Vec::new();
            let fetch = &opts.fetch;
            let mut results =
                futures::stream::iter(batch.into_iter().map(|(url, parent)| async move {
                    // Pages already being fetched finish; no new one starts
                    // once the time is up.
                    if out_of_time() {
                        return (url, parent, None);
                    }
                    let result = self.fetch(url.as_str(), fetch).await;
                    (url, parent, Some(result))
                }))
                .buffered(opts.concurrency);

            while let Some((requested, parent, result)) = results.next().await {
                let Some(mut result) = result else {
                    timed_out += 1;
                    continue;
                };
                let requested_key = dedupe_key(&requested);
                let final_url = Url::parse(&result.final_url).ok();
                let final_key = final_url.as_ref().map(dedupe_key);
                // The same page reached under two addresses (a redirect, a
                // trailing slash) is reported once.
                let duplicate = emitted.contains(&requested_key)
                    || final_key.as_ref().is_some_and(|k| emitted.contains(k));
                if duplicate {
                    out.stats.skipped_duplicate += 1;
                    continue;
                }
                emitted.insert(requested_key);
                if let Some(k) = final_key {
                    seen.insert(k.clone());
                    emitted.insert(k);
                }

                let left_scope = final_url
                    .as_ref()
                    .is_some_and(|f| !in_scope(opts.scope, &start_url, f));
                if left_scope && result.is_ok() && depth < opts.depth {
                    result.warn(
                        "left_scope: this page redirected to another site; its links were not followed",
                    );
                }
                if result.is_ok() && depth < opts.depth && !left_scope {
                    for link in &result.links {
                        let Ok(target) = Url::parse(&link.url) else {
                            continue;
                        };
                        if !matches!(target.scheme(), "http" | "https") {
                            continue;
                        }
                        let key = dedupe_key(&target);
                        if !seen.insert(key) {
                            continue;
                        }
                        if !in_scope(opts.scope, &start_url, &target) {
                            out.stats.skipped_scope += 1;
                            continue;
                        }
                        let wanted = (filters.include.is_empty()
                            || filters.include.iter().any(|r| r.is_match(target.as_str())))
                            && !filters.exclude.iter().any(|r| r.is_match(target.as_str()))
                            && !looks_like_a_file(&target);
                        if !wanted {
                            out.stats.skipped_filter += 1;
                            continue;
                        }
                        next.push((target, Some(result.final_url.clone())));
                    }
                }

                out.stats.pages_fetched += 1;
                if result.is_ok() {
                    out.stats.pages_ok += 1;
                } else {
                    out.stats.pages_failed += 1;
                }
                let page = CrawlPage {
                    depth,
                    parent,
                    result,
                };
                on_page(&page);
                out.pages.push(page);
            }
            drop(results);

            if timed_out > 0 {
                timed_out += next.len();
                break;
            }
            if left_over > 0 {
                left_over += next.len();
                break;
            }
            frontier = next;
            depth += 1;
        }

        out.stats.not_fetched_page_limit = left_over;
        if left_over > 0 {
            out.warnings.push(format!(
                "page_limit: stopped at {} pages with {left_over} more links in line",
                opts.max_pages
            ));
        }
        out.stats.not_fetched_time_limit = timed_out;
        if timed_out > 0 {
            out.warnings.push(format!(
                "time_limit: stopped after {} s with {timed_out} more links in line",
                opts.max_secs.unwrap_or_default()
            ));
        }
        out.stats.elapsed_ms = clock.elapsed().as_millis() as u64;
        out.finished_at = now_rfc3339();

        if out.stats.pages_ok > 0 {
            out.status = Status::Ok;
        } else if let Some(why) = start_refusal {
            out.status = Status::Blocked;
            out.error = Some(format!(
                "the start URL may not be crawled: {why} (use --ignore-robots to override)"
            ));
        } else if let Some(first) = out.pages.first() {
            out.status = first.result.status;
            out.error = first.result.error.clone();
        } else {
            out.error = Some("nothing was fetched".into());
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn scope_rules() {
        let start = u("https://www.example.com/docs/");
        // host: same host, www or not
        assert!(in_scope(Scope::Host, &start, &u("https://example.com/a")));
        assert!(in_scope(
            Scope::Host,
            &start,
            &u("https://www.example.com/b")
        ));
        assert!(!in_scope(
            Scope::Host,
            &start,
            &u("https://blog.example.com/")
        ));
        assert!(!in_scope(Scope::Host, &start, &u("https://example.org/")));
        assert!(!in_scope(
            Scope::Host,
            &start,
            &u("https://example.com:8443/")
        ));
        assert!(in_scope(
            Scope::Host,
            &start,
            &u("http://example.com/plain")
        ));
        // domain: subdomains too
        assert!(in_scope(
            Scope::Domain,
            &start,
            &u("https://blog.example.com/")
        ));
        assert!(!in_scope(Scope::Domain, &start, &u("https://example.org/")));
        assert!(!in_scope(
            Scope::Domain,
            &start,
            &u("https://notexample.com/")
        ));
        // any
        assert!(in_scope(Scope::Any, &start, &u("https://elsewhere.net/")));
    }

    #[test]
    fn robots_rules_are_applied_for_the_scrapr_agent() {
        let robots = "User-agent: *\nDisallow: /private/\nAllow: /private/open\n\n\
                      User-agent: otherbot\nDisallow: /\n";
        assert!(robots_allow(robots, &u("https://x.test/")));
        assert!(robots_allow(robots, &u("https://x.test/public/page")));
        assert!(!robots_allow(robots, &u("https://x.test/private/page")));
        assert!(robots_allow(robots, &u("https://x.test/private/open/page")));

        // A group naming scrapr wins over the wildcard group.
        let named = "User-agent: *\nDisallow:\n\nUser-agent: scrapr\nDisallow: /no-scrapr/\n";
        assert!(!robots_allow(named, &u("https://x.test/no-scrapr/a")));
        assert!(robots_allow(named, &u("https://x.test/anything-else")));

        let closed = "User-agent: *\nDisallow: /\n";
        assert!(!robots_allow(closed, &u("https://x.test/")));
        // An empty or non-robots body allows everything.
        assert!(robots_allow("", &u("https://x.test/a")));
        assert!(robots_allow(
            "<html><body>not robots</body></html>",
            &u("https://x.test/a")
        ));
    }

    #[test]
    fn file_links_are_recognised() {
        assert!(looks_like_a_file(&u("https://x.test/a/photo.JPG")));
        assert!(looks_like_a_file(&u("https://x.test/paper.pdf?dl=1")));
        assert!(looks_like_a_file(&u("https://x.test/app.js")));
        assert!(!looks_like_a_file(&u("https://x.test/page.html")));
        assert!(!looks_like_a_file(&u("https://x.test/docs/v1.2/")));
        assert!(!looks_like_a_file(&u("https://x.test/about")));
        assert!(!looks_like_a_file(&u("https://x.test/index.php?id=3")));
    }

    #[test]
    fn fragments_do_not_make_new_pages() {
        assert_eq!(
            dedupe_key(&u("https://x.test/a#top")),
            dedupe_key(&u("https://x.test/a#bottom"))
        );
        assert_ne!(
            dedupe_key(&u("https://x.test/a?p=1")),
            dedupe_key(&u("https://x.test/a?p=2"))
        );
    }

    #[test]
    fn options_are_validated() {
        let bad_regex = CrawlOptions {
            include: vec!["(".into()],
            ..CrawlOptions::default()
        };
        assert!(matches!(
            bad_regex.validate(),
            Err(ScraprError::Pattern(_, _))
        ));
        let zero = CrawlOptions {
            max_pages: 0,
            ..CrawlOptions::default()
        };
        assert!(zero.validate().is_err());
        let wide = CrawlOptions {
            concurrency: 99,
            ..CrawlOptions::default()
        };
        assert!(wide.validate().is_err());
        CrawlOptions::default().validate().unwrap();
    }
}
