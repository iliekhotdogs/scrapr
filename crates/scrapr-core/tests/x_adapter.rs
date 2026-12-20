//! The X adapter end to end: a real Chrome against a local server that
//! plays x.com and X's embed service (`x.base_url` and `x.embed_url` point
//! the adapter at it).
//!
//! What is served are the synthetic fixtures under `tests/fixtures/x`.
//! Nothing here talks to x.com. Most of these tests need Chrome (or Edge);
//! without one they are skipped with a notice, see `common::browser_slot`.
//! The tests of the embed service alone need no browser.

mod common;

use common::{browser_slot, fixture, test_config};
use scrapr_core::{
    AdapterKind, Config, FetchOptions, LoginState, Method, Mode, Paths, Scrapr, Status, profile,
    resolve_site,
};
use tempfile::TempDir;
use wiremock::matchers::{header_regex, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// The post the fixtures are about.
const POST_PATH: &str = "/ada_example/status/1867998500877242593";
const POST_URL: &str = "https://x.com/ada_example/status/1867998500877242593";
/// Other posts, for pages that are not the fixture.
const OTHER_URL: &str = "https://x.com/ada_example/status/1868000000000000001";
const OTHER_PATH: &str = "/ada_example/status/1868000000000000001";
const THIRD_URL: &str = "https://x.com/ada_example/status/1868000000000000002";
const FOURTH_URL: &str = "https://x.com/ada_example/status/1868000000000000003";
/// Where the local server plays X's embed service.
const EMBED_PATH: &str = "/oembed";

/// The request carries x.com's session cookie.
const HAS_SESSION: &str = r"(^|;\s*)auth_token=valid(;|$)";

fn html(body: impl Into<String>) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.into(), "text/html; charset=utf-8")
}

/// The default: the page first, the embed service when the page fails.
fn opts() -> FetchOptions {
    FetchOptions {
        use_cache: false,
        ..FetchOptions::default()
    }
}

/// `--browser`: the page and nothing else.
fn page_only() -> FetchOptions {
    FetchOptions {
        mode: Mode::Browser,
        ..opts()
    }
}

/// `--static`: the embed service and nothing else.
fn embed_only() -> FetchOptions {
    FetchOptions {
        mode: Mode::Static,
        ..opts()
    }
}

/// A config whose X adapter opens its pages on `server` and asks `server`
/// for embeds, so that no test reaches the real services.
fn config_for(server: &MockServer) -> Config {
    let mut cfg = test_config();
    cfg.x.base_url = server.uri();
    cfg.x.embed_url = format!("{}{EMBED_PATH}", server.uri());
    cfg
}

async fn engine_at(home: &TempDir, config: Config) -> Scrapr {
    Scrapr::new(config, Paths::with_home(home.path()))
        .await
        .expect("engine")
}

/// Let the embed service know the fixture post.
async fn mount_embed(server: &MockServer) {
    Mock::given(path(EMBED_PATH))
        .and(query_param("url", POST_URL))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(fixture("x/embed.json"), "application/json; charset=utf-8"),
        )
        .mount(server)
        .await;
}

/// How many requests `server` got for `wanted_path`.
async fn asked(server: &MockServer, wanted_path: &str) -> usize {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == wanted_path)
        .count()
}

fn has_warning(r: &scrapr_core::FetchResult, code: &str) -> bool {
    r.warnings.iter().any(|w| w.starts_with(code))
}

/// The fixture as a visitor gets it.
fn visitor_page() -> String {
    fixture("x/post_2026.html")
}

/// The fixture as a logged-in account gets it: no offers to log in.
fn member_page() -> String {
    let page = visitor_page();
    let without = |page: &str, open: &str, close: &str| -> String {
        let start = page.find(open).expect("opening tag");
        let end = start + page[start..].find(close).expect("closing tag") + close.len();
        format!("{}{}", &page[..start], &page[end..])
    };
    let page = without(&page, "<header>", "</header>");
    let page = without(&page, "<aside>", "</aside>");
    assert!(!page.contains("mode=login"), "a login link is left");
    page
}

/// What x.com's login page boils down to.
const LOGIN_PAGE: &str = r#"<!DOCTYPE html><html><head><title>Log in to X / X</title></head>
<body><div id="root"><main><h1>Sign in to X</h1>
<input autocomplete="username" name="text" type="text">
<button type="button">Next</button></main></div></body></html>"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_post_page_is_read_into_a_post_and_its_replies() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let server = MockServer::start().await;
    Mock::given(path(POST_PATH))
        .respond_with(html(visitor_page()))
        .mount(&server)
        .await;
    mount_embed(&server).await;
    let home = tempfile::tempdir().unwrap();
    let engine = engine_at(&home, config_for(&server)).await;

    // twitter.com addresses and tracking parameters lead to the same post.
    for url in [
        POST_URL,
        "https://twitter.com/ada_example/status/1867998500877242593?s=20",
        "https://mobile.twitter.com/ada_example/status/1867998500877242593/photo/1",
    ] {
        let r = engine.fetch(url, &opts()).await;
        assert_eq!(r.status, Status::Ok, "{url}: {:?}", r.error);
        assert_eq!(r.adapter, AdapterKind::X, "{url}");
        assert_eq!(r.method, Method::Browser, "{url}");
        assert_eq!(r.http_status, Some(200), "{url}");
        // Cited under its x.com address, wherever the page was opened.
        assert_eq!(r.final_url, POST_URL, "{url}");
        assert_eq!(
            r.title.as_deref(),
            Some(
                "Ada Example 🌊 (@ada_example) on X: \"The tide tables for the harbour are \
                 finally machine readable. Two years of asking, one afternoon of…\""
            ),
            "{url}"
        );
    }

    let r = engine.fetch(POST_URL, &opts()).await;
    assert!(
        r.text
            .contains("The tide tables for the harbour are finally machine readable."),
        "{}",
        r.text
    );
    assert!(
        r.text
            .contains("Glad it helps. The January file goes up next week."),
        "{}",
        r.text
    );
    assert!(
        r.markdown.contains("## Replies (3 of 42 shown)"),
        "{}",
        r.markdown
    );
    assert!(r.content_hash.is_some());

    let post = &r.data["post"];
    assert_eq!(r.data["kind"], "post");
    assert_eq!(r.data["source"], "page");
    assert_eq!(post["id"], "1867998500877242593");
    assert_eq!(post["author_handle"], "ada_example");
    assert_eq!(post["created_at"], "2024-12-14T18:22:03Z");
    assert_eq!(post["metrics"]["likes"], 2875);
    assert_eq!(r.data["replies"].as_array().unwrap().len(), 3);
    assert_eq!(r.data["reply_stats"]["shown"], 3);
    assert_eq!(r.data["reply_stats"]["total"], 42);
    assert_eq!(r.data["logged_in"], false);

    let links: Vec<&str> = r.links.iter().map(|l| l.url.as_str()).collect();
    assert_eq!(links[0], POST_URL, "{links:?}");
    assert!(links.contains(&"https://t.co/Fx1eXaMp1e"), "{links:?}");
    assert!(
        links.contains(&"https://x.com/harbour_office/status/1867999918551991383"),
        "{links:?}"
    );

    // What the reader should know about how this was read.
    for expected in [
        "x_best_effort:",
        "x_logged_out:",
        "x_replies_partial: 3 of 42 replies are included",
    ] {
        assert!(has_warning(&r, expected), "{expected}: {:?}", r.warnings);
    }
    for unexpected in [
        "wait_for",
        "x_unparsed",
        "x_session_unused",
        "x_embed_only",
        "x_page_unread",
    ] {
        assert!(
            !has_warning(&r, unexpected),
            "{unexpected}: {:?}",
            r.warnings
        );
    }

    // The page was opened where the config says, at the post's own path,
    // and with the page read the embed service was left alone.
    let opened: Vec<String> = server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| r.url.path().to_string())
        .filter(|p| p.contains("/status/"))
        .collect();
    assert!(!opened.is_empty());
    assert!(opened.iter().all(|p| p == POST_PATH), "{opened:?}");
    assert_eq!(asked(&server, EMBED_PATH).await, 0);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_number_of_replies_can_be_capped() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let server = MockServer::start().await;
    Mock::given(path(POST_PATH))
        .respond_with(html(visitor_page()))
        .mount(&server)
        .await;
    let home = tempfile::tempdir().unwrap();
    let engine = engine_at(&home, config_for(&server)).await;

    for mode in [Mode::Auto, Mode::Browser] {
        let r = engine
            .fetch(
                POST_URL,
                &FetchOptions {
                    limit: Some(1),
                    mode,
                    ..opts()
                },
            )
            .await;
        assert_eq!(r.status, Status::Ok, "{mode:?}: {:?}", r.error);
        assert_eq!(r.method, Method::Browser, "{mode:?}");
        assert_eq!(r.data["replies"].as_array().unwrap().len(), 1, "{mode:?}");
        assert_eq!(r.data["reply_stats"]["shown"], 1, "{mode:?}");
        assert!(
            r.markdown.contains("## Replies (1 of 42 shown)"),
            "{mode:?}: {}",
            r.markdown
        );
        assert!(
            r.warnings
                .iter()
                .any(|w| w == "x_replies_partial: 1 of 42 replies are included"),
            "{mode:?}: {:?}",
            r.warnings
        );
        assert!(!r.text.contains("datos históricos"), "{mode:?}: {}", r.text);
    }
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_login_wall_is_login_required_unless_the_embed_service_has_the_post() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let server = MockServer::start().await;
    Mock::given(path(POST_PATH))
        .respond_with(ResponseTemplate::new(302).insert_header(
            "location",
            "/i/flow/login?redirect_after_login=%2Fada_example%2Fstatus%2F1867998500877242593",
        ))
        .mount(&server)
        .await;
    Mock::given(path("/i/flow/login"))
        .respond_with(html(LOGIN_PAGE))
        .mount(&server)
        .await;
    let home = tempfile::tempdir().unwrap();
    let engine = engine_at(&home, config_for(&server)).await;

    // The page alone: the wall, and how to get past it.
    let r = engine.fetch(POST_URL, &page_only()).await;
    assert_eq!(r.status, Status::LoginRequired, "{:?}", r.error);
    assert_eq!(r.adapter, AdapterKind::X);
    assert_eq!(r.method, Method::Browser);
    assert_eq!(r.text, "", "a login form is not content");
    assert!(r.final_url.contains("/i/flow/login"), "{}", r.final_url);
    let error = r.error.as_deref().unwrap();
    assert!(error.contains("login page"), "{error}");
    assert!(error.contains("scrapr login x"), "{error}");
    assert!(!error.contains("embed"), "{error}");
    assert_eq!(asked(&server, EMBED_PATH).await, 0, "the page was all");

    // By default the embed service is asked next. It does not know the
    // post: the wall stays the answer.
    let r = engine.fetch(POST_URL, &opts()).await;
    assert_eq!(r.status, Status::LoginRequired, "{:?}", r.error);
    assert_eq!(r.method, Method::Browser);
    assert_eq!(r.text, "");
    let error = r.error.as_deref().unwrap();
    assert!(error.contains("scrapr login x"), "{error}");
    assert!(
        error.contains("X's embed service has no such post either (HTTP 404)"),
        "{error}"
    );
    assert_eq!(asked(&server, EMBED_PATH).await, 1);

    // It does know it: the post alone, and a note on what is missing and
    // how to get it.
    mount_embed(&server).await;
    let r = engine.fetch(POST_URL, &opts()).await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert_eq!(r.adapter, AdapterKind::X);
    assert_eq!(r.method, Method::Static);
    assert_eq!(r.http_status, Some(200));
    assert_eq!(r.final_url, POST_URL);
    assert_eq!(r.data["source"], "embed");
    assert!(
        r.text
            .contains("The tide tables for the harbour are finally machine readable."),
        "{}",
        r.text
    );
    assert!(
        r.warnings.iter().any(|w| w.starts_with(
            "x_page_unread: x.com sent the browser to its login page; log in once with \
             `scrapr login x`"
        )),
        "{:?}",
        r.warnings
    );
    assert!(has_warning(&r, "x_embed_only:"), "{:?}", r.warnings);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_bare_refusal_is_blocked_and_remembered() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let server = MockServer::start().await;
    // What x.com answered the headless browser with on 2026-12-20: HTTP 403
    // and no page at all.
    Mock::given(path(POST_PATH))
        .respond_with(ResponseTemplate::new(403))
        .mount(&server)
        .await;
    Mock::given(path(OTHER_PATH))
        .respond_with(ResponseTemplate::new(429))
        .mount(&server)
        .await;
    Mock::given(path("/plain/refusal"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&server)
        .await;
    let home = tempfile::tempdir().unwrap();
    let engine = engine_at(&home, config_for(&server)).await;

    // Refused, and the embed service does not know the post either.
    let r = engine.fetch(POST_URL, &opts()).await;
    assert_eq!(r.status, Status::Blocked, "{:?}", r.error);
    assert_eq!(r.http_status, Some(403));
    assert_eq!(r.adapter, AdapterKind::X);
    assert_eq!(r.method, Method::Browser);
    assert_eq!(r.text, "");
    let error = r.error.as_deref().unwrap();
    assert!(
        error.contains("refused the headless browser (HTTP 403)"),
        "{error}"
    );
    assert!(error.contains("does not disguise"), "{error}");
    assert!(
        error.contains("embed service has no such post either"),
        "{error}"
    );
    assert_eq!(asked(&server, POST_PATH).await, 1);

    // The refusal is remembered: the page is not asked for again.
    let r = engine.fetch(POST_URL, &opts()).await;
    assert_eq!(r.status, Status::Blocked, "{:?}", r.error);
    assert_eq!(r.http_status, Some(403));
    assert!(has_warning(&r, "x_refusal_remembered:"), "{:?}", r.warnings);
    assert_eq!(asked(&server, POST_PATH).await, 1);

    // With the post known to the embed service, that is what comes back,
    // and the result says why it is not the page.
    mount_embed(&server).await;
    let r = engine.fetch(POST_URL, &opts()).await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert_eq!(r.method, Method::Static);
    assert_eq!(r.data["source"], "embed");
    assert_eq!(r.data["post"]["author_handle"], "ada_example");
    assert!(
        r.warnings
            .iter()
            .any(|w| w.starts_with("x_page_unread: x.com refused the headless browser (HTTP 403)")),
        "{:?}",
        r.warnings
    );
    assert!(has_warning(&r, "x_refusal_remembered:"), "{:?}", r.warnings);
    assert!(has_warning(&r, "x_embed_only:"), "{:?}", r.warnings);
    assert_eq!(asked(&server, POST_PATH).await, 1);

    // Asked for the page and nothing else, the page is tried again and the
    // refusal is the answer.
    let r = engine.fetch(POST_URL, &page_only()).await;
    assert_eq!(r.status, Status::Blocked, "{:?}", r.error);
    assert_eq!(r.http_status, Some(403));
    assert!(
        !r.error.as_deref().unwrap().contains("embed"),
        "{:?}",
        r.error
    );
    assert_eq!(asked(&server, POST_PATH).await, 2);

    let r = engine.fetch(OTHER_URL, &page_only()).await;
    assert_eq!(r.status, Status::Blocked, "{:?}", r.error);
    assert_eq!(r.http_status, Some(429));

    // The same answer to an ordinary browser fetch: the status is reported,
    // not Chrome's error code for "the server sent an error and no page".
    let r = engine
        .fetch(&format!("{}/plain/refusal", server.uri()), &page_only())
        .await;
    assert_eq!(r.status, Status::Blocked, "{:?}", r.error);
    assert_eq!(r.http_status, Some(403));
    assert_eq!(r.adapter, AdapterKind::Generic);
    assert!(
        !r.error.as_deref().unwrap_or("").contains("ERR_"),
        "{:?}",
        r.error
    );
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cookie_file_session_gets_the_post() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let server = MockServer::start().await;
    // The post is for logged-in accounts only; everyone else is sent to the
    // login page.
    Mock::given(path(POST_PATH))
        .and(header_regex("cookie", HAS_SESSION))
        .respond_with(html(member_page()))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(path(POST_PATH))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/i/flow/login"))
        .mount(&server)
        .await;
    Mock::given(path("/i/flow/login"))
        .respond_with(html(LOGIN_PAGE))
        .mount(&server)
        .await;
    // A page that greets even a logged-in account as a visitor.
    Mock::given(path(OTHER_PATH))
        .respond_with(html(
            visitor_page().replace("1867998500877242593", "1868000000000000001"),
        ))
        .mount(&server)
        .await;

    // Without the cookie: the wall.
    let home = tempfile::tempdir().unwrap();
    let engine = engine_at(&home, config_for(&server)).await;
    let r = engine.fetch(POST_URL, &opts()).await;
    assert_eq!(r.status, Status::LoginRequired, "{:?}", r.error);
    engine.shutdown().await;

    // With it, from a cookie file.
    let cookies = home.path().join("cookies.txt");
    std::fs::write(
        &cookies,
        "# Netscape HTTP Cookie File\n\
         127.0.0.1\tFALSE\t/\tFALSE\t4102444800\tauth_token\tvalid\n",
    )
    .unwrap();
    let mut cfg = config_for(&server);
    cfg.cookie_file = Some(cookies.clone());
    let engine = engine_at(&home, cfg).await;
    let r = engine.fetch(POST_URL, &opts()).await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert_eq!(r.adapter, AdapterKind::X);
    assert_eq!(r.method, Method::Browser);
    assert_eq!(r.data["logged_in"], true);
    assert_eq!(r.data["post"]["id"], "1867998500877242593");
    assert!(
        !has_warning(&r, "x_logged_out") && !has_warning(&r, "x_session_unused"),
        "{:?}",
        r.warnings
    );

    // A session that the page does not honour is pointed out.
    let r = engine.fetch(OTHER_URL, &opts()).await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert_eq!(r.data["logged_in"], false);
    assert!(has_warning(&r, "x_session_unused:"), "{:?}", r.warnings);
    engine.shutdown().await;

    // A cookie file whose session the site no longer accepts: the wall
    // again, and the hint names the cookie file, not `scrapr login`.
    std::fs::write(
        &cookies,
        "# Netscape HTTP Cookie File\n\
         127.0.0.1\tFALSE\t/\tFALSE\t4102444800\tauth_token\tstale\n",
    )
    .unwrap();
    let mut cfg = config_for(&server);
    cfg.cookie_file = Some(cookies);
    let engine = engine_at(&home, cfg).await;
    let r = engine.fetch(POST_URL, &opts()).await;
    assert_eq!(r.status, Status::LoginRequired, "{:?}", r.error);
    let error = r.error.as_deref().unwrap();
    assert!(error.contains("cookie file"), "{error}");
    // No cookie value ever shows up in a result.
    let whole = serde_json::to_string(&r).unwrap();
    assert!(!whole.contains("stale"), "{whole}");
    engine.shutdown().await;

    // The session went to the page and nowhere else: the embed service was
    // asked as a visitor every time.
    let requests = server.received_requests().await.unwrap();
    let to_embed: Vec<_> = requests
        .iter()
        .filter(|r| r.url.path() == EMBED_PATH)
        .collect();
    assert!(!to_embed.is_empty());
    assert!(
        to_embed.iter().all(|r| !r.headers.contains_key("cookie")),
        "a cookie was sent to the embed service"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_login_gets_the_post_and_the_login_check_sees_it() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let server = MockServer::start().await;
    Mock::given(path(POST_PATH))
        .and(header_regex("cookie", HAS_SESSION))
        .respond_with(html(member_page()))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(path(POST_PATH))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/i/flow/login"))
        .mount(&server)
        .await;
    Mock::given(path("/i/flow/login"))
        .respond_with(html(LOGIN_PAGE))
        .mount(&server)
        .await;
    // The home timeline: for logged-in accounts; others go to the login page.
    Mock::given(path("/home"))
        .and(header_regex("cookie", HAS_SESSION))
        .respond_with(html(
            "<html><head><title>Home / X</title></head><body><main><h1>Home</h1>\
             <p>Your timeline.</p></main></body></html>",
        ))
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(path("/home"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/i/flow/login"))
        .mount(&server)
        .await;
    // Stands in for logging in by hand: the server sets the session cookie.
    Mock::given(path("/session/start"))
        .respond_with(
            html(common::article_html(
                "Welcome back",
                "You are now signed in.",
            ))
            .insert_header(
                "set-cookie",
                "auth_token=valid; Max-Age=86400; Path=/; HttpOnly",
            ),
        )
        .mount(&server)
        .await;

    let home = tempfile::tempdir().unwrap();
    let paths = Paths::with_home(home.path());
    let x = resolve_site("x").unwrap();

    // Nothing saved yet.
    let engine = engine_at(&home, config_for(&server)).await;
    let check = engine.check_login(&x).await;
    assert_eq!(check.state, LoginState::LoggedOut, "{}", check.detail);
    assert!(!check.profile_exists);
    let r = engine.fetch(POST_URL, &opts()).await;
    assert_eq!(r.status, Status::LoginRequired, "{:?}", r.error);
    engine.shutdown().await;

    // The profile exists and is registered for the site (what `scrapr login
    // x` does before it opens the window), but nobody logged in.
    std::fs::create_dir_all(paths.profile_dir("default").unwrap()).unwrap();
    profile::add_sites(&paths.profile_sites("default").unwrap(), ["127.0.0.1"]).unwrap();
    let engine = engine_at(&home, config_for(&server)).await;
    let check = engine.check_login(&x).await;
    assert_eq!(check.state, LoginState::LoggedOut, "{}", check.detail);
    assert!(check.session_cookies.is_empty());
    let r = engine.fetch(POST_URL, &opts()).await;
    assert_eq!(r.status, Status::LoginRequired, "{:?}", r.error);
    assert!(
        r.error.as_deref().unwrap().contains("check-login x"),
        "{:?}",
        r.error
    );

    // "Log in".
    let r = engine
        .fetch(&format!("{}/session/start", server.uri()), &page_only())
        .await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    engine.shutdown().await;

    // A new engine and a new Chrome: the session is in the profile.
    let engine = engine_at(&home, config_for(&server)).await;
    let check = engine.check_login(&x).await;
    assert_eq!(check.state, LoginState::LoggedIn, "{}", check.detail);
    assert_eq!(check.session_cookies, ["auth_token"]);
    assert_eq!(check.detail, "x.com opened the home timeline");
    // The check reports cookie names, never values.
    let whole = serde_json::to_string(&check).unwrap();
    assert!(!whole.contains("valid"), "{whole}");

    let r = engine.fetch(POST_URL, &opts()).await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert_eq!(r.adapter, AdapterKind::X);
    assert_eq!(r.method, Method::Browser);
    assert_eq!(r.data["logged_in"], true);
    assert_eq!(r.data["replies"].as_array().unwrap().len(), 3);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_login_check_does_not_take_a_refusal_for_a_login() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let server = MockServer::start().await;
    // x.com turning the browser away at the door, whoever is logged in.
    Mock::given(path("/home"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&server)
        .await;
    Mock::given(path("/session/start"))
        .respond_with(
            html(common::article_html(
                "Welcome back",
                "You are now signed in.",
            ))
            .insert_header(
                "set-cookie",
                "auth_token=valid; Max-Age=86400; Path=/; HttpOnly",
            ),
        )
        .mount(&server)
        .await;
    let home = tempfile::tempdir().unwrap();
    let paths = Paths::with_home(home.path());
    std::fs::create_dir_all(paths.profile_dir("default").unwrap()).unwrap();
    profile::add_sites(&paths.profile_sites("default").unwrap(), ["127.0.0.1"]).unwrap();
    let x = resolve_site("x").unwrap();
    let engine = engine_at(&home, config_for(&server)).await;

    // No cookie: logged out, refusal or not.
    let check = engine.check_login(&x).await;
    assert_eq!(check.state, LoginState::LoggedOut, "{}", check.detail);
    assert!(
        check.detail.contains("no session cookie is saved"),
        "{}",
        check.detail
    );

    // With the cookie saved, a refusal still proves nothing.
    let r = engine
        .fetch(&format!("{}/session/start", server.uri()), &page_only())
        .await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    let check = engine.check_login(&x).await;
    assert_eq!(check.state, LoginState::Unknown, "{}", check.detail);
    assert_eq!(check.session_cookies, ["auth_token"]);
    assert!(
        check
            .detail
            .contains("refused the headless browser (HTTP 403)"),
        "{}",
        check.detail
    );
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pages_without_a_post_say_what_they_are() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let server = MockServer::start().await;
    // An error page in the app shell, as x.com shows for a post that is gone.
    Mock::given(path(POST_PATH))
        .respond_with(html(
            r#"<html><head><title>Page not found / X</title></head><body><div id="root"><main>
            <div data-testid="error-detail"><span>Hmm...this page doesn’t exist. Try searching
            for something else.</span><a href="/search">Search</a></div></main></div></body></html>"#,
        ))
        .mount(&server)
        .await;
    // A plain HTTP 404.
    Mock::given(path(OTHER_PATH))
        .respond_with(
            ResponseTemplate::new(404)
                .set_body_raw("<html><body><h1>Not here</h1></body></html>", "text/html"),
        )
        .mount(&server)
        .await;
    mount_embed(&server).await;
    let home = tempfile::tempdir().unwrap();
    let engine = engine_at(&home, config_for(&server)).await;

    let r = engine.fetch(POST_URL, &opts()).await;
    assert_eq!(r.status, Status::NotFound, "{:?}", r.error);
    assert_eq!(r.adapter, AdapterKind::X);
    assert_eq!(r.text, "");
    assert!(
        r.error.as_deref().unwrap().contains("does not exist"),
        "{:?}",
        r.error
    );

    let r = engine.fetch(OTHER_URL, &opts()).await;
    assert_eq!(r.status, Status::NotFound, "{:?}", r.error);
    assert_eq!(r.http_status, Some(404));
    assert_eq!(r.adapter, AdapterKind::X);

    // The page said the post is gone: the embed service was not asked to
    // say otherwise.
    assert_eq!(asked(&server, EMBED_PATH).await, 0);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_layout_the_parser_does_not_know_is_read_like_any_page() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let server = MockServer::start().await;
    // The post is there, in markup the parser has never seen: no `article`,
    // no link to the post itself.
    Mock::given(path(POST_PATH))
        .respond_with(html(
            r#"<html><head><title>Ada Example on X</title></head><body><div id="root"><main>
            <section class="post-v9"><h1>Ada Example</h1>
            <p>NEW-LAYOUT-MARKER. The tide tables for the harbour are finally machine readable,
            after two years of asking and one long afternoon of parsing the old files by hand.</p>
            <p>The notes on how the conversion was done are on the harbour office's site, and the
            January file follows next week, in the same format as the December one.</p>
            </section></main></div></body></html>"#,
        ))
        .mount(&server)
        .await;
    let home = tempfile::tempdir().unwrap();
    let mut cfg = config_for(&server);
    // The adapter waits for a post to show up; keep that short here.
    cfg.browser.nav_timeout_secs = 3;
    let engine = engine_at(&home, cfg).await;

    let r = engine.fetch(POST_URL, &opts()).await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert_eq!(r.adapter, AdapterKind::X);
    assert_eq!(r.method, Method::Browser);
    assert!(r.text.contains("NEW-LAYOUT-MARKER."), "{}", r.text);
    assert!(has_warning(&r, "x_unparsed:"), "{:?}", r.warnings);
    // Nothing structured was made up.
    assert!(r.data.get("post").is_none(), "{:?}", r.data);
    assert_eq!(asked(&server, EMBED_PATH).await, 0);
    engine.shutdown().await;
}

// ---- the embed service alone: no browser needed ---------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_browser_the_embed_service_still_gives_the_post() {
    let server = MockServer::start().await;
    mount_embed(&server).await;
    let home = tempfile::tempdir().unwrap();
    let mut cfg = config_for(&server);
    cfg.browser.chrome_path = Some(home.path().join("no-such-chrome.exe"));
    cfg.cache.enabled = true;
    let engine = engine_at(&home, cfg).await;
    let cached = FetchOptions::default();

    let r = engine.fetch(POST_URL, &cached).await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert_eq!(r.adapter, AdapterKind::X);
    assert_eq!(r.method, Method::Static);
    assert_eq!(r.http_status, Some(200));
    assert_eq!(r.final_url, POST_URL);
    assert_eq!(
        r.title.as_deref(),
        Some(
            "Ada Example 🌊 (@ada_example) on X: \"The tide tables for the harbour are finally \
             machine readable. Two years of asking, one afternoon of…\""
        )
    );
    assert!(r.content_hash.is_some());
    assert_eq!(r.data["source"], "embed");
    assert_eq!(r.data["post"]["created_at"], "2024-12-14T18:22:03Z");
    assert_eq!(r.data["replies"].as_array().unwrap().len(), 0);
    assert!(
        r.warnings
            .iter()
            .any(|w| w.starts_with("x_page_unread:") && w.contains("Chrome was not found")),
        "{:?}",
        r.warnings
    );
    assert!(has_warning(&r, "x_embed_only:"), "{:?}", r.warnings);
    assert!(!r.cached);

    // A stand-in for the page is not kept: the next fetch tries again and
    // would get the page if it could by then.
    let again = engine.fetch(POST_URL, &cached).await;
    assert_eq!(again.status, Status::Ok, "{:?}", again.error);
    assert!(!again.cached, "a stand-in came from the cache");
    assert_eq!(asked(&server, EMBED_PATH).await, 2);

    // Asked for the page and nothing else: the missing browser is the
    // answer.
    let r = engine.fetch(POST_URL, &page_only()).await;
    assert_eq!(r.status, Status::Error, "{:?}", r.error);
    assert!(
        r.error.as_deref().unwrap().contains("Chrome was not found"),
        "{:?}",
        r.error
    );
    assert_eq!(asked(&server, EMBED_PATH).await, 2);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plain_http_mode_asks_only_the_embed_service() {
    let server = MockServer::start().await;
    mount_embed(&server).await;
    // A post the service keeps to itself, and one it answers nonsense for.
    Mock::given(path(EMBED_PATH))
        .and(query_param("url", THIRD_URL))
        .respond_with(ResponseTemplate::new(403).set_body_raw(
            r#"{"errors":[{"message":"Sorry, you are not authorized to see this status."}]}"#,
            "application/json",
        ))
        .mount(&server)
        .await;
    Mock::given(path(EMBED_PATH))
        .and(query_param("url", FOURTH_URL))
        .respond_with(html("<html><body>Under maintenance</body></html>"))
        .mount(&server)
        .await;
    let home = tempfile::tempdir().unwrap();
    // The user's x.com session, which must stay out of this.
    let cookies = home.path().join("cookies.txt");
    std::fs::write(
        &cookies,
        "# Netscape HTTP Cookie File\n\
         127.0.0.1\tFALSE\t/\tFALSE\t4102444800\tauth_token\tvalid\n",
    )
    .unwrap();
    let mut cfg = config_for(&server);
    cfg.cookie_file = Some(cookies);
    cfg.cache.enabled = true;
    let engine = engine_at(&home, cfg).await;
    let cached_static = FetchOptions {
        mode: Mode::Static,
        ..FetchOptions::default()
    };

    let r = engine.fetch(POST_URL, &cached_static).await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert_eq!(r.adapter, AdapterKind::X);
    assert_eq!(r.method, Method::Static);
    assert_eq!(r.final_url, POST_URL);
    assert_eq!(r.data["source"], "embed");
    assert_eq!(r.data["post"]["author_name"], "Ada Example 🌊");
    assert_eq!(r.data["post"]["time_text"], "December 14, 2024");
    assert_eq!(
        r.markdown,
        "# Post by Ada Example 🌊 (@ada_example)\n\n2024-12-14 18:22 UTC\n\nThe tide tables \
         for the harbour are finally machine readable.\n\nTwo years of asking, one afternoon \
         of parsing. Notes: [https://t.co/Fx1eXaMp1e](https://t.co/Fx1eXaMp1e) (thanks \
         @harbour_office) #opendata [pic.twitter.com/Qz0eXaMp2f](https://t.co/Qz0eXaMp2f)"
    );
    // This is all this mode asks for: nothing is said about a page.
    assert_eq!(r.warnings.len(), 1, "{:?}", r.warnings);
    assert!(has_warning(&r, "x_embed_only:"), "{:?}", r.warnings);
    assert!(!r.cached);
    // And so it is kept like any other result.
    let again = engine.fetch(POST_URL, &cached_static).await;
    assert!(again.cached);
    assert_eq!(again.markdown, r.markdown);
    assert_eq!(asked(&server, EMBED_PATH).await, 1);

    // The service has no such post.
    let r = engine.fetch(OTHER_URL, &embed_only()).await;
    assert_eq!(r.status, Status::NotFound, "{:?}", r.error);
    assert_eq!(r.http_status, Some(404));
    assert_eq!(r.adapter, AdapterKind::X);
    assert_eq!(r.method, Method::Static);
    assert_eq!(r.text, "");

    // It has the post and does not give it out.
    let r = engine.fetch(THIRD_URL, &embed_only()).await;
    assert_eq!(r.status, Status::Blocked, "{:?}", r.error);
    assert_eq!(r.http_status, Some(403));
    assert!(
        r.error
            .as_deref()
            .unwrap()
            .contains("does not give this post out"),
        "{:?}",
        r.error
    );
    // Nothing of the refusal's wording is passed on as content.
    assert!(!serde_json::to_string(&r).unwrap().contains("authorized"));

    // An answer that is not a post is an error, not an empty ok.
    let r = engine.fetch(FOURTH_URL, &embed_only()).await;
    assert_eq!(r.status, Status::Error, "{:?}", r.error);
    assert_eq!(r.text, "");
    engine.shutdown().await;

    // How the service was asked: for the post's x.com address, as a
    // visitor, under scrapr's own name. The page itself was never opened.
    let requests = server.received_requests().await.unwrap();
    assert!(requests.iter().all(|r| r.url.path() == EMBED_PATH));
    let query: Vec<(String, String)> = requests[0]
        .url
        .query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    assert_eq!(
        query,
        [
            ("url".to_string(), POST_URL.to_string()),
            ("omit_script".to_string(), "true".to_string()),
            ("hide_thread".to_string(), "true".to_string()),
            ("lang".to_string(), "en".to_string()),
        ]
    );
    for request in &requests {
        assert!(
            !request.headers.contains_key("cookie"),
            "a cookie was sent to the embed service"
        );
        let agent = request
            .headers
            .get("user-agent")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(agent.starts_with("scrapr/"), "{agent}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_embed_service_can_be_switched_off() {
    let server = MockServer::start().await;
    mount_embed(&server).await;
    let home = tempfile::tempdir().unwrap();
    let mut cfg = config_for(&server);
    cfg.x.use_embed = false;
    cfg.browser.chrome_path = Some(home.path().join("no-such-chrome.exe"));
    let engine = engine_at(&home, cfg).await;

    // The page is all there is, and here it cannot be read.
    for mode in [Mode::Auto, Mode::Browser, Mode::Static] {
        let r = engine
            .fetch(POST_URL, &FetchOptions { mode, ..opts() })
            .await;
        assert_eq!(r.status, Status::Error, "{mode:?}: {:?}", r.error);
        assert_eq!(r.method, Method::Browser, "{mode:?}");
        assert_eq!(r.adapter, AdapterKind::X, "{mode:?}");
        assert!(
            r.error.as_deref().unwrap().contains("Chrome was not found"),
            "{mode:?}: {:?}",
            r.error
        );
        assert_eq!(
            has_warning(&r, "mode_ignored:"),
            mode == Mode::Static,
            "{mode:?}: {:?}",
            r.warnings
        );
    }
    assert_eq!(asked(&server, EMBED_PATH).await, 0);
    engine.shutdown().await;
}
