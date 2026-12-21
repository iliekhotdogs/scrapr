//! Static fetch pipeline against a local mock server.

mod common;

use common::{article_html, engine, engine_with, test_config};
use scrapr_core::{AdapterKind, FetchOptions, Method, SelectorSpec, Status};
use std::io::Write;
use std::time::Duration;
use wiremock::matchers::{header_regex, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn html(body: impl Into<String>) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.into(), "text/html; charset=utf-8")
}

async fn hits(server: &MockServer) -> usize {
    server.received_requests().await.unwrap_or_default().len()
}

fn no_cache() -> FetchOptions {
    FetchOptions {
        use_cache: false,
        ..FetchOptions::default()
    }
}

#[tokio::test]
async fn fetches_a_static_page_with_the_full_schema() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/article"))
        .respond_with(html(article_html("Static Test Page", "MARKER-STATIC.")))
        .mount(&server)
        .await;
    let (engine, _home) = engine().await;
    let url = format!("{}/article", server.uri());
    let r = engine.fetch(&url, &no_cache()).await;

    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert_eq!(r.method, Method::Static);
    assert_eq!(r.adapter, AdapterKind::Generic);
    assert_eq!(r.http_status, Some(200));
    assert_eq!(r.url, url);
    assert_eq!(r.final_url, url);
    assert_eq!(r.title.as_deref(), Some("Static Test Page"));
    assert!(r.text.contains("MARKER-STATIC."), "{}", r.text);
    assert!(r.markdown.contains("[the next page]"), "{}", r.markdown);
    assert!(r.links.iter().any(|l| l.url.ends_with("/next")));
    assert!(
        r.links
            .iter()
            .any(|l| l.url == "https://other.example.org/")
    );
    assert!(!r.cached);
    assert!(r.error.is_none());
    assert!(r.html.is_none());
    let hash = r.content_hash.as_deref().unwrap();
    assert!(
        hash.starts_with("sha256:") && hash.len() == 7 + 64,
        "{hash}"
    );
    assert_eq!(r.data["content_type"], "text/html");
    assert_eq!(r.data["extraction"], "readability");
    // fetched_at is RFC 3339 UTC
    assert!(
        r.fetched_at.ends_with('Z') && r.fetched_at.contains('T'),
        "{}",
        r.fetched_at
    );
}

#[tokio::test]
async fn sends_the_honest_default_user_agent() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(header_regex(
            "user-agent",
            r"^scrapr/\d+\.\d+\.\d+ \(personal research tool\)$",
        ))
        .respond_with(html(article_html("UA", "ua-ok.")))
        .mount(&server)
        .await;
    let (engine, _home) = engine().await;
    let r = engine.fetch(&server.uri(), &no_cache()).await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
}

#[tokio::test]
async fn follows_redirects_and_reports_the_final_url() {
    let server = MockServer::start().await;
    Mock::given(path("/a"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/b"))
        .mount(&server)
        .await;
    Mock::given(path("/b"))
        .respond_with(
            ResponseTemplate::new(301).insert_header("location", format!("{}/c", server.uri())),
        )
        .mount(&server)
        .await;
    Mock::given(path("/c"))
        .respond_with(html(article_html("Landed", "landed-here.")))
        .mount(&server)
        .await;
    let (engine, _home) = engine().await;
    let r = engine
        .fetch(&format!("{}/a", server.uri()), &no_cache())
        .await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert_eq!(r.url, format!("{}/a", server.uri()));
    assert_eq!(r.final_url, format!("{}/c", server.uri()));
    assert_eq!(r.data["redirects"].as_array().unwrap().len(), 2);
    assert!(r.text.contains("landed-here."));
}

#[tokio::test]
async fn a_redirect_loop_is_an_error_not_a_hang() {
    let server = MockServer::start().await;
    Mock::given(path("/loop"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/loop"))
        .mount(&server)
        .await;
    let mut cfg = test_config();
    cfg.max_redirects = 3;
    let (engine, _home) = engine_with(cfg).await;
    let r = engine
        .fetch(&format!("{}/loop", server.uri()), &no_cache())
        .await;
    assert_eq!(r.status, Status::Error);
    assert!(
        r.error.as_deref().unwrap().contains("too many redirects"),
        "{:?}",
        r.error
    );
    assert_eq!(hits(&server).await, 4);
}

#[tokio::test]
async fn redirects_to_other_schemes_are_refused() {
    let server = MockServer::start().await;
    Mock::given(path("/x"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "file:///etc/passwd"))
        .mount(&server)
        .await;
    let (engine, _home) = engine().await;
    let r = engine
        .fetch(&format!("{}/x", server.uri()), &no_cache())
        .await;
    assert_eq!(r.status, Status::Error);
    assert!(
        r.error.as_deref().unwrap().contains("not allowed"),
        "{:?}",
        r.error
    );
}

#[tokio::test]
async fn gzip_bodies_are_decoded() {
    let server = MockServer::start().await;
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(article_html("Zipped", "gzip-marker.").as_bytes())
        .unwrap();
    let gz = enc.finish().unwrap();
    Mock::given(path("/gz"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-encoding", "gzip")
                .set_body_raw(gz, "text/html"),
        )
        .mount(&server)
        .await;
    let (engine, _home) = engine().await;
    let r = engine
        .fetch(&format!("{}/gz", server.uri()), &no_cache())
        .await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert!(r.text.contains("gzip-marker."));
}

#[tokio::test]
async fn not_found_is_reported_as_not_found() {
    let server = MockServer::start().await;
    Mock::given(path("/missing"))
        .respond_with(
            ResponseTemplate::new(404)
                .set_body_raw("<html><body><h1>Not here</h1></body></html>", "text/html"),
        )
        .mount(&server)
        .await;
    let (engine, _home) = engine().await;
    let r = engine
        .fetch(&format!("{}/missing", server.uri()), &no_cache())
        .await;
    assert_eq!(r.status, Status::NotFound);
    assert_eq!(r.http_status, Some(404));
    assert_eq!(r.text, "");
    assert_eq!(r.markdown, "");
    assert_eq!(r.content_hash, None);
    assert_eq!(r.error.as_deref(), Some("HTTP 404"));
    // 404 is final: no retries
    assert_eq!(hits(&server).await, 1);
}

#[tokio::test]
async fn a_429_followed_by_success_is_retried() {
    let server = MockServer::start().await;
    Mock::given(path("/flaky"))
        .respond_with(ResponseTemplate::new(429))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(path("/flaky"))
        .respond_with(html(article_html("Eventually", "second-try.")))
        .mount(&server)
        .await;
    let (engine, _home) = engine().await;
    let r = engine
        .fetch(&format!("{}/flaky", server.uri()), &no_cache())
        .await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert!(r.text.contains("second-try."));
    assert!(
        r.warnings.iter().any(|w| w.contains("2 attempts")),
        "{:?}",
        r.warnings
    );
    assert_eq!(hits(&server).await, 2);
}

#[tokio::test]
async fn a_persistent_429_ends_as_blocked() {
    let server = MockServer::start().await;
    Mock::given(path("/limited"))
        .respond_with(ResponseTemplate::new(429).set_body_string("slow down"))
        .mount(&server)
        .await;
    let (engine, _home) = engine().await;
    let r = engine
        .fetch(&format!("{}/limited", server.uri()), &no_cache())
        .await;
    assert_eq!(r.status, Status::Blocked);
    assert_eq!(r.http_status, Some(429));
    assert_eq!(r.text, "");
    // first attempt + 2 retries
    assert_eq!(hits(&server).await, 3);
}

#[tokio::test]
async fn a_long_retry_after_is_not_waited_out() {
    let server = MockServer::start().await;
    Mock::given(path("/later"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "3600"))
        .mount(&server)
        .await;
    let (engine, _home) = engine().await;
    let started = std::time::Instant::now();
    let r = engine
        .fetch(&format!("{}/later", server.uri()), &no_cache())
        .await;
    assert_eq!(r.status, Status::Blocked);
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(hits(&server).await, 1);
}

#[tokio::test]
async fn server_errors_are_retried_then_reported() {
    let server = MockServer::start().await;
    Mock::given(path("/down"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    let (engine, _home) = engine().await;
    let r = engine
        .fetch(&format!("{}/down", server.uri()), &no_cache())
        .await;
    assert_eq!(r.status, Status::Error);
    assert_eq!(r.http_status, Some(503));
    assert_eq!(r.error.as_deref(), Some("HTTP 503"));
    assert_eq!(hits(&server).await, 3);
}

#[tokio::test]
async fn forbidden_is_blocked_and_not_retried() {
    let server = MockServer::start().await;
    Mock::given(path("/forbidden"))
        .respond_with(
            ResponseTemplate::new(403)
                .set_body_raw("<html><body>Access denied</body></html>", "text/html"),
        )
        .mount(&server)
        .await;
    let (engine, _home) = engine().await;
    let r = engine
        .fetch(&format!("{}/forbidden", server.uri()), &no_cache())
        .await;
    assert_eq!(r.status, Status::Blocked);
    assert_eq!(r.http_status, Some(403));
    assert_eq!(r.text, "", "a block page is not content");
    assert_eq!(hits(&server).await, 1);
}

#[tokio::test]
async fn a_bot_challenge_served_with_200_is_blocked_not_ok() {
    let server = MockServer::start().await;
    let challenge = r#"<html><head><title>Just a moment...</title></head><body>
        <div class="cf-chl-widget"></div><p>Verifying you are human. This may take a few seconds.</p>
        <script src="/cdn-cgi/challenge-platform/h/b/orchestrate/chl_page/v1"></script></body></html>"#;
    Mock::given(path("/guarded"))
        .respond_with(html(challenge))
        .mount(&server)
        .await;
    let (engine, _home) = engine().await;
    let r = engine
        .fetch(&format!("{}/guarded", server.uri()), &no_cache())
        .await;
    assert_eq!(r.status, Status::Blocked, "{:?}", r.error);
    assert!(
        r.error.as_deref().unwrap().contains("cloudflare"),
        "{:?}",
        r.error
    );
    assert_eq!(r.text, "");
}

#[tokio::test]
async fn large_bodies_are_truncated_at_the_cap() {
    let server = MockServer::start().await;
    let big = "word ".repeat(40_000); // 200 kB
    Mock::given(path("/big"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(big, "text/plain"))
        .mount(&server)
        .await;
    let mut cfg = test_config();
    cfg.max_body_bytes = 10_000;
    let (engine, _home) = engine_with(cfg).await;
    let r = engine
        .fetch(&format!("{}/big", server.uri()), &no_cache())
        .await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert!(r.text.len() <= 10_000, "{}", r.text.len());
    assert!(r.text.len() > 9_000, "{}", r.text.len());
    assert!(
        r.warnings.iter().any(|w| w.starts_with("body_truncated")),
        "{:?}",
        r.warnings
    );
}

#[tokio::test]
async fn the_ssrf_guard_blocks_local_addresses_by_default() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(html(article_html("Internal", "internal-secret.")))
        .mount(&server)
        .await;
    let mut cfg = test_config();
    cfg.allow_private = false;
    let (engine, _home) = engine_with(cfg).await;

    let ip_url = format!("{}/admin", server.uri());
    let r = engine.fetch(&ip_url, &no_cache()).await;
    assert_eq!(r.status, Status::Error);
    assert!(
        r.error.as_deref().unwrap().contains("SSRF guard"),
        "{:?}",
        r.error
    );
    assert!(!r.text.contains("internal-secret"));

    let name_url = format!("http://localhost:{}/admin", server.address().port());
    let r = engine.fetch(&name_url, &no_cache()).await;
    assert_eq!(r.status, Status::Error);
    assert!(
        r.error.as_deref().unwrap().contains("SSRF guard"),
        "{:?}",
        r.error
    );

    assert_eq!(
        hits(&server).await,
        0,
        "no request may reach the local server"
    );
}

#[tokio::test]
async fn the_ssrf_guard_also_applies_to_redirect_targets() {
    let server = MockServer::start().await;
    let port = server.address().port();
    // 127.0.0.1:<port> is explicitly allowed, "localhost" is not.
    Mock::given(path("/start"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("location", format!("http://localhost:{port}/secret")),
        )
        .mount(&server)
        .await;
    Mock::given(path("/secret"))
        .respond_with(html(article_html("Secret", "internal-secret.")))
        .mount(&server)
        .await;
    let mut cfg = test_config();
    cfg.allow_private = false;
    cfg.allow_hosts = vec![format!("127.0.0.1:{port}")];
    let (engine, _home) = engine_with(cfg).await;
    let r = engine
        .fetch(&format!("{}/start", server.uri()), &no_cache())
        .await;
    assert_eq!(r.status, Status::Error);
    assert!(
        r.error.as_deref().unwrap().contains("SSRF guard"),
        "{:?}",
        r.error
    );
    assert!(!r.text.contains("internal-secret"));
    assert_eq!(
        hits(&server).await,
        1,
        "only the first hop may be requested"
    );
}

#[tokio::test]
async fn credentials_in_configured_headers_are_not_forwarded_to_other_hosts() {
    let first = MockServer::start().await;
    let second = MockServer::start().await;
    Mock::given(path("/go"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("location", format!("{}/landed", second.uri())),
        )
        .mount(&first)
        .await;
    Mock::given(path("/landed"))
        .respond_with(html(article_html("Other host", "other-host.")))
        .mount(&second)
        .await;
    let mut cfg = test_config();
    cfg.headers
        .insert("Authorization".into(), "Bearer top-secret".into());
    cfg.headers.insert("X-Custom".into(), "harmless".into());
    let (engine, _home) = engine_with(cfg).await;
    let r = engine
        .fetch(&format!("{}/go", first.uri()), &no_cache())
        .await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);

    let seen_first = &first.received_requests().await.unwrap()[0];
    assert_eq!(
        seen_first.headers.get("authorization").unwrap(),
        "Bearer top-secret"
    );
    let seen_second = &second.received_requests().await.unwrap()[0];
    assert!(seen_second.headers.get("authorization").is_none());
    assert_eq!(seen_second.headers.get("x-custom").unwrap(), "harmless");
}

#[tokio::test]
async fn the_cache_serves_repeat_requests_and_can_be_bypassed() {
    let server = MockServer::start().await;
    Mock::given(path("/cached"))
        .respond_with(html(article_html("Cache me", "cache-marker.")))
        .mount(&server)
        .await;
    let mut cfg = test_config();
    cfg.cache.enabled = true;
    let (engine, _home) = engine_with(cfg).await;
    let url = format!("{}/cached", server.uri());

    let first = engine.fetch(&url, &FetchOptions::default()).await;
    assert_eq!(first.status, Status::Ok, "{:?}", first.error);
    assert!(!first.cached);

    let second = engine.fetch(&url, &FetchOptions::default()).await;
    assert!(second.cached);
    assert_eq!(second.text, first.text);
    assert_eq!(second.content_hash, first.content_hash);
    assert_eq!(second.fetched_at, first.fetched_at);
    assert_eq!(hits(&server).await, 1);

    // different options are a different cache entry
    let full = engine
        .fetch(
            &url,
            &FetchOptions {
                full_page: true,
                ..FetchOptions::default()
            },
        )
        .await;
    assert!(!full.cached);
    assert_eq!(hits(&server).await, 2);

    let bypass = engine.fetch(&url, &no_cache()).await;
    assert!(!bypass.cached);
    assert_eq!(hits(&server).await, 3);
    engine.shutdown().await;
}

#[tokio::test]
async fn a_refresh_skips_the_cached_copy_and_replaces_it() {
    let server = MockServer::start().await;
    Mock::given(path("/news"))
        .respond_with(html(article_html("Old", "old-marker.")))
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(path("/news"))
        .respond_with(html(article_html("New", "new-marker.")))
        .mount(&server)
        .await;
    let mut cfg = test_config();
    cfg.cache.enabled = true;
    let (engine, _home) = engine_with(cfg).await;
    let url = format!("{}/news", server.uri());

    let first = engine.fetch(&url, &FetchOptions::default()).await;
    assert!(first.text.contains("old-marker."), "{:?}", first.error);
    let again = engine.fetch(&url, &FetchOptions::default()).await;
    assert!(again.cached && again.text.contains("old-marker."));

    let refresh = FetchOptions {
        refresh: true,
        ..FetchOptions::default()
    };
    let fresh = engine.fetch(&url, &refresh).await;
    assert!(!fresh.cached);
    assert!(fresh.text.contains("new-marker."), "{}", fresh.text);
    assert_eq!(hits(&server).await, 2);

    // What comes out of the cache from now on is the copy just fetched.
    let later = engine.fetch(&url, &FetchOptions::default()).await;
    assert!(later.cached);
    assert_eq!(later.content_hash, fresh.content_hash);
    assert_eq!(later.fetched_at, fresh.fetched_at);
    assert_eq!(hits(&server).await, 2);
    engine.shutdown().await;
}

#[tokio::test]
async fn cache_entries_expire() {
    let server = MockServer::start().await;
    Mock::given(path("/ttl"))
        .respond_with(html(article_html("TTL", "ttl-marker.")))
        .mount(&server)
        .await;
    let mut cfg = test_config();
    cfg.cache.enabled = true;
    let (engine, _home) = engine_with(cfg).await;
    let url = format!("{}/ttl", server.uri());
    let opts = FetchOptions {
        ttl_secs: Some(2),
        ..FetchOptions::default()
    };
    assert!(!engine.fetch(&url, &opts).await.cached);
    assert!(engine.fetch(&url, &opts).await.cached);
    tokio::time::sleep(Duration::from_millis(3100)).await;
    assert!(!engine.fetch(&url, &opts).await.cached);
    assert_eq!(hits(&server).await, 2);
    engine.shutdown().await;
}

#[tokio::test]
async fn failures_are_never_cached() {
    let server = MockServer::start().await;
    Mock::given(path("/gone"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    let mut cfg = test_config();
    cfg.cache.enabled = true;
    let (engine, _home) = engine_with(cfg).await;
    let url = format!("{}/gone", server.uri());
    for _ in 0..2 {
        let r = engine.fetch(&url, &FetchOptions::default()).await;
        assert_eq!(r.status, Status::NotFound);
        assert!(!r.cached);
    }
    assert_eq!(hits(&server).await, 2);
    engine.shutdown().await;
}

#[tokio::test]
async fn json_bodies_come_back_structured() {
    let server = MockServer::start().await;
    Mock::given(path("/api"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"name": "widget", "n": 3})),
        )
        .mount(&server)
        .await;
    let (engine, _home) = engine().await;
    let r = engine
        .fetch(&format!("{}/api", server.uri()), &no_cache())
        .await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert_eq!(r.data["content_type"], "application/json");
    assert_eq!(r.data["json"]["name"], "widget");
    assert!(r.text.contains("\"n\": 3"), "{}", r.text);
    assert!(r.markdown.starts_with("```json"));
}

#[tokio::test]
async fn binary_content_is_refused_honestly() {
    let server = MockServer::start().await;
    for (address, mime, reason) in [
        ("/a.zip", "application/zip", "application/zip"),
        (
            "/broken.pdf",
            "application/pdf",
            "the PDF could not be read",
        ),
    ] {
        Mock::given(path(address))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(b"%PDF-1.7\n\x00\x01\x02".to_vec(), mime),
            )
            .mount(&server)
            .await;
        let (engine, _home) = engine().await;
        let r = engine
            .fetch(&format!("{}{address}", server.uri()), &no_cache())
            .await;
        assert_eq!(r.status, Status::Error);
        let error = r.error.as_deref().unwrap();
        assert!(error.contains(reason), "{error}");
        assert_eq!(r.text, "");
    }
}

/// A PDF with one line of text on each page.
fn pdf(lines: &[&str]) -> Vec<u8> {
    let kids: Vec<String> = (0..lines.len())
        .map(|i| format!("{} 0 R", 4 + 2 * i))
        .collect();
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        format!(
            "<< /Type /Pages /Kids [{}] /Count {} >>",
            kids.join(" "),
            lines.len()
        ),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
    ];
    for (i, line) in lines.iter().enumerate() {
        objects.push(format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents {} 0 R \
             /Resources << /Font << /F1 3 0 R >> >> >>",
            5 + 2 * i
        ));
        let stream = format!("BT /F1 24 Tf 72 700 Td ({line}) Tj ET");
        objects.push(format!(
            "<< /Length {} >>\nstream\n{stream}\nendstream",
            stream.len()
        ));
    }
    let mut out = "%PDF-1.4\n".to_string();
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out += &format!("{} 0 obj\n{body}\nendobj\n", i + 1);
    }
    let xref = out.len();
    out += &format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
    for at in offsets {
        out += &format!("{at:010} 00000 n \n");
    }
    out += &format!(
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
        objects.len() + 1
    );
    out.into_bytes()
}

#[tokio::test]
async fn a_pdf_is_read_page_by_page() {
    let server = MockServer::start().await;
    // The second one is labelled as an anonymous download, as many are.
    for (address, mime) in [
        ("/a.pdf", "application/pdf"),
        ("/b", "application/octet-stream"),
    ] {
        Mock::given(path(address))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(pdf(&["First page words", "Second page words"]), mime),
            )
            .mount(&server)
            .await;
        let (engine, _home) = engine().await;
        let r = engine
            .fetch(&format!("{}{address}", server.uri()), &no_cache())
            .await;
        assert_eq!(r.status, Status::Ok, "{address}: {:?}", r.error);
        assert_eq!(r.data["pages"], 2);
        assert_eq!(r.text, "First page words\n\nSecond page words");
    }
}

#[tokio::test]
async fn an_empty_page_is_an_error_not_an_empty_ok() {
    let server = MockServer::start().await;
    Mock::given(path("/empty"))
        .respond_with(html(
            "<html><head><title>Blank</title></head><body></body></html>",
        ))
        .mount(&server)
        .await;
    let (engine, _home) = engine().await;
    let r = engine
        .fetch(&format!("{}/empty", server.uri()), &no_cache())
        .await;
    assert_eq!(r.status, Status::Error);
    assert!(
        r.error.as_deref().unwrap().contains("no readable text"),
        "{:?}",
        r.error
    );
    assert_eq!(r.markdown, "");
    assert_eq!(r.content_hash, None);
}

#[tokio::test]
async fn charsets_are_decoded() {
    let server = MockServer::start().await;
    // "Crème brûlée" in ISO-8859-1
    let mut body = b"<html><head><title>Dessert</title></head><body><p>Cr".to_vec();
    body.push(0xe8);
    body.extend_from_slice(b"me br");
    body.push(0xfb);
    body.extend_from_slice(b"l");
    body.push(0xe9);
    body.extend_from_slice(b"e is a dessert.</p></body></html>");
    Mock::given(path("/latin1"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(body, "text/html; charset=ISO-8859-1"),
        )
        .mount(&server)
        .await;
    let (engine, _home) = engine().await;
    let r = engine
        .fetch(&format!("{}/latin1", server.uri()), &no_cache())
        .await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert!(r.text.contains("Crème brûlée"), "{}", r.text);
}

#[tokio::test]
async fn css_selectors_are_applied() {
    let server = MockServer::start().await;
    let page = r#"<html><head><title>Shop</title></head><body><h1>Shop</h1>
        <div class="item"><a href="/p/1">Widget</a><span class="price">$4.50</span></div>
        <div class="item"><a href="/p/2">Gadget</a><span class="price">$12.00</span></div>
        </body></html>"#;
    Mock::given(path("/shop"))
        .respond_with(html(page))
        .mount(&server)
        .await;
    let (engine, _home) = engine().await;
    let opts = FetchOptions {
        selectors: vec![
            SelectorSpec::text(".price"),
            SelectorSpec::attr(".item a", "href"),
        ],
        use_cache: false,
        ..FetchOptions::default()
    };
    let r = engine.fetch(&format!("{}/shop", server.uri()), &opts).await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    let sel = r.data["selections"].as_array().unwrap();
    assert_eq!(sel[0]["matches"], serde_json::json!(["$4.50", "$12.00"]));
    assert_eq!(
        sel[1]["matches"],
        serde_json::json!([
            format!("{}/p/1", server.uri()),
            format!("{}/p/2", server.uri())
        ])
    );
}

#[tokio::test]
async fn an_invalid_selector_fails_before_any_request() {
    let server = MockServer::start().await;
    let (engine, _home) = engine().await;
    let opts = FetchOptions {
        selectors: vec![SelectorSpec::text("div[")],
        use_cache: false,
        ..FetchOptions::default()
    };
    let r = engine.fetch(&server.uri(), &opts).await;
    assert_eq!(r.status, Status::Error);
    assert!(
        r.error.as_deref().unwrap().contains("selector"),
        "{:?}",
        r.error
    );
    assert_eq!(hits(&server).await, 0);
}

#[tokio::test]
async fn include_html_returns_the_raw_markup() {
    let server = MockServer::start().await;
    Mock::given(path("/raw"))
        .respond_with(html(article_html("Raw", "raw-marker.")))
        .mount(&server)
        .await;
    let (engine, _home) = engine().await;
    let opts = FetchOptions {
        include_html: true,
        use_cache: false,
        ..FetchOptions::default()
    };
    let r = engine.fetch(&format!("{}/raw", server.uri()), &opts).await;
    assert!(r.html.as_deref().unwrap().contains("<article>"));
}

#[tokio::test]
async fn timeouts_are_reported_as_timeout() {
    let server = MockServer::start().await;
    Mock::given(path("/slow"))
        .respond_with(html("<p>late</p>").set_delay(Duration::from_secs(5)))
        .mount(&server)
        .await;
    let mut cfg = test_config();
    cfg.timeout_secs = 1;
    cfg.retries = 0;
    let (engine, _home) = engine_with(cfg).await;
    let r = engine
        .fetch(&format!("{}/slow", server.uri()), &no_cache())
        .await;
    assert_eq!(r.status, Status::Timeout, "{:?}", r.error);
}

#[tokio::test]
async fn connection_failures_are_errors() {
    // Bind then drop a listener to get a port with nothing behind it.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let mut cfg = test_config();
    cfg.retries = 0;
    let (engine, _home) = engine_with(cfg).await;
    let r = engine
        .fetch(&format!("http://127.0.0.1:{port}/"), &no_cache())
        .await;
    assert_eq!(r.status, Status::Error);
    assert!(r.error.is_some());
    assert_eq!(r.http_status, None);
}

#[tokio::test]
async fn invalid_urls_are_errors() {
    let (engine, _home) = engine().await;
    for bad in [
        "",
        "ftp://example.com/x",
        "file:///c:/windows/win.ini",
        "http://",
    ] {
        let r = engine.fetch(bad, &no_cache()).await;
        assert_eq!(r.status, Status::Error, "{bad}");
        assert!(
            r.error.as_deref().unwrap().contains("invalid URL"),
            "{bad}: {:?}",
            r.error
        );
    }
}

#[tokio::test]
async fn a_js_shell_is_flagged_in_static_results() {
    let server = MockServer::start().await;
    let shell = r#"<html><head><title>App</title></head><body>
        <h1>Loading the application</h1><div id="root"></div>
        <script src="/main.js"></script></body></html>"#;
    Mock::given(path("/app"))
        .respond_with(html(shell))
        .mount(&server)
        .await;
    let (engine, _home) = engine().await;
    let opts = FetchOptions {
        mode: scrapr_core::Mode::Static,
        use_cache: false,
        ..FetchOptions::default()
    };
    let r = engine.fetch(&format!("{}/app", server.uri()), &opts).await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert!(
        r.warnings
            .iter()
            .any(|w| w.starts_with("js_shell_suspected")),
        "{:?}",
        r.warnings
    );
}

// ---- login walls (static path) -------------------------------------------

/// A site whose /private page needs the cookie `session=valid`, otherwise
/// redirects to /login.
async fn login_site() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(path("/private"))
        .and(header_regex("cookie", r"(^|;\s*)session=valid(;|$)"))
        .respond_with(html(article_html("Members Area", "MEMBERS-ONLY-CONTENT.")))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(path("/private"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("location", "/login?next=%2Fprivate"),
        )
        .mount(&server)
        .await;
    Mock::given(path("/login"))
        .respond_with(html(
            r#"<html><head><title>Sign in</title></head><body><h1>Sign in</h1>
               <form method="post" action="/login"><input name="user">
               <input type="password" name="pw"><button>Log in</button></form></body></html>"#,
        ))
        .mount(&server)
        .await;
    server
}

fn static_only() -> FetchOptions {
    FetchOptions {
        mode: scrapr_core::Mode::Static,
        use_cache: false,
        ..FetchOptions::default()
    }
}

#[tokio::test]
async fn a_login_wall_without_a_session_is_login_required() {
    let server = login_site().await;
    let (engine, _home) = engine().await;
    let r = engine
        .fetch(&format!("{}/private", server.uri()), &static_only())
        .await;
    assert_eq!(r.status, Status::LoginRequired, "{:?}", r.error);
    assert!(
        r.error.as_deref().unwrap().contains("login"),
        "{:?}",
        r.error
    );
    assert_eq!(r.text, "", "the login form is not content");
    assert!(!r.text.contains("MEMBERS-ONLY-CONTENT"));
    assert!(r.final_url.contains("/login"));
}

#[tokio::test]
async fn an_imported_cookie_file_gets_past_the_login_wall() {
    let server = login_site().await;
    let dir = tempfile::tempdir().unwrap();
    for (name, content) in [
        (
            "cookies.txt",
            "# Netscape HTTP Cookie File\n127.0.0.1\tFALSE\t/\tFALSE\t4102444800\tsession\tvalid\n"
                .to_string(),
        ),
        (
            "cookies.json",
            r#"[{"domain": "127.0.0.1", "hostOnly": true, "name": "session", "value": "valid",
                 "path": "/", "secure": false, "httpOnly": true, "expirationDate": 4102444800}]"#
                .to_string(),
        ),
    ] {
        let file = dir.path().join(name);
        std::fs::write(&file, content).unwrap();
        let mut cfg = test_config();
        cfg.cookie_file = Some(file);
        let (engine, _home) = engine_with(cfg).await;
        let r = engine
            .fetch(&format!("{}/private", server.uri()), &static_only())
            .await;
        assert_eq!(r.status, Status::Ok, "{name}: {:?}", r.error);
        assert!(
            r.text.contains("MEMBERS-ONLY-CONTENT."),
            "{name}: {}",
            r.text
        );
        assert_eq!(r.final_url, format!("{}/private", server.uri()));
    }
}

#[tokio::test]
async fn a_wrong_or_expired_cookie_is_still_login_required() {
    let server = login_site().await;
    let dir = tempfile::tempdir().unwrap();
    for content in [
        "127.0.0.1\tFALSE\t/\tFALSE\t4102444800\tsession\twrong\n",
        // expired in 2001
        "127.0.0.1\tFALSE\t/\tFALSE\t1000000000\tsession\tvalid\n",
    ] {
        let file = dir.path().join("cookies.txt");
        std::fs::write(&file, content).unwrap();
        let mut cfg = test_config();
        cfg.cookie_file = Some(file);
        let (engine, _home) = engine_with(cfg).await;
        let r = engine
            .fetch(&format!("{}/private", server.uri()), &static_only())
            .await;
        assert_eq!(r.status, Status::LoginRequired, "{:?}", r.error);
    }
}

#[tokio::test]
async fn http_401_is_login_required() {
    let server = MockServer::start().await;
    Mock::given(path("/api/me"))
        .respond_with(
            ResponseTemplate::new(401).set_body_json(serde_json::json!({"error": "auth"})),
        )
        .mount(&server)
        .await;
    let (engine, _home) = engine().await;
    let r = engine
        .fetch(&format!("{}/api/me", server.uri()), &static_only())
        .await;
    assert_eq!(r.status, Status::LoginRequired);
    assert_eq!(r.http_status, Some(401));
}

#[tokio::test]
async fn a_malformed_cookie_file_fails_setup_without_leaking_it() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("cookies.txt");
    std::fs::write(&file, "example.com\tTRUE\tsupersecretvalue\n").unwrap();
    let mut cfg = test_config();
    cfg.cookie_file = Some(file);
    let home = tempfile::tempdir().unwrap();
    let err = scrapr_core::Scrapr::new(cfg, scrapr_core::Paths::with_home(home.path()))
        .await
        .unwrap_err();
    assert!(!err.to_string().contains("supersecretvalue"), "{err}");
    assert!(err.to_string().contains("cookie"), "{err}");
}
