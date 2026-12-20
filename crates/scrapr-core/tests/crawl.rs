//! Crawling against local mock servers.

mod common;

use common::{engine, engine_with, test_config};
use scrapr_core::{CrawlOptions, FetchOptions, Mode, Scope, Status};
use std::time::{Duration, Instant};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// A page with enough prose to count as content, linking to `links`.
fn page(title: &str, links: &[&str]) -> ResponseTemplate {
    let anchors: String = links
        .iter()
        .map(|l| format!(r#"<li><a href="{l}">Go to {l}</a></li>"#))
        .collect();
    let body = format!(
        r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8"><title>{title}</title></head>
<body><article>
<h1>{title}</h1>
<p>{title} is a page of the crawl test site. It has several sentences of ordinary prose so
that the readability pass accepts it as real content rather than boilerplate or navigation.</p>
<p>The second paragraph adds more words about nothing in particular, which is exactly what a
test fixture needs in order to look like a normal web page with something to say.</p>
<ul>{anchors}</ul>
</article></body></html>"#
    );
    ResponseTemplate::new(200).set_body_raw(body, "text/html; charset=utf-8")
}

async fn mount(server: &MockServer, at: &str, response: ResponseTemplate) {
    Mock::given(method("GET"))
        .and(path(at))
        .respond_with(response)
        .mount(server)
        .await;
}

async fn robots(server: &MockServer, body: &str) {
    mount(
        server,
        "/robots.txt",
        ResponseTemplate::new(200).set_body_raw(body.to_string(), "text/plain"),
    )
    .await;
}

/// How many times `at` was requested.
async fn hits(server: &MockServer, at: &str) -> usize {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path() == at)
        .count()
}

fn opts(depth: u32) -> CrawlOptions {
    CrawlOptions {
        depth,
        fetch: FetchOptions {
            mode: Mode::Static,
            use_cache: false,
            ..FetchOptions::default()
        },
        ..CrawlOptions::default()
    }
}

/// The paths of the crawled pages, in output order.
fn paths(result: &scrapr_core::CrawlResult) -> Vec<String> {
    result
        .pages
        .iter()
        .map(|p| url::Url::parse(&p.result.url).unwrap().path().to_string())
        .collect()
}

/// `/` -> `/a`, `/b`; `/a` -> `/a1`; `/a1` -> `/a2`.
async fn small_site() -> MockServer {
    let server = MockServer::start().await;
    mount(&server, "/", page("Home", &["/a", "/b"])).await;
    mount(&server, "/a", page("Page A", &["/a1", "/"])).await;
    mount(&server, "/b", page("Page B", &["/a"])).await;
    mount(&server, "/a1", page("Page A1", &["/a2"])).await;
    mount(&server, "/a2", page("Page A2", &[])).await;
    server
}

#[tokio::test]
async fn depth_limits_how_far_links_are_followed() {
    let server = small_site().await;
    let (engine, _home) = engine().await;
    let start = format!("{}/", server.uri());

    let r = engine.crawl(&start, &opts(0)).await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert_eq!(paths(&r), ["/"]);
    assert_eq!(r.pages[0].depth, 0);
    assert!(r.pages[0].parent.is_none());

    let r = engine.crawl(&start, &opts(1)).await;
    assert_eq!(paths(&r), ["/", "/a", "/b"]);
    assert_eq!(r.pages[1].depth, 1);
    assert_eq!(r.pages[1].parent.as_deref(), Some(start.as_str()));

    let r = engine.crawl(&start, &opts(2)).await;
    assert_eq!(paths(&r), ["/", "/a", "/b", "/a1"]);
    assert_eq!(r.pages[3].depth, 2);
    assert_eq!(
        r.pages[3].parent.as_deref(),
        Some(format!("{}/a", server.uri()).as_str())
    );

    let r = engine.crawl(&start, &opts(9)).await;
    assert_eq!(paths(&r), ["/", "/a", "/b", "/a1", "/a2"]);
    assert_eq!(r.stats.pages_fetched, 5);
    assert_eq!(r.stats.pages_ok, 5);
    assert_eq!(r.stats.pages_failed, 0);
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    for p in &r.pages {
        assert_eq!(p.result.status, Status::Ok);
        assert!(p.result.text.contains("crawl test site"));
    }
}

#[tokio::test]
async fn every_page_is_fetched_once() {
    // Pages link to each other in circles, and some links differ only by
    // their fragment.
    let server = MockServer::start().await;
    mount(
        &server,
        "/",
        page("Home", &["/a", "/a#section", "/b", "/#top"]),
    )
    .await;
    mount(&server, "/a", page("Page A", &["/", "/b#part", "/c"])).await;
    mount(&server, "/b", page("Page B", &["/a", "/c#x", "/c#y"])).await;
    mount(&server, "/c", page("Page C", &["/", "/a", "/b"])).await;
    let (engine, _home) = engine().await;
    let r = engine.crawl(&format!("{}/", server.uri()), &opts(9)).await;
    assert_eq!(paths(&r), ["/", "/a", "/b", "/c"]);
    assert_eq!(r.stats.pages_fetched, 4);
    for at in ["/", "/a", "/b", "/c"] {
        assert_eq!(hits(&server, at).await, 1, "{at}");
    }
    assert_eq!(hits(&server, "/robots.txt").await, 1);
}

#[tokio::test]
async fn max_pages_stops_the_crawl() {
    let server = MockServer::start().await;
    let links: Vec<String> = (1..=10).map(|i| format!("/p{i}")).collect();
    let refs: Vec<&str> = links.iter().map(String::as_str).collect();
    mount(&server, "/", page("Home", &refs)).await;
    for l in &links {
        mount(&server, l, page(&format!("Page {l}"), &["/deeper"])).await;
    }
    mount(&server, "/deeper", page("Deeper", &[])).await;
    let (engine, _home) = engine().await;

    let mut o = opts(3);
    o.max_pages = 4;
    let r = engine.crawl(&format!("{}/", server.uri()), &o).await;
    assert_eq!(r.status, Status::Ok);
    assert_eq!(paths(&r), ["/", "/p1", "/p2", "/p3"]);
    assert_eq!(r.max_pages, 4);
    // 7 pages of this level were left, plus the link the fetched ones found.
    assert_eq!(r.stats.not_fetched_page_limit, 8);
    assert!(
        r.warnings.iter().any(|w| w.starts_with("page_limit:")),
        "{:?}",
        r.warnings
    );
    assert_eq!(hits(&server, "/p4").await, 0);
    assert_eq!(hits(&server, "/deeper").await, 0);
}

#[tokio::test]
async fn scope_keeps_the_crawl_on_the_site() {
    let other_port = MockServer::start().await;
    mount(&other_port, "/landing", page("Other port", &[])).await;
    let other_host = MockServer::start().await;
    mount(&other_host, "/far", page("Other host", &[])).await;
    let far = format!("http://localhost:{}/far", other_host.address().port());
    let near = format!("{}/landing", other_port.uri());

    let server = MockServer::start().await;
    mount(&server, "/", page("Home", &["/inside", &near, &far])).await;
    mount(&server, "/inside", page("Inside", &[])).await;
    let (engine, _home) = engine().await;
    let start = format!("{}/", server.uri());

    // Default: this host (and port) only.
    let r = engine.crawl(&start, &opts(2)).await;
    assert_eq!(r.scope, Scope::Host);
    assert_eq!(paths(&r), ["/", "/inside"]);
    assert_eq!(r.stats.skipped_scope, 2);
    assert_eq!(hits(&other_port, "/landing").await, 0);
    assert_eq!(hits(&other_host, "/far").await, 0);

    // Same domain: the other server on 127.0.0.1 counts, localhost does not.
    let mut o = opts(2);
    o.scope = Scope::Domain;
    let r = engine.crawl(&start, &o).await;
    assert_eq!(paths(&r), ["/", "/inside", "/landing"]);
    assert_eq!(r.stats.skipped_scope, 1);
    assert_eq!(hits(&other_host, "/far").await, 0);

    // Any site.
    let mut o = opts(2);
    o.scope = Scope::Any;
    let r = engine.crawl(&start, &o).await;
    assert_eq!(paths(&r), ["/", "/inside", "/landing", "/far"]);
    assert_eq!(r.stats.skipped_scope, 0);
    assert_eq!(r.stats.pages_ok, 4);
}

#[tokio::test]
async fn robots_txt_is_respected() {
    let server = MockServer::start().await;
    robots(
        &server,
        "User-agent: *\nDisallow: /private/\nAllow: /private/open\n",
    )
    .await;
    mount(
        &server,
        "/",
        page("Home", &["/public", "/private/secret", "/private/open"]),
    )
    .await;
    mount(&server, "/public", page("Public", &[])).await;
    mount(&server, "/private/secret", page("Secret", &[])).await;
    mount(&server, "/private/open", page("Open", &[])).await;
    let (engine, _home) = engine().await;
    let start = format!("{}/", server.uri());

    let r = engine.crawl(&start, &opts(1)).await;
    assert_eq!(r.status, Status::Ok);
    assert_eq!(paths(&r), ["/", "/public", "/private/open"]);
    assert_eq!(r.stats.skipped_robots, 1);
    assert_eq!(
        r.robots_disallowed,
        [format!("{}/private/secret", server.uri())]
    );
    assert_eq!(hits(&server, "/private/secret").await, 0);
    assert_eq!(hits(&server, "/robots.txt").await, 1);
    assert!(!r.warnings.iter().any(|w| w.starts_with("robots_ignored")));
}

#[tokio::test]
async fn ignore_robots_is_an_explicit_and_visible_choice() {
    let server = MockServer::start().await;
    robots(&server, "User-agent: *\nDisallow: /\n").await;
    mount(&server, "/", page("Home", &["/private"])).await;
    mount(&server, "/private", page("Private", &[])).await;
    let (engine, _home) = engine().await;
    let start = format!("{}/", server.uri());

    // Respecting robots.txt: nothing may be crawled, and the result says so.
    let r = engine.crawl(&start, &opts(1)).await;
    assert_eq!(r.status, Status::Blocked);
    assert!(r.pages.is_empty());
    assert_eq!(r.stats.skipped_robots, 1);
    let err = r.error.as_deref().unwrap();
    assert!(err.contains("robots.txt"), "{err}");
    assert!(err.contains("--ignore-robots"), "{err}");
    assert_eq!(hits(&server, "/").await, 0);

    let mut o = opts(1);
    o.ignore_robots = true;
    let r = engine.crawl(&start, &o).await;
    assert_eq!(r.status, Status::Ok);
    assert_eq!(paths(&r), ["/", "/private"]);
    assert!(
        r.warnings.iter().any(|w| w.starts_with("robots_ignored:")),
        "{:?}",
        r.warnings
    );
    // robots.txt was only read by the first, respectful crawl.
    assert_eq!(hits(&server, "/robots.txt").await, 1);
}

#[tokio::test]
async fn a_rule_for_scrapr_overrides_the_wildcard_rule() {
    let server = MockServer::start().await;
    robots(
        &server,
        "User-agent: *\nDisallow: /\n\nUser-agent: scrapr\nDisallow: /no-scrapr\n",
    )
    .await;
    mount(&server, "/", page("Home", &["/yes", "/no-scrapr"])).await;
    mount(&server, "/yes", page("Yes", &[])).await;
    mount(&server, "/no-scrapr", page("No", &[])).await;
    let (engine, _home) = engine().await;
    let r = engine.crawl(&format!("{}/", server.uri()), &opts(1)).await;
    assert_eq!(paths(&r), ["/", "/yes"]);
    assert_eq!(r.stats.skipped_robots, 1);
}

#[tokio::test]
async fn a_missing_robots_txt_allows_the_crawl() {
    let server = small_site().await; // robots.txt answers 404
    let (engine, _home) = engine().await;
    let r = engine.crawl(&format!("{}/", server.uri()), &opts(1)).await;
    assert_eq!(r.status, Status::Ok);
    assert_eq!(r.stats.pages_ok, 3);
    assert_eq!(r.stats.skipped_robots, 0);
}

#[tokio::test]
async fn an_unavailable_robots_txt_puts_the_site_off_limits() {
    let server = small_site().await;
    mount(&server, "/robots.txt", ResponseTemplate::new(503)).await;
    let (engine, _home) = engine().await;
    let r = engine.crawl(&format!("{}/", server.uri()), &opts(1)).await;
    assert_eq!(r.status, Status::Blocked);
    assert!(r.pages.is_empty());
    let err = r.error.as_deref().unwrap();
    assert!(err.contains("HTTP 503"), "{err}");
    assert_eq!(hits(&server, "/").await, 0);
}

#[tokio::test]
async fn include_and_exclude_choose_which_links_to_follow() {
    let server = MockServer::start().await;
    mount(
        &server,
        "/",
        page(
            "Home",
            &[
                "/docs/intro",
                "/docs/draft-notes",
                "/blog/post",
                "/docs/manual.pdf",
                "/docs/logo.png",
            ],
        ),
    )
    .await;
    for at in ["/docs/intro", "/docs/draft-notes", "/blog/post"] {
        mount(&server, at, page(at, &[])).await;
    }
    let (engine, _home) = engine().await;
    let start = format!("{}/", server.uri());

    let mut o = opts(1);
    o.include = vec!["/docs/".into()];
    o.exclude = vec!["draft".into()];
    let r = engine.crawl(&start, &o).await;
    assert_eq!(paths(&r), ["/", "/docs/intro"]);
    // draft-notes (excluded), blog/post (not included), and the two files.
    assert_eq!(r.stats.skipped_filter, 4);
    assert_eq!(hits(&server, "/docs/manual.pdf").await, 0);

    // Without filters, pages are followed but files still are not.
    let r = engine.crawl(&start, &opts(1)).await;
    assert_eq!(
        paths(&r),
        ["/", "/docs/intro", "/docs/draft-notes", "/blog/post"]
    );
    assert_eq!(r.stats.skipped_filter, 2);
}

#[tokio::test]
async fn bad_options_fail_before_any_request() {
    let server = small_site().await;
    let (engine, _home) = engine().await;
    let start = format!("{}/", server.uri());

    let mut o = opts(1);
    o.include = vec!["(unclosed".into()];
    let r = engine.crawl(&start, &o).await;
    assert_eq!(r.status, Status::Error);
    assert!(r.error.as_deref().unwrap().contains("(unclosed"));

    let mut o = opts(1);
    o.max_pages = 0;
    assert_eq!(engine.crawl(&start, &o).await.status, Status::Error);

    let r = engine.crawl("ftp://example.com/", &opts(1)).await;
    assert_eq!(r.status, Status::Error);
    assert!(r.error.as_deref().unwrap().contains("invalid URL"));

    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn failed_pages_are_reported_and_do_not_stop_the_crawl() {
    let server = MockServer::start().await;
    mount(&server, "/", page("Home", &["/gone", "/fine"])).await;
    mount(&server, "/fine", page("Fine", &[])).await;
    let (engine, _home) = engine().await;
    let r = engine.crawl(&format!("{}/", server.uri()), &opts(1)).await;
    assert_eq!(r.status, Status::Ok);
    assert_eq!(paths(&r), ["/", "/gone", "/fine"]);
    assert_eq!(r.pages[1].result.status, Status::NotFound);
    assert_eq!(r.pages[1].result.http_status, Some(404));
    assert!(r.pages[1].result.text.is_empty());
    assert_eq!(r.stats.pages_ok, 2);
    assert_eq!(r.stats.pages_failed, 1);
}

#[tokio::test]
async fn a_failing_start_page_fails_the_crawl_with_its_status() {
    let server = MockServer::start().await;
    let (engine, _home) = engine().await;
    let r = engine
        .crawl(&format!("{}/nothing-here", server.uri()), &opts(2))
        .await;
    assert_eq!(r.status, Status::NotFound);
    assert_eq!(r.pages.len(), 1);
    assert!(r.error.is_some());
    assert_eq!(r.stats.pages_ok, 0);
}

#[tokio::test]
async fn a_page_behind_a_redirect_is_reported_once() {
    let server = MockServer::start().await;
    // `/about` redirects to `/about/`, and both addresses are linked.
    mount(&server, "/", page("Home", &["/about", "/about/", "/more"])).await;
    mount(
        &server,
        "/about",
        ResponseTemplate::new(301).insert_header("location", "/about/"),
    )
    .await;
    mount(&server, "/about/", page("About", &["/team"])).await;
    mount(&server, "/more", page("More", &["/about/", "/about"])).await;
    mount(&server, "/team", page("Team", &[])).await;
    let (engine, _home) = engine().await;
    let r = engine.crawl(&format!("{}/", server.uri()), &opts(2)).await;

    assert_eq!(r.status, Status::Ok);
    let finals: Vec<String> = r
        .pages
        .iter()
        .map(|p| {
            url::Url::parse(&p.result.final_url)
                .unwrap()
                .path()
                .to_string()
        })
        .collect();
    assert_eq!(finals, ["/", "/about/", "/more", "/team"]);
    assert_eq!(r.stats.pages_fetched, 4);
    assert_eq!(r.stats.skipped_duplicate, 1);
}

#[tokio::test]
async fn a_redirect_off_the_site_is_not_followed_further() {
    let elsewhere = MockServer::start().await;
    mount(
        &elsewhere,
        "/landing",
        page("Elsewhere", &["/elsewhere-only"]),
    )
    .await;
    mount(&elsewhere, "/elsewhere-only", page("Deep", &[])).await;

    let server = MockServer::start().await;
    mount(&server, "/", page("Home", &["/out"])).await;
    mount(
        &server,
        "/out",
        ResponseTemplate::new(302)
            .insert_header("location", format!("{}/landing", elsewhere.uri()).as_str()),
    )
    .await;
    let (engine, _home) = engine().await;
    let r = engine.crawl(&format!("{}/", server.uri()), &opts(3)).await;

    assert_eq!(r.pages.len(), 2);
    let out = &r.pages[1].result;
    assert_eq!(out.status, Status::Ok);
    assert!(out.final_url.ends_with("/landing"));
    assert!(
        out.warnings.iter().any(|w| w.starts_with("left_scope:")),
        "{:?}",
        out.warnings
    );
    assert_eq!(hits(&elsewhere, "/elsewhere-only").await, 0);
}

#[tokio::test]
async fn pages_are_fetched_concurrently_but_reported_in_link_order() {
    let server = MockServer::start().await;
    let links: Vec<String> = (1..=8).map(|i| format!("/slow{i}")).collect();
    let refs: Vec<&str> = links.iter().map(String::as_str).collect();
    mount(&server, "/", page("Home", &refs)).await;
    for (i, l) in links.iter().enumerate() {
        // Later links answer sooner, so completion order is the reverse.
        let delay = Duration::from_millis(500 - 40 * i as u64);
        mount(&server, l, page(l, &[]).set_delay(delay)).await;
    }
    let (engine, _home) = engine().await;
    let start = format!("{}/", server.uri());

    let mut o = opts(1);
    o.concurrency = 8;
    let clock = Instant::now();
    let mut seen_by_callback = Vec::new();
    let r = engine
        .crawl_with(&start, &o, |p| seen_by_callback.push(p.result.url.clone()))
        .await;
    let took = clock.elapsed();

    assert_eq!(r.stats.pages_ok, 9);
    let mut expected = vec!["/".to_string()];
    expected.extend(links.iter().cloned());
    assert_eq!(paths(&r), expected);
    assert_eq!(
        seen_by_callback,
        r.pages
            .iter()
            .map(|p| p.result.url.clone())
            .collect::<Vec<_>>()
    );
    // One at a time this is over 2.8 s of waiting.
    assert!(took < Duration::from_millis(2200), "took {took:?}");
}

#[tokio::test]
async fn a_hundred_pages_with_concurrency_eight() {
    let server = MockServer::start().await;
    // A hub linking to 11 sections of 8 pages each: 1 + 11 + 88 = 100 pages.
    let sections: Vec<String> = (0..11).map(|s| format!("/s{s}")).collect();
    let refs: Vec<&str> = sections.iter().map(String::as_str).collect();
    mount(&server, "/", page("Hub", &refs)).await;
    for s in &sections {
        let leaves: Vec<String> = (0..8).map(|i| format!("{s}/p{i}")).collect();
        let leaf_refs: Vec<&str> = leaves.iter().map(String::as_str).collect();
        mount(&server, s, page(s, &leaf_refs)).await;
        for l in &leaves {
            mount(&server, l, page(l, &["/"])).await;
        }
    }
    let (engine, _home) = engine().await;
    let mut o = opts(2);
    o.max_pages = 100;
    o.concurrency = 8;
    let r = engine.crawl(&format!("{}/", server.uri()), &o).await;

    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert_eq!(r.stats.pages_fetched, 100);
    assert_eq!(r.stats.pages_ok, 100);
    assert_eq!(r.stats.pages_failed, 0);
    assert_eq!(r.stats.not_fetched_page_limit, 0);
    let mut unique: Vec<&str> = r.pages.iter().map(|p| p.result.url.as_str()).collect();
    unique.sort_unstable();
    unique.dedup();
    assert_eq!(unique.len(), 100);
}

#[tokio::test]
async fn the_crawl_obeys_the_rate_limit() {
    let server = small_site().await;
    let mut config = test_config();
    config.rate_limit.default_rps = 5.0; // one request every 200 ms
    let (engine, _home) = engine_with(config).await;
    let mut o = opts(1);
    o.concurrency = 8;
    let clock = Instant::now();
    let r = engine.crawl(&format!("{}/", server.uri()), &o).await;
    let took = clock.elapsed();
    assert_eq!(r.stats.pages_ok, 3);
    // robots.txt + 3 pages = 4 requests, so at least 3 gaps of 200 ms even
    // though 8 pages may be in flight at once.
    assert!(took >= Duration::from_millis(560), "took {took:?}");
}

#[tokio::test]
async fn a_time_limit_stops_the_crawl_and_keeps_what_was_fetched() {
    let server = MockServer::start().await;
    let links: Vec<String> = (1..=6).map(|i| format!("/slow{i}")).collect();
    let refs: Vec<&str> = links.iter().map(String::as_str).collect();
    mount(&server, "/", page("Home", &refs)).await;
    for l in &links {
        mount(
            &server,
            l,
            page(&format!("Page {l}"), &["/deeper"]).set_delay(Duration::from_millis(600)),
        )
        .await;
    }
    mount(&server, "/deeper", page("Deeper", &[])).await;
    let (engine, _home) = engine().await;

    let mut o = opts(3);
    o.concurrency = 1;
    o.max_secs = Some(1);
    let clock = Instant::now();
    let r = engine.crawl(&format!("{}/", server.uri()), &o).await;
    let took = clock.elapsed();

    // One page at a time, 0.6 s each: the start page and the first slow
    // pages make it, the rest are not started.
    assert_eq!(r.status, Status::Ok);
    assert!(
        (2..=4).contains(&r.stats.pages_fetched),
        "pages fetched: {:?}",
        r.stats
    );
    assert_eq!(r.stats.pages_ok, r.stats.pages_fetched);
    // Every slow page is either in the output or counted as not fetched,
    // together with the one link the fetched pages found.
    assert_eq!(
        r.stats.pages_fetched + r.stats.not_fetched_time_limit,
        1 + links.len() + 1,
        "{:?}",
        r.stats
    );
    assert_eq!(r.stats.not_fetched_page_limit, 0);
    let warning = r
        .warnings
        .iter()
        .find(|w| w.starts_with("time_limit:"))
        .unwrap_or_else(|| panic!("no time_limit warning in {:?}", r.warnings));
    assert!(warning.contains("after 1 s"), "{warning}");
    assert_eq!(hits(&server, "/deeper").await, 0);
    assert_eq!(hits(&server, "/slow6").await, 0);
    assert!(took < Duration::from_secs(4), "took {took:?}");

    // Without a limit the same crawl fetches everything.
    let mut unlimited = opts(1);
    unlimited.concurrency = 6;
    let all = engine
        .crawl(&format!("{}/", server.uri()), &unlimited)
        .await;
    assert_eq!(all.stats.pages_fetched, 7);
    assert_eq!(all.stats.not_fetched_time_limit, 0);
    assert!(!all.warnings.iter().any(|w| w.starts_with("time_limit:")));

    // A limit of zero seconds is a mistake, not "no pages".
    let mut zero = opts(1);
    zero.max_secs = Some(0);
    let refused = engine.crawl(&format!("{}/", server.uri()), &zero).await;
    assert_eq!(refused.status, Status::Error);
    assert!(
        refused
            .error
            .as_deref()
            .is_some_and(|e| e.contains("time limit")),
        "{:?}",
        refused.error
    );
}

#[tokio::test]
async fn the_result_serializes_with_fetch_fields_flattened_into_pages() {
    let server = small_site().await;
    let (engine, _home) = engine().await;
    let r = engine.crawl(&format!("{}/", server.uri()), &opts(1)).await;
    let v = serde_json::to_value(&r).unwrap();

    for key in [
        "status",
        "url",
        "started_at",
        "finished_at",
        "depth",
        "max_pages",
        "scope",
        "stats",
        "robots_disallowed",
        "warnings",
        "error",
        "pages",
    ] {
        assert!(v.get(key).is_some(), "missing `{key}`");
    }
    assert_eq!(v["status"], "ok");
    assert_eq!(v["scope"], "host");
    assert_eq!(v["stats"]["pages_fetched"], 3);
    let first = &v["pages"][0];
    for key in [
        "depth",
        "parent",
        "status",
        "url",
        "final_url",
        "fetched_at",
        "method",
        "http_status",
        "content_hash",
        "adapter",
        "title",
        "text",
        "markdown",
        "links",
        "data",
        "cached",
        "warnings",
        "error",
    ] {
        assert!(first.get(key).is_some(), "page is missing `{key}`");
    }
    assert_eq!(first["depth"], 0);
    assert!(first["parent"].is_null());
    assert_eq!(first["method"], "static");
    assert_eq!(v["pages"][1]["depth"], 1);
}
