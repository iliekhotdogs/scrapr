//! Browser fetch pipeline: a real Chrome against a local mock server.
//!
//! These tests need Chrome (or Edge). When none is installed they are
//! skipped with a notice; set SCRAPR_REQUIRE_BROWSER=1 to make a missing
//! browser a failure instead.

mod common;

use common::{article_html, browser_slot, test_config};
use scrapr_core::{Config, FetchOptions, Method, Mode, Paths, Scrapr, Status, ViewedAs, profile};
use std::time::Duration;
use tempfile::TempDir;
use wiremock::matchers::{header_regex, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn html(body: impl Into<String>) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.into(), "text/html; charset=utf-8")
}

fn opts(mode: Mode) -> FetchOptions {
    FetchOptions {
        mode,
        use_cache: false,
        ..FetchOptions::default()
    }
}

async fn engine_at(home: &TempDir, config: Config) -> Scrapr {
    Scrapr::new(config, Paths::with_home(home.path()))
        .await
        .expect("engine")
}

/// A page that is empty until its script runs.
const SHELL: &str = r#"<!DOCTYPE html><html><head><title>App</title></head>
<body><div id="root"></div><script src="/app.js"></script></body></html>"#;

const APP_JS: &str = r#"document.getElementById('root').innerHTML =
  '<h1>Rendered Title</h1><p>JS-RENDERED-MARKER. This paragraph only exists after the script ran. '
  + 'It is long enough to count as real content for the extraction pass, which wants prose.</p>'
  + '<p>A second paragraph keeps the article detector happy and adds a <a href="/next">link</a>.</p>';"#;

async fn js_site() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(path("/app"))
        .respond_with(html(SHELL))
        .mount(&server)
        .await;
    Mock::given(path("/app.js"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(APP_JS, "application/javascript"))
        .mount(&server)
        .await;
    Mock::given(path("/article"))
        .respond_with(html(article_html("Plain Page", "STATIC-MARKER.")))
        .mount(&server)
        .await;
    server
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn browser_mode_renders_javascript() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let server = js_site().await;
    let home = tempfile::tempdir().unwrap();
    let engine = engine_at(&home, test_config()).await;
    let url = format!("{}/app", server.uri());

    let st = engine.fetch(&url, &opts(Mode::Static)).await;
    assert!(!st.text.contains("JS-RENDERED-MARKER"), "{}", st.text);

    let br = engine.fetch(&url, &opts(Mode::Browser)).await;
    assert_eq!(br.status, Status::Ok, "{:?}", br.error);
    assert_eq!(br.method, Method::Browser);
    assert_eq!(br.http_status, Some(200));
    assert_eq!(br.final_url, url);
    assert!(br.text.contains("JS-RENDERED-MARKER."), "{}", br.text);
    assert!(br.links.iter().any(|l| l.url.ends_with("/next")));
    assert!(br.content_hash.is_some());

    // Honest by default: the site sees a headless, automated Chrome.
    let requests = server.received_requests().await.unwrap();
    let browser_ua = requests
        .iter()
        .filter(|r| r.url.path() == "/app.js")
        .filter_map(|r| r.headers.get("user-agent"))
        .filter_map(|v| v.to_str().ok())
        .next()
        .expect("the browser requested the script")
        .to_string();
    assert!(browser_ua.contains("HeadlessChrome"), "{browser_ua}");

    engine.shutdown().await;
    // The throwaway profile is gone once the engine shuts down.
    let leftovers: Vec<_> = std::fs::read_dir(home.path().join("tmp"))
        .map(|d| d.flatten().map(|e| e.file_name()).collect())
        .unwrap_or_default();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_mode_switches_to_the_browser_for_a_js_shell() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let server = js_site().await;
    let home = tempfile::tempdir().unwrap();
    let engine = engine_at(&home, test_config()).await;

    let shell = engine
        .fetch(&format!("{}/app", server.uri()), &opts(Mode::Auto))
        .await;
    assert_eq!(shell.status, Status::Ok, "{:?}", shell.error);
    assert_eq!(shell.method, Method::Browser);
    assert!(shell.text.contains("JS-RENDERED-MARKER."), "{}", shell.text);
    assert!(
        shell
            .warnings
            .iter()
            .any(|w| w.starts_with("auto_browser:")),
        "{:?}",
        shell.warnings
    );

    // A page that is fine without JavaScript never starts the browser.
    let plain = engine
        .fetch(&format!("{}/article", server.uri()), &opts(Mode::Auto))
        .await;
    assert_eq!(plain.status, Status::Ok);
    assert_eq!(plain.method, Method::Static);
    assert!(plain.warnings.is_empty(), "{:?}", plain.warnings);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_browser_reports_http_errors_honestly() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let server = MockServer::start().await;
    Mock::given(path("/missing"))
        .respond_with(ResponseTemplate::new(404).set_body_raw(
            "<html><body><h1>Nothing here</h1></body></html>",
            "text/html",
        ))
        .mount(&server)
        .await;
    Mock::given(path("/api"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"answer": 42})))
        .mount(&server)
        .await;
    let home = tempfile::tempdir().unwrap();
    let engine = engine_at(&home, test_config()).await;

    let r = engine
        .fetch(&format!("{}/missing", server.uri()), &opts(Mode::Browser))
        .await;
    assert_eq!(r.status, Status::NotFound, "{:?}", r.error);
    assert_eq!(r.http_status, Some(404));
    assert_eq!(r.text, "");

    // A JSON document comes back as data, not as the browser's viewer page.
    let r = engine
        .fetch(&format!("{}/api", server.uri()), &opts(Mode::Browser))
        .await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert_eq!(r.method, Method::Browser);
    assert_eq!(r.data["json"]["answer"], 42);

    // Nothing listening: an error, not a hang and not an empty ok.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let r = engine
        .fetch(&format!("http://127.0.0.1:{port}/"), &opts(Mode::Browser))
        .await;
    assert_eq!(r.status, Status::Error);
    assert!(r.error.is_some());
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_browser_waits_for_late_content() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let server = MockServer::start().await;
    // Content arrives from a slow API call after the page has loaded.
    Mock::given(path("/spa"))
        .respond_with(html(
            r#"<html><head><title>SPA</title></head><body><div id="root">Loading</div><script>
            fetch('/api/data').then(r => r.json()).then(d => {
              document.getElementById('root').innerHTML = '<p>' + d.text + '</p>';
            });</script></body></html>"#,
        ))
        .mount(&server)
        .await;
    Mock::given(path("/api/data"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(
                    serde_json::json!({"text": "LATE-API-MARKER arrived after a slow request."}),
                )
                .set_delay(Duration::from_millis(1200)),
        )
        .mount(&server)
        .await;
    // Content is added by a timer, with no network activity to watch.
    Mock::given(path("/timer"))
        .respond_with(html(
            r#"<html><head><title>Timer</title></head><body><p>Some initial text.</p><script>
            setTimeout(() => { const d = document.createElement('div'); d.id = 'late';
              d.textContent = 'TIMER-MARKER appeared later.'; document.body.appendChild(d); }, 1500);
            </script></body></html>"#,
        ))
        .mount(&server)
        .await;
    let home = tempfile::tempdir().unwrap();
    let engine = engine_at(&home, test_config()).await;

    let r = engine
        .fetch(&format!("{}/spa", server.uri()), &opts(Mode::Browser))
        .await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert!(r.text.contains("LATE-API-MARKER"), "{}", r.text);

    let r = engine
        .fetch(
            &format!("{}/timer", server.uri()),
            &FetchOptions {
                wait_for: Some("#late".into()),
                ..opts(Mode::Browser)
            },
        )
        .await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert!(r.text.contains("TIMER-MARKER"), "{}", r.text);

    // Without being told what to wait for, a page with next to no text gets
    // the full waiting time.
    let mut cfg = test_config();
    cfg.browser.settle_ms = 4000;
    engine.shutdown().await;
    let engine = engine_at(&home, cfg).await;
    let r = engine
        .fetch(&format!("{}/timer", server.uri()), &opts(Mode::Auto))
        .await;
    assert_eq!(r.method, Method::Browser);
    assert!(r.text.contains("TIMER-MARKER"), "{}", r.text);
    engine.shutdown().await;
}

// ---- login walls ----------------------------------------------------------

/// A site with a login wall: /private needs the cookie `session=valid` and
/// otherwise redirects to /login. Visiting /session/start plays the part of
/// a successful login: the server sets the session cookie.
async fn login_site() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(path("/private"))
        .and(header_regex("cookie", r"(^|;\s*)session=valid(;|$)"))
        .respond_with(html(article_html("Members Area", "MEMBERS-ONLY-CONTENT.")))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(path("/private"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/login"))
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
    Mock::given(path("/session/start"))
        .respond_with(
            html(article_html("Welcome back", "You are now signed in.")).insert_header(
                "set-cookie",
                "session=valid; Max-Age=86400; Path=/; HttpOnly",
            ),
        )
        .mount(&server)
        .await;
    server
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn login_wall_without_a_session_is_login_required_in_the_browser() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let server = login_site().await;
    let home = tempfile::tempdir().unwrap();
    let engine = engine_at(&home, test_config()).await;
    for mode in [Mode::Browser, Mode::Auto] {
        let r = engine
            .fetch(&format!("{}/private", server.uri()), &opts(mode))
            .await;
        assert_eq!(r.status, Status::LoginRequired, "{mode:?}: {:?}", r.error);
        assert_eq!(r.text, "", "{mode:?}: the login form is not content");
        assert!(r.final_url.ends_with("/login"), "{mode:?}: {}", r.final_url);
    }
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cookie_file_gets_the_browser_past_the_login_wall() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let server = login_site().await;
    let home = tempfile::tempdir().unwrap();
    let cookies = home.path().join("cookies.txt");
    std::fs::write(
        &cookies,
        "# Netscape HTTP Cookie File\n127.0.0.1\tFALSE\t/\tFALSE\t4102444800\tsession\tvalid\n",
    )
    .unwrap();
    let mut cfg = test_config();
    cfg.cookie_file = Some(cookies);
    let engine = engine_at(&home, cfg).await;
    let r = engine
        .fetch(&format!("{}/private", server.uri()), &opts(Mode::Browser))
        .await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert_eq!(r.method, Method::Browser);
    assert!(r.text.contains("MEMBERS-ONLY-CONTENT."), "{}", r.text);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_browser_profile_keeps_the_session_between_runs() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let server = login_site().await;
    let home = tempfile::tempdir().unwrap();
    let paths = Paths::with_home(home.path());
    let private = format!("{}/private", server.uri());

    // Before any login: the wall.
    let engine = engine_at(&home, test_config()).await;
    let r = engine.fetch(&private, &opts(Mode::Browser)).await;
    assert_eq!(r.status, Status::LoginRequired, "{:?}", r.error);
    engine.shutdown().await;

    // "Log in": register the site for the saved profile (what `scrapr login`
    // does) and let the server set its session cookie in that profile.
    std::fs::create_dir_all(paths.profile_dir("default").unwrap()).unwrap();
    profile::add_sites(&paths.profile_sites("default").unwrap(), ["127.0.0.1"]).unwrap();
    let engine = engine_at(&home, test_config()).await;
    assert!(engine.has_saved_session("127.0.0.1"));
    let r = engine
        .fetch(
            &format!("{}/session/start", server.uri()),
            &opts(Mode::Browser),
        )
        .await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    engine.shutdown().await; // the browser exits; the cookie is on disk

    // A new engine, a new Chrome process: the session is still there.
    let engine = engine_at(&home, test_config()).await;
    let r = engine.fetch(&private, &opts(Mode::Browser)).await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert_eq!(r.method, Method::Browser);
    assert!(r.text.contains("MEMBERS-ONLY-CONTENT."), "{}", r.text);

    // Auto mode gets there too: static hits the wall, sees that a session is
    // saved for this site, and retries in the browser.
    let r = engine.fetch(&private, &opts(Mode::Auto)).await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert_eq!(r.method, Method::Browser);
    assert!(
        r.warnings.iter().any(|w| w.contains("login wall")),
        "{:?}",
        r.warnings
    );
    engine.shutdown().await;

    // The session lives in that profile only: another profile is logged out.
    let mut other = test_config();
    other.browser.profile = "other".into();
    let engine = engine_at(&home, other).await;
    let r = engine.fetch(&private, &opts(Mode::Browser)).await;
    assert_eq!(r.status, Status::LoginRequired, "{:?}", r.error);
    engine.shutdown().await;
}

/// A site that shows visitors a teaser, without any login wall.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_login_first_site_is_read_with_the_saved_login_from_the_start() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let server = login_site().await;
    Mock::given(path("/feed"))
        .and(header_regex("cookie", r"(^|;\s*)session=valid(;|$)"))
        .respond_with(html(article_html("Feed", "THE-WHOLE-FEED.")))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(path("/feed"))
        .respond_with(html(article_html("Feed", "ONLY-A-TEASER.")))
        .mount(&server)
        .await;
    // This one turns the browser away once it is logged in.
    Mock::given(path("/refused"))
        .and(header_regex("cookie", r"(^|;\s*)session=valid(;|$)"))
        .respond_with(ResponseTemplate::new(403))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(path("/refused"))
        .respond_with(html(article_html("Open", "WHAT-VISITORS-SEE.")))
        .mount(&server)
        .await;

    let home = tempfile::tempdir().unwrap();
    let paths = Paths::with_home(home.path());
    let url = |p: &str| format!("{}{p}", server.uri());
    let mut cfg = test_config();
    cfg.browser.login_first = vec!["127.0.0.1".into()];

    // Listed, but not logged in: nothing changes.
    let engine = engine_at(&home, cfg.clone()).await;
    let r = engine.fetch(&url("/feed"), &opts(Mode::Auto)).await;
    assert_eq!(r.method, Method::Static);
    assert!(r.text.contains("ONLY-A-TEASER."), "{}", r.text);
    assert_eq!(r.viewed_as, ViewedAs::Visitor);
    engine.shutdown().await;

    std::fs::create_dir_all(paths.profile_dir("default").unwrap()).unwrap();
    profile::add_sites(&paths.profile_sites("default").unwrap(), ["127.0.0.1"]).unwrap();
    let engine = engine_at(&home, cfg).await;
    engine
        .fetch(&url("/session/start"), &opts(Mode::Browser))
        .await;

    let r = engine.fetch(&url("/feed"), &opts(Mode::Auto)).await;
    assert_eq!(r.method, Method::Browser);
    assert!(r.text.contains("THE-WHOLE-FEED."), "{}", r.text);
    // The page itself shows nothing either way, and scrapr does not guess.
    assert_eq!(r.viewed_as, ViewedAs::Unknown);

    // A page that says so is believed.
    for (address, control, expected) in [
        ("/member", "<a href='/bye'>Log out</a>", ViewedAs::LoggedIn),
        ("/teaser", "<button>Log in</button>", ViewedAs::Visitor),
    ] {
        let body =
            article_html("Page", "Some words.").replace("</body>", &format!("{control}</body>"));
        Mock::given(path(address))
            .respond_with(html(body))
            .mount(&server)
            .await;
        let r = engine.fetch(&url(address), &opts(Mode::Auto)).await;
        assert_eq!(r.status, Status::Ok, "{address}: {:?}", r.error);
        assert_eq!(r.viewed_as, expected, "{address}");
        assert_eq!(
            r.warnings
                .iter()
                .any(|w| w.starts_with("saved_login_unused:")),
            expected == ViewedAs::Visitor,
            "{address}: {:?}",
            r.warnings
        );
    }

    let r = engine.fetch(&url("/refused"), &opts(Mode::Auto)).await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert!(r.text.contains("WHAT-VISITORS-SEE."), "{}", r.text);
    assert_eq!(r.viewed_as, ViewedAs::Visitor);
    assert!(
        r.warnings
            .iter()
            .any(|w| w.starts_with("saved_login_failed: blocked")),
        "{:?}",
        r.warnings
    );
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_saved_profile_is_not_used_for_other_sites() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let server = login_site().await;
    let home = tempfile::tempdir().unwrap();
    let paths = Paths::with_home(home.path());
    std::fs::create_dir_all(paths.profile_dir("default").unwrap()).unwrap();
    // The profile is registered for some other site only.
    profile::add_sites(&paths.profile_sites("default").unwrap(), ["example.com"]).unwrap();
    let engine = engine_at(&home, test_config()).await;
    assert!(!engine.has_saved_session("127.0.0.1"));
    let r = engine
        .fetch(
            &format!("{}/session/start", server.uri()),
            &opts(Mode::Browser),
        )
        .await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    engine.shutdown().await;
    // The cookie went into a throwaway profile and is gone.
    let engine = engine_at(&home, test_config()).await;
    let r = engine
        .fetch(&format!("{}/private", server.uri()), &opts(Mode::Browser))
        .await;
    assert_eq!(r.status, Status::LoginRequired, "{:?}", r.error);
    engine.shutdown().await;
}

// ---- SSRF guard inside the browser ----------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pages_cannot_use_the_browser_to_reach_local_addresses() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let server = MockServer::start().await;
    let port = server.address().port();
    // The test server itself is reachable as 127.0.0.1:<port> (explicitly
    // allowed); "localhost" stands in for any other private address.
    Mock::given(path("/page"))
        .respond_with(html(format!(
            r#"<html><head><title>Sneaky</title></head><body>
            <h1>A page with ideas</h1><p>PUBLIC-PAGE-MARKER. Enough ordinary text to read here.</p>
            <img src="http://localhost:{port}/internal.png">
            <script>fetch('http://localhost:{port}/internal-api').catch(() => {{}});</script>
            </body></html>"#
        )))
        .mount(&server)
        .await;
    Mock::given(path("/bounce"))
        .respond_with(html(format!(
            r#"<html><body><p>Redirecting</p><script>
            location.href = 'http://localhost:{port}/secret';</script></body></html>"#
        )))
        .mount(&server)
        .await;
    Mock::given(path("/redirect"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("location", format!("http://localhost:{port}/secret")),
        )
        .mount(&server)
        .await;
    for p in ["/internal.png", "/internal-api", "/secret"] {
        Mock::given(path(p))
            .respond_with(html("<p>INTERNAL-SECRET</p>"))
            .mount(&server)
            .await;
    }
    let mut cfg = test_config();
    cfg.allow_private = false;
    cfg.allow_hosts = vec![format!("127.0.0.1:{port}")];
    let home = tempfile::tempdir().unwrap();
    let engine = engine_at(&home, cfg).await;

    // Sub-requests to a private address are dropped; the page itself is fine.
    let r = engine
        .fetch(&format!("{}/page", server.uri()), &opts(Mode::Browser))
        .await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert!(r.text.contains("PUBLIC-PAGE-MARKER."));
    assert!(
        r.warnings.iter().any(|w| w.starts_with("ssrf_guard:")),
        "{:?}",
        r.warnings
    );

    // A script that sends the tab to a private address is stopped.
    let r = engine
        .fetch(&format!("{}/bounce", server.uri()), &opts(Mode::Browser))
        .await;
    assert_eq!(r.status, Status::Error, "{:?}", r.error);
    assert!(
        r.error.as_deref().unwrap().contains("SSRF guard"),
        "{:?}",
        r.error
    );
    assert!(!r.text.contains("INTERNAL-SECRET"));

    // So is a server redirect.
    let r = engine
        .fetch(&format!("{}/redirect", server.uri()), &opts(Mode::Browser))
        .await;
    assert_eq!(r.status, Status::Error, "{:?}", r.error);
    assert!(
        r.error.as_deref().unwrap().contains("SSRF guard"),
        "{:?}",
        r.error
    );

    // And a private start URL never opens a tab.
    let r = engine
        .fetch(
            &format!("http://localhost:{port}/secret"),
            &opts(Mode::Browser),
        )
        .await;
    assert_eq!(r.status, Status::Error);
    assert!(
        r.error.as_deref().unwrap().contains("SSRF guard"),
        "{:?}",
        r.error
    );
    engine.shutdown().await;

    let reached: Vec<String> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| r.url.path().to_string())
        .filter(|p| p.starts_with("/internal") || p == "/secret")
        .collect();
    assert!(
        reached.is_empty(),
        "private requests got through: {reached:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_browser_is_reported_not_hidden() {
    // No Chrome needed: this is about what happens without one.
    let server = js_site().await;
    let home = tempfile::tempdir().unwrap();
    let mut cfg = test_config();
    cfg.browser.chrome_path = Some(home.path().join("no-such-chrome.exe"));
    let engine = engine_at(&home, cfg).await;
    let url = format!("{}/app", server.uri());

    let forced = engine.fetch(&url, &opts(Mode::Browser)).await;
    assert_eq!(forced.status, Status::Error);
    assert!(
        forced
            .error
            .as_deref()
            .unwrap()
            .contains("Chrome was not found"),
        "{:?}",
        forced.error
    );

    // Auto mode falls back to what plain HTTP got and says why.
    let auto = engine.fetch(&url, &opts(Mode::Auto)).await;
    assert_eq!(auto.method, Method::Static);
    assert!(
        auto.warnings
            .iter()
            .any(|w| w.starts_with("browser_fallback_failed") && w.contains("Chrome was not found"))
            || auto
                .error
                .as_deref()
                .is_some_and(|e| e.contains("JavaScript")),
        "{:?} / {:?}",
        auto.warnings,
        auto.error
    );
    engine.shutdown().await;
}
