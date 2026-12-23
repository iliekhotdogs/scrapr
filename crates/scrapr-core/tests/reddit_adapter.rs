//! The Reddit adapter end to end, against local servers that play Reddit.
//!
//! Two servers stand in for the two hosts the adapter talks to:
//! `public` for www.reddit.com (asked without any account) and `old` for
//! old.reddit.com (asked with the user's own session). The fetched URLs
//! are real Reddit addresses; the config points the adapter at the local
//! servers, so nothing here touches the network.
//!
//! The fixtures are synthetic (see `adapter_snapshots.rs`). The tests at
//! the bottom need Chrome and are skipped with a notice without it.

mod common;

use common::{article_html, browser_slot, fixture, test_config};
use scrapr_core::{
    AdapterKind, Config, FetchOptions, FetchResult, LoginState, Method, Mode, Paths, Scrapr,
    SelectorSpec, Status, profile, resolve_site,
};
use serde_json::Value;
use tempfile::TempDir;
use wiremock::matchers::{header_regex, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

const THREAD_URL: &str = "https://www.reddit.com/r/rust/comments/1abc2de/what_is_the_practical_difference_between_boxdyn/";
const THREAD_PAGE: &str =
    "/r/rust/comments/1abc2de/what_is_the_practical_difference_between_boxdyn/";
const THREAD_JSON: &str =
    "/r/rust/comments/1abc2de/what_is_the_practical_difference_between_boxdyn/.json";
const THREAD_TITLE: &str =
    "What is the practical difference between Box<dyn Trait> and impl Trait?";

/// The value of the session cookie in these tests. It must never show up
/// in a result.
const SESSION: &str = "s3cr3t-session-value";
const SESSION_COOKIE: &str = r"(^|;\s*)reddit_session=s3cr3t-session-value(;|$)";

struct Reddit {
    /// Plays www.reddit.com.
    public: MockServer,
    /// Plays old.reddit.com.
    old: MockServer,
}

impl Reddit {
    async fn start() -> Self {
        Self {
            public: MockServer::start().await,
            old: MockServer::start().await,
        }
    }

    fn config(&self) -> Config {
        let mut c = test_config();
        c.retries = 0;
        c.reddit.public_base = self.public.uri();
        c.reddit.session_base = self.old.uri();
        c
    }

    async fn engine(&self) -> (Scrapr, TempDir) {
        common::engine_with(self.config()).await
    }

    /// An engine whose cookie file holds a Reddit session.
    async fn engine_with_cookie_file(&self) -> (Scrapr, TempDir) {
        let home = tempfile::tempdir().expect("temp home");
        let cookies = home.path().join("cookies.txt");
        std::fs::write(
            &cookies,
            format!(
                "# Netscape HTTP Cookie File\n\
                 127.0.0.1\tFALSE\t/\tFALSE\t4102444800\treddit_session\t{SESSION}\n\
                 127.0.0.1\tFALSE\t/\tFALSE\t4102444800\ttheme\tdark\n"
            ),
        )
        .unwrap();
        let mut config = self.config();
        config.cookie_file = Some(cookies);
        let engine = Scrapr::new(config, Paths::with_home(home.path().join("home")))
            .await
            .expect("engine");
        (engine, home)
    }
}

fn opts() -> FetchOptions {
    FetchOptions {
        use_cache: false,
        ..FetchOptions::default()
    }
}

fn json(body: impl Into<String>) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.into(), "application/json; charset=UTF-8")
}

fn html(status: u16, body: impl Into<String>) -> ResponseTemplate {
    ResponseTemplate::new(status).set_body_raw(body.into(), "text/html; charset=utf-8")
}

/// What Reddit answers when it turns a client away at the door.
fn blocked() -> ResponseTemplate {
    html(
        403,
        "<!doctype html><html><head><title>Blocked</title></head><body>\
         <h1>whoa there, pardner!</h1><p>You've been blocked by network security.</p>\
         <p>To continue, log in to your Reddit account or use your developer token.</p>\
         </body></html>",
    )
}

/// What old.reddit.com answers to a logged-out visitor it wants to log in.
fn to_login() -> ResponseTemplate {
    ResponseTemplate::new(302).insert_header("location", "/login/?reason=lor2&dest=%2F")
}

fn login_page() -> ResponseTemplate {
    html(
        200,
        "<html><head><title>Welcome to Reddit</title></head><body><h1>Log In</h1>\
         <form method=\"post\" action=\"/login\"><input name=\"username\">\
         <input type=\"password\" name=\"password\"><button>Log In</button></form></body></html>",
    )
}

async fn serve(server: &MockServer, at: &str, response: ResponseTemplate) {
    Mock::given(method("GET"))
        .and(path(at))
        .respond_with(response)
        .mount(server)
        .await;
}

/// `old` the way old.reddit.com behaves: the JSON view of the thread for a
/// logged-in session, the login page for everybody else.
async fn old_wants_a_login(reddit: &Reddit) {
    Mock::given(method("GET"))
        .and(path(THREAD_JSON))
        .and(header_regex("cookie", SESSION_COOKIE))
        .respond_with(json(fixture("reddit/thread.json")))
        .with_priority(1)
        .mount(&reddit.old)
        .await;
    serve(&reddit.old, THREAD_JSON, to_login()).await;
    serve(&reddit.old, "/login/", login_page()).await;
}

async fn seen(server: &MockServer) -> Vec<Request> {
    server.received_requests().await.expect("request recording")
}

fn paths(requests: &[Request]) -> Vec<String> {
    requests.iter().map(|r| r.url.path().to_string()).collect()
}

fn query(request: &Request, key: &str) -> Option<String> {
    request
        .url
        .query_pairs()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
}

fn header<'a>(request: &'a Request, name: &str) -> Option<&'a str> {
    request.headers.get(name).and_then(|v| v.to_str().ok())
}

fn has_warning(r: &FetchResult, start: &str) -> bool {
    r.warnings.iter().any(|w| w.starts_with(start))
}

fn comment_depths(r: &FetchResult) -> Vec<u64> {
    r.data["comments"]
        .as_array()
        .map(|c| c.iter().filter_map(|c| c["depth"].as_u64()).collect())
        .unwrap_or_default()
}

/// The thread of the fixture, whichever way it was fetched.
fn assert_is_the_thread(r: &FetchResult) {
    assert_eq!(r.status, Status::Ok, "{:?} {:?}", r.error, r.warnings);
    assert_eq!(r.adapter, AdapterKind::Reddit);
    assert_eq!(r.url, THREAD_URL);
    assert_eq!(r.final_url, THREAD_URL, "the address to cite is reddit's");
    assert_eq!(r.title.as_deref(), Some(THREAD_TITLE));
    assert_eq!(r.data["kind"], "thread");
    assert_eq!(r.data["post"]["id"], "1abc2de");
    assert_eq!(r.data["post"]["author"], "ferris_fan");
    assert_eq!(comment_depths(r), [0, 0, 1, 2, 1, 0]);
    assert_eq!(r.data["comments"][1]["author"], "trait_wizard");
    assert_eq!(r.data["comment_stats"]["not_loaded"], 3);
    assert!(r.text.contains("Is one of them slower?"), "{}", r.text);
    assert!(r.text.contains("static dispatch"), "{}", r.text);
    assert!(r.markdown.contains(THREAD_TITLE), "{}", r.markdown);
    assert!(has_warning(r, "comments_partial:"), "{:?}", r.warnings);
    assert!(
        r.content_hash
            .as_deref()
            .is_some_and(|h| h.starts_with("sha256:") && h.len() == 71),
        "{:?}",
        r.content_hash
    );
    assert!(r.error.is_none());
}

/// Nothing a result says may contain the session cookie's value.
fn assert_no_secret(r: &FetchResult) {
    let all = serde_json::to_string(r).unwrap();
    assert!(!all.contains(SESSION), "the session cookie leaked: {all}");
}

// ---- the public JSON view ---------------------------------------------------

#[tokio::test]
async fn a_public_thread_is_read_from_the_json_view() {
    let reddit = Reddit::start().await;
    serve(
        &reddit.public,
        THREAD_JSON,
        json(fixture("reddit/thread.json")),
    )
    .await;
    let (engine, _home) = reddit.engine().await;

    let r = engine.fetch(THREAD_URL, &opts()).await;
    assert_is_the_thread(&r);
    assert_eq!(r.method, Method::RedditJson);
    assert_eq!(r.http_status, Some(200));
    assert!(!r.cached);
    assert_eq!(r.warnings.len(), 1, "{:?}", r.warnings);

    // One polite request: no account, a descriptive User-Agent.
    let asked = seen(&reddit.public).await;
    assert_eq!(paths(&asked), [THREAD_JSON]);
    assert_eq!(query(&asked[0], "limit").as_deref(), Some("200"));
    assert_eq!(query(&asked[0], "raw_json").as_deref(), Some("1"));
    assert_eq!(header(&asked[0], "cookie"), None);
    assert_eq!(header(&asked[0], "accept"), Some("application/json"));
    let ua = header(&asked[0], "user-agent").unwrap_or_default();
    assert!(
        ua.contains(":scrapr:") && ua.ends_with("(personal research tool)"),
        "{ua}"
    );
    assert!(
        seen(&reddit.old).await.is_empty(),
        "no session, no second host"
    );
}

#[tokio::test]
async fn the_shapes_of_a_thread_url_all_reach_the_same_thread() {
    let reddit = Reddit::start().await;
    serve(
        &reddit.public,
        THREAD_JSON,
        json(fixture("reddit/thread.json")),
    )
    .await;
    serve(
        &reddit.public,
        "/comments/1abc2de/.json",
        json(fixture("reddit/thread.json")),
    )
    .await;
    let (engine, _home) = reddit.engine().await;
    for url in [
        "https://old.reddit.com/r/rust/comments/1abc2de/what_is_the_practical_difference_between_boxdyn/",
        "https://np.reddit.com/r/rust/comments/1abc2de/what_is_the_practical_difference_between_boxdyn/.json",
        "reddit.com/r/rust/comments/1abc2de/what_is_the_practical_difference_between_boxdyn",
        "https://redd.it/1abc2de",
        "https://www.reddit.com/comments/1abc2de",
    ] {
        let r = engine.fetch(url, &opts()).await;
        assert_eq!(r.status, Status::Ok, "{url}: {:?}", r.error);
        assert_eq!(r.method, Method::RedditJson, "{url}");
        assert_eq!(r.final_url, THREAD_URL, "{url}");
        assert_eq!(comment_depths(&r), [0, 0, 1, 2, 1, 0], "{url}");
    }
}

#[tokio::test]
async fn limits_and_sort_orders_are_passed_on() {
    let reddit = Reddit::start().await;
    serve(
        &reddit.public,
        THREAD_JSON,
        json(fixture("reddit/thread.json")),
    )
    .await;
    let mut config = reddit.config();
    config.reddit.comment_limit = 40;
    let (engine, _home) = common::engine_with(config).await;

    // The configured default, the URL's own limit, and the caller's.
    engine.fetch(THREAD_URL, &opts()).await;
    engine
        .fetch(
            &format!("{THREAD_URL}?sort=top&limit=7&utm_source=share"),
            &opts(),
        )
        .await;
    let limited = FetchOptions {
        limit: Some(3),
        ..opts()
    };
    engine
        .fetch(&format!("{THREAD_URL}?limit=7"), &limited)
        .await;
    let huge = FetchOptions {
        limit: Some(100_000),
        ..opts()
    };
    engine.fetch(THREAD_URL, &huge).await;

    let asked = seen(&reddit.public).await;
    let limits: Vec<Option<String>> = asked.iter().map(|r| query(r, "limit")).collect();
    assert_eq!(
        limits,
        [
            Some("40".to_string()),
            Some("7".to_string()),
            Some("3".to_string()),
            Some("500".to_string())
        ]
    );
    assert_eq!(query(&asked[0], "sort"), None);
    assert_eq!(query(&asked[1], "sort").as_deref(), Some("top"));
    assert_eq!(
        query(&asked[1], "utm_source"),
        None,
        "tracking is not passed on"
    );
}

#[tokio::test]
async fn listings_searches_and_user_pages_are_read() {
    let reddit = Reddit::start().await;
    serve(
        &reddit.public,
        "/r/rust/top/.json",
        json(fixture("reddit/listing.json")),
    )
    .await;
    serve(
        &reddit.public,
        "/r/rust/search/.json",
        json(fixture("reddit/listing.json")),
    )
    .await;
    serve(
        &reddit.public,
        "/user/trait_wizard/.json",
        json(fixture("reddit/user_overview.json")),
    )
    .await;
    let (engine, _home) = reddit.engine().await;

    let r = engine
        .fetch("https://www.reddit.com/r/rust/top/?t=week", &opts())
        .await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert_eq!(r.method, Method::RedditJson);
    assert_eq!(r.title.as_deref(), Some("r/rust: top"));
    assert_eq!(r.final_url, "https://www.reddit.com/r/rust/top/?t=week");
    assert_eq!(r.data["kind"], "listing");
    assert_eq!(r.data["items"].as_array().map(Vec::len), Some(4));
    assert_eq!(r.data["after"], "t3_1abc2dh");
    assert!(
        r.links.iter().any(|l| l.url == THREAD_URL),
        "posts are linked: {:?}",
        r.links
    );

    let r = engine
        .fetch(
            "https://www.reddit.com/r/rust/search?q=dyn+trait&restrict_sr=1&sort=new",
            &opts(),
        )
        .await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert_eq!(r.title.as_deref(), Some("r/rust: search for \"dyn trait\""));

    let r = engine
        .fetch("https://www.reddit.com/u/trait_wizard", &opts())
        .await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert_eq!(r.title.as_deref(), Some("u/trait_wizard"));
    assert_eq!(r.data["items"].as_array().map(Vec::len), Some(3));

    let asked = seen(&reddit.public).await;
    assert_eq!(
        paths(&asked),
        [
            "/r/rust/top/.json",
            "/r/rust/search/.json",
            "/user/trait_wizard/.json"
        ]
    );
    assert_eq!(query(&asked[0], "t").as_deref(), Some("week"));
    assert_eq!(query(&asked[0], "limit").as_deref(), Some("25"));
    assert_eq!(query(&asked[1], "q").as_deref(), Some("dyn trait"));
    assert_eq!(query(&asked[1], "restrict_sr").as_deref(), Some("1"));
    assert_eq!(query(&asked[1], "sort").as_deref(), Some("new"));
}

#[tokio::test]
async fn a_wiki_page_is_read() {
    let reddit = Reddit::start().await;
    serve(
        &reddit.public,
        "/r/rust/wiki/faq/.json",
        json(fixture("reddit/wiki.json")),
    )
    .await;
    let (engine, _home) = reddit.engine().await;
    let r = engine
        .fetch("https://www.reddit.com/r/rust/wiki/faq", &opts())
        .await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert_eq!(r.title.as_deref(), Some("r/rust wiki: faq"));
    assert_eq!(r.data["kind"], "wiki");
    assert_eq!(r.data["revised_by"], "llogiq");
    assert!(!r.text.is_empty());
    let asked = seen(&reddit.public).await;
    assert_eq!(
        query(&asked[0], "limit"),
        None,
        "a wiki page has no item limit"
    );
}

#[tokio::test]
async fn share_links_are_followed_to_their_thread() {
    let reddit = Reddit::start().await;
    serve(
        &reddit.public,
        "/r/rust/s/AbCdEf123",
        ResponseTemplate::new(301).insert_header(
            "location",
            format!("{THREAD_PAGE}?share_id=xyz&utm_name=web").as_str(),
        ),
    )
    .await;
    serve(
        &reddit.public,
        THREAD_PAGE,
        html(200, "<html><body>thread page</body></html>"),
    )
    .await;
    serve(
        &reddit.public,
        THREAD_JSON,
        json(fixture("reddit/thread.json")),
    )
    .await;
    serve(
        &reddit.public,
        "/r/rust/s/GoneGone1",
        html(404, "<html>page not found</html>"),
    )
    .await;
    let (engine, _home) = reddit.engine().await;

    let share = "https://www.reddit.com/r/rust/s/AbCdEf123";
    let r = engine.fetch(share, &opts()).await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert_eq!(r.url, share);
    assert_eq!(r.final_url, THREAD_URL);
    assert_eq!(comment_depths(&r), [0, 0, 1, 2, 1, 0]);
    let asked = seen(&reddit.public).await;
    assert_eq!(query(asked.last().unwrap(), "share_id"), None);

    let r = engine
        .fetch("https://www.reddit.com/r/rust/s/GoneGone1", &opts())
        .await;
    assert_eq!(r.status, Status::NotFound, "{:?}", r.error);
    assert!(has_warning(&r, "reddit_share_link:"), "{:?}", r.warnings);
    assert_eq!(r.text, "");
}

#[tokio::test]
async fn css_selectors_are_reported_as_unused() {
    let reddit = Reddit::start().await;
    serve(
        &reddit.public,
        THREAD_JSON,
        json(fixture("reddit/thread.json")),
    )
    .await;
    let (engine, _home) = reddit.engine().await;
    let with_selector = FetchOptions {
        selectors: vec![SelectorSpec::text("h1")],
        ..opts()
    };
    let r = engine.fetch(THREAD_URL, &with_selector).await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert!(has_warning(&r, "selectors_ignored:"), "{:?}", r.warnings);
}

#[tokio::test]
async fn thread_results_are_cached_like_any_other() {
    let reddit = Reddit::start().await;
    serve(
        &reddit.public,
        THREAD_JSON,
        json(fixture("reddit/thread.json")),
    )
    .await;
    let mut config = reddit.config();
    config.cache.enabled = true;
    let (engine, _home) = common::engine_with(config).await;
    let cached = FetchOptions::default();
    let first = engine.fetch(THREAD_URL, &cached).await;
    let second = engine.fetch(THREAD_URL, &cached).await;
    assert!(!first.cached);
    assert!(second.cached);
    assert_eq!(second.content_hash, first.content_hash);
    assert_eq!(second.method, Method::RedditJson);
    // Another limit is another question.
    let other = FetchOptions {
        limit: Some(5),
        ..FetchOptions::default()
    };
    assert!(!engine.fetch(THREAD_URL, &other).await.cached);
    assert_eq!(seen(&reddit.public).await.len(), 2);
    engine.shutdown().await;
}

// ---- refusals ---------------------------------------------------------------

#[tokio::test]
async fn a_missing_thread_is_not_found() {
    let reddit = Reddit::start().await;
    serve(
        &reddit.public,
        THREAD_JSON,
        ResponseTemplate::new(404).set_body_raw(
            r#"{"message": "Not Found", "error": 404}"#,
            "application/json",
        ),
    )
    .await;
    let (engine, _home) = reddit.engine().await;
    let r = engine.fetch(THREAD_URL, &opts()).await;
    assert_eq!(r.status, Status::NotFound);
    assert_eq!(r.http_status, Some(404));
    assert_eq!(r.adapter, AdapterKind::Reddit);
    assert_eq!(
        r.error.as_deref(),
        Some("reddit says this does not exist (HTTP 404)")
    );
    assert_eq!(r.text, "");
    assert!(r.content_hash.is_none());
    assert!(
        seen(&reddit.old).await.is_empty(),
        "a login cannot find what is not there"
    );
}

#[tokio::test]
async fn being_told_to_slow_down_ends_the_attempt() {
    let reddit = Reddit::start().await;
    serve(
        &reddit.public,
        THREAD_JSON,
        ResponseTemplate::new(429).set_body_raw("Too Many Requests", "text/plain"),
    )
    .await;
    old_wants_a_login(&reddit).await;
    // Even with a session at hand: a rate limit is not something to get
    // around with another identity.
    let (engine, _home) = reddit.engine_with_cookie_file().await;
    let r = engine.fetch(THREAD_URL, &opts()).await;
    assert_eq!(r.status, Status::Blocked);
    assert_eq!(r.http_status, Some(429));
    assert_eq!(
        r.error.as_deref(),
        Some("rate limited by reddit (HTTP 429); wait a few minutes before asking reddit again")
    );
    assert_eq!(seen(&reddit.public).await.len(), 1);
    assert!(seen(&reddit.old).await.is_empty());
    assert_no_secret(&r);
}

#[tokio::test]
async fn a_refused_logged_out_request_asks_for_a_login() {
    let reddit = Reddit::start().await;
    serve(&reddit.public, THREAD_JSON, blocked()).await;
    serve(&reddit.public, "/r/rust/.json", blocked()).await;
    old_wants_a_login(&reddit).await;
    let (engine, _home) = reddit.engine().await;

    let r = engine.fetch(THREAD_URL, &opts()).await;
    assert_eq!(r.status, Status::LoginRequired, "{:?}", r.error);
    assert_eq!(r.adapter, AdapterKind::Reddit);
    assert_eq!(r.method, Method::RedditJson);
    assert_eq!(r.text, "", "a refusal is not content");
    assert_eq!(r.markdown, "");
    assert!(r.content_hash.is_none());
    let error = r.error.as_deref().unwrap_or_default();
    assert!(error.contains("login page"), "{error}");
    assert!(error.contains("`scrapr login reddit`"), "{error}");
    assert_eq!(
        r.warnings,
        [
            "reddit_public_json: reddit refused the request (HTTP 403, \"blocked by network \
             security\")",
            "reddit_public_json (old.reddit.com): reddit redirected to its login page: it only \
             serves this to logged-in users",
        ]
    );
    assert_eq!(paths(&seen(&reddit.public).await), [THREAD_JSON]);
    assert_eq!(paths(&seen(&reddit.old).await), [THREAD_JSON, "/login/"]);

    // Reddit said no to logged-out requests: it is not asked again for a
    // while, whatever the page.
    let r = engine
        .fetch("https://www.reddit.com/r/rust/", &opts())
        .await;
    assert_eq!(r.status, Status::LoginRequired, "{:?}", r.error);
    assert!(
        has_warning(&r, "reddit_public_json: skipped,"),
        "{:?}",
        r.warnings
    );
    assert_eq!(seen(&reddit.public).await.len(), 1, "not asked again");
    assert_eq!(seen(&reddit.old).await.len(), 2, "not asked again");
}

#[tokio::test]
async fn the_other_host_is_asked_when_the_main_one_refuses() {
    let reddit = Reddit::start().await;
    serve(&reddit.public, THREAD_JSON, blocked()).await;
    serve(
        &reddit.old,
        THREAD_JSON,
        json(fixture("reddit/thread.json")),
    )
    .await;
    let (engine, _home) = reddit.engine().await;
    let r = engine.fetch(THREAD_URL, &opts()).await;
    assert_is_the_thread(&r);
    assert_eq!(r.method, Method::RedditJson);
    assert!(
        has_warning(&r, "reddit_public_json: reddit refused the request"),
        "{:?}",
        r.warnings
    );
    assert!(
        !has_warning(&r, "reddit_session:"),
        "no session was involved: {:?}",
        r.warnings
    );
    let asked = seen(&reddit.old).await;
    assert_eq!(header(&asked[0], "cookie"), None);
}

/// The first refusal does not explain why the second host did not help.
#[tokio::test]
async fn trouble_at_the_other_host_is_what_is_reported() {
    for (code, status) in [(503, Status::Error), (451, Status::Blocked)] {
        let reddit = Reddit::start().await;
        serve(&reddit.public, THREAD_JSON, blocked()).await;
        serve(&reddit.old, THREAD_JSON, html(code, "<h1>Sorry</h1>")).await;
        let (engine, _home) = reddit.engine().await;
        let r = engine.fetch(THREAD_URL, &opts()).await;
        assert_eq!((r.status, r.http_status), (status, Some(code)));
        assert!(has_warning(&r, "reddit_public_json:"), "{:?}", r.warnings);
    }
}

#[tokio::test]
async fn a_private_community_needs_a_login_and_is_not_held_against_the_rest() {
    let reddit = Reddit::start().await;
    let private = || {
        ResponseTemplate::new(403).set_body_raw(
            r#"{"reason": "private", "message": "Forbidden", "error": 403}"#,
            "application/json",
        )
    };
    serve(&reddit.public, "/r/secretclub/.json", private()).await;
    serve(&reddit.old, "/r/secretclub/.json", private()).await;
    serve(
        &reddit.public,
        THREAD_JSON,
        json(fixture("reddit/thread.json")),
    )
    .await;
    let (engine, _home) = reddit.engine().await;

    let r = engine
        .fetch("https://www.reddit.com/r/secretclub/", &opts())
        .await;
    assert_eq!(r.status, Status::LoginRequired);
    assert_eq!(r.http_status, Some(403));
    let error = r.error.as_deref().unwrap_or_default();
    assert!(error.starts_with("this community is private"), "{error}");
    assert!(error.contains("`scrapr login reddit`"), "{error}");

    // That was about one community. Public pages are still asked for
    // without an account.
    let r = engine.fetch(THREAD_URL, &opts()).await;
    assert_is_the_thread(&r);
    assert_eq!(r.warnings.len(), 1, "{:?}", r.warnings);
}

/// www.reddit.com refuses everything and old.reddit.com has the reason.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_is_said_of_one_community_is_not_remembered_for_the_others() {
    let reddit = Reddit::start().await;
    serve(&reddit.public, "/r/secretclub/.json", blocked()).await;
    serve(&reddit.public, THREAD_JSON, blocked()).await;
    let private = r#"{"reason": "private", "message": "Forbidden", "error": 403}"#;
    let private = ResponseTemplate::new(403).set_body_raw(private, "application/json");
    serve(&reddit.old, "/r/secretclub/.json", private).await;
    serve(
        &reddit.old,
        "/r/secretclub/",
        html(403, "<h1>Forbidden</h1>"),
    )
    .await;
    let thread = json(fixture("reddit/thread.json"));
    serve(&reddit.old, THREAD_JSON, thread).await;
    let (engine, _home) = reddit.engine().await;
    let club = "https://www.reddit.com/r/secretclub/";
    let r = engine.fetch(club, &opts()).await;
    assert_eq!(r.status, Status::LoginRequired, "{:?}", r.error);
    let r = engine.fetch(THREAD_URL, &opts()).await;
    assert_is_the_thread(&r);

    // With a login that may not see it either, the browser's bare refusal
    // does not hide the reason.
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let home = home_with_a_logged_in_profile(&reddit).await;
    let engine = Scrapr::new(reddit.config(), Paths::with_home(home.path()))
        .await
        .expect("engine");
    for options in [opts(), browser_opts()] {
        let r = engine.fetch(club, &options).await;
        assert_eq!(r.status, Status::LoginRequired, "{:?}", r.warnings);
        let error = r.error.as_deref().unwrap_or_default();
        assert!(error.starts_with("this community is private"), "{error}");
        assert!(has_warning(&r, "reddit_browser:"), "{:?}", r.warnings);
    }
    // A request to slow down is not a bare refusal.
    Mock::given(method("GET"))
        .and(path("/r/secretclub/"))
        .respond_with(html(429, "<h1>Too Many Requests</h1>"))
        .with_priority(1)
        .mount(&reddit.old)
        .await;
    let r = engine.fetch(club, &opts()).await;
    assert_eq!(r.status, Status::Blocked, "{:?}", r.warnings);
    assert_eq!(r.http_status, Some(429));
    engine.shutdown().await;
}

#[tokio::test]
async fn age_gated_content_needs_a_login() {
    let reddit = Reddit::start().await;
    serve(
        &reddit.public,
        "/r/adultsonly/.json",
        ResponseTemplate::new(302)
            .insert_header("location", "/over18?dest=%2Fr%2Fadultsonly%2F.json"),
    )
    .await;
    serve(
        &reddit.public,
        "/over18",
        html(200, "<html><body>Are you over 18?</body></html>"),
    )
    .await;
    serve(
        &reddit.old,
        "/r/adultsonly/.json",
        ResponseTemplate::new(302)
            .insert_header("location", "/over18?dest=%2Fr%2Fadultsonly%2F.json"),
    )
    .await;
    serve(
        &reddit.old,
        "/over18",
        html(200, "<html><body>Are you over 18?</body></html>"),
    )
    .await;
    let (engine, _home) = reddit.engine().await;
    let r = engine
        .fetch("https://www.reddit.com/r/adultsonly/", &opts())
        .await;
    assert_eq!(r.status, Status::LoginRequired);
    let error = r.error.as_deref().unwrap_or_default();
    assert!(error.starts_with("age-gated (NSFW)"), "{error}");
    assert!(error.contains("`scrapr login reddit`"), "{error}");
    assert_eq!(r.text, "");
}

#[tokio::test]
async fn an_unreachable_reddit_is_an_error_not_a_login_problem() {
    let reddit = Reddit::start().await;
    let mut config = reddit.config();
    // A port nothing listens on.
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    config.reddit.public_base = format!("http://{}", free.local_addr().unwrap());
    drop(free);
    let (engine, _home) = common::engine_with(config).await;
    let r = engine.fetch(THREAD_URL, &opts()).await;
    assert_eq!(r.status, Status::Error, "{:?}", r.error);
    assert_eq!(r.http_status, None);
    let error = r.error.as_deref().unwrap_or_default();
    assert!(!error.contains("scrapr login"), "{error}");
    assert!(seen(&reddit.old).await.is_empty());
}

// ---- the user's own session, over plain HTTP ---------------------------------

#[tokio::test]
async fn a_cookie_file_session_is_used_only_after_a_refusal() {
    let reddit = Reddit::start().await;
    serve(&reddit.public, THREAD_JSON, blocked()).await;
    old_wants_a_login(&reddit).await;
    let (engine, _home) = reddit.engine_with_cookie_file().await;

    let r = engine.fetch(THREAD_URL, &opts()).await;
    assert_is_the_thread(&r);
    assert_eq!(r.method, Method::RedditJson);
    assert_eq!(r.http_status, Some(200));
    assert!(has_warning(&r, "reddit_session:"), "{:?}", r.warnings);
    assert!(
        has_warning(&r, "reddit_public_json: reddit refused the request"),
        "{:?}",
        r.warnings
    );
    assert_no_secret(&r);

    // The session went to the session host only, and only once the
    // logged-out requests had been refused.
    let public = seen(&reddit.public).await;
    assert_eq!(paths(&public), [THREAD_JSON]);
    assert_eq!(header(&public[0], "cookie"), None);
    let old = seen(&reddit.old).await;
    assert_eq!(paths(&old), [THREAD_JSON, "/login/", THREAD_JSON]);
    assert_eq!(header(&old[0], "cookie"), None);
    assert_eq!(header(&old[1], "cookie"), None);
    let sent = header(&old[2], "cookie").unwrap_or_default();
    assert!(
        sent.contains(&format!("reddit_session={SESSION}")),
        "{sent}"
    );
    let ua = header(&old[2], "user-agent").unwrap_or_default();
    assert!(
        ua.contains(":scrapr:"),
        "the session is used under scrapr's own name: {ua}"
    );

    // Next time the refused steps are skipped.
    let r = engine.fetch(THREAD_URL, &opts()).await;
    assert_is_the_thread(&r);
    assert!(
        has_warning(&r, "reddit_public_json: skipped,"),
        "{:?}",
        r.warnings
    );
    assert_eq!(seen(&reddit.public).await.len(), 1);
    assert_eq!(seen(&reddit.old).await.len(), 4);
    assert_no_secret(&r);
}

#[tokio::test]
async fn public_content_is_read_without_the_session_even_when_one_exists() {
    let reddit = Reddit::start().await;
    serve(
        &reddit.public,
        THREAD_JSON,
        json(fixture("reddit/thread.json")),
    )
    .await;
    let (engine, _home) = reddit.engine_with_cookie_file().await;
    let r = engine.fetch(THREAD_URL, &opts()).await;
    assert_is_the_thread(&r);
    assert!(!has_warning(&r, "reddit_session:"), "{:?}", r.warnings);
    let public = seen(&reddit.public).await;
    assert_eq!(public.len(), 1);
    assert_eq!(
        header(&public[0], "cookie"),
        None,
        "the account stays out of requests that do not need it"
    );
    assert!(seen(&reddit.old).await.is_empty());
}

#[tokio::test]
async fn a_session_that_no_longer_works_says_so() {
    let reddit = Reddit::start().await;
    serve(&reddit.public, THREAD_JSON, blocked()).await;
    // Whatever cookie comes along: the login page.
    serve(&reddit.old, THREAD_JSON, to_login()).await;
    serve(&reddit.old, "/login/", login_page()).await;
    let (engine, _home) = reddit.engine_with_cookie_file().await;
    let r = engine.fetch(THREAD_URL, &opts()).await;
    assert_eq!(r.status, Status::LoginRequired, "{:?}", r.error);
    let error = r.error.as_deref().unwrap_or_default();
    assert!(error.contains("`scrapr check-login reddit`"), "{error}");
    assert!(has_warning(&r, "reddit_session_json:"), "{:?}", r.warnings);
    assert_eq!(r.text, "");
    assert_no_secret(&r);
}

// ---- the browser (needs Chrome) ---------------------------------------------

fn browser_opts() -> FetchOptions {
    FetchOptions {
        mode: Mode::Browser,
        ..opts()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn browser_mode_reads_the_json_view_in_the_browser() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let reddit = Reddit::start().await;
    serve(
        &reddit.old,
        THREAD_JSON,
        json(fixture("reddit/thread.json")),
    )
    .await;
    let (engine, _home) = reddit.engine().await;
    let r = engine.fetch(THREAD_URL, &browser_opts()).await;
    assert_is_the_thread(&r);
    assert_eq!(r.method, Method::Browser);
    assert!(
        seen(&reddit.public).await.is_empty(),
        "browser mode goes straight to the browser"
    );
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn browser_mode_stops_when_told_to_slow_down() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let reddit = Reddit::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(429).set_body_string("Too Many Requests"))
        .mount(&reddit.old)
        .await;
    let (engine, _home) = reddit.engine().await;
    let r = engine.fetch(THREAD_URL, &browser_opts()).await;
    assert_eq!((r.status, r.http_status), (Status::Blocked, Some(429)));
    let mut asked = seen(&reddit.old).await;
    asked.retain(|r| r.url.path() != "/favicon.ico");
    assert_eq!(asked.len(), 1, "the page was asked for after a 429");
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn browser_mode_falls_back_to_reading_the_page() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let reddit = Reddit::start().await;
    serve(&reddit.old, THREAD_JSON, blocked()).await;
    serve(
        &reddit.old,
        THREAD_PAGE,
        html(200, fixture("reddit/old_thread.html")),
    )
    .await;
    let (engine, _home) = reddit.engine().await;
    let r = engine.fetch(THREAD_URL, &browser_opts()).await;
    assert_is_the_thread(&r);
    assert_eq!(r.method, Method::Browser);
    engine.shutdown().await;

    // A page without posts (the login page, say) is not content.
    let reddit = Reddit::start().await;
    serve(&reddit.old, THREAD_JSON, blocked()).await;
    serve(&reddit.old, THREAD_PAGE, to_login()).await;
    serve(&reddit.old, "/login/", login_page()).await;
    let (engine, _home) = reddit.engine().await;
    let r = engine.fetch(THREAD_URL, &browser_opts()).await;
    assert_eq!(r.status, Status::LoginRequired, "{:?}", r.error);
    assert_eq!(r.text, "");
    assert!(has_warning(&r, "reddit_browser:"), "{:?}", r.warnings);
    let error = r.error.as_deref().unwrap_or_default();
    assert!(error.contains("`scrapr login reddit`"), "{error}");
    engine.shutdown().await;
}

/// A home whose saved browser profile is logged in to the `old` server:
/// the site is registered for the profile (what `scrapr login` does) and
/// the server has set its session cookie there.
async fn home_with_a_logged_in_profile(reddit: &Reddit) -> TempDir {
    serve(
        &reddit.old,
        "/session/start",
        html(200, article_html("Welcome back", "You are now signed in.")).insert_header(
            "set-cookie",
            format!("reddit_session={SESSION}; Max-Age=86400; Path=/; HttpOnly").as_str(),
        ),
    )
    .await;
    let home = tempfile::tempdir().expect("temp home");
    let paths = Paths::with_home(home.path());
    std::fs::create_dir_all(paths.profile_dir("default").unwrap()).unwrap();
    profile::add_sites(&paths.profile_sites("default").unwrap(), ["127.0.0.1"]).unwrap();
    let engine = Scrapr::new(reddit.config(), paths).await.expect("engine");
    let r = engine
        .fetch(
            &format!("{}/session/start", reddit.old.uri()),
            &browser_opts(),
        )
        .await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    engine.shutdown().await; // Chrome exits; the cookie is on disk.
    home
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_saved_profile_session_is_used_over_plain_http() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let reddit = Reddit::start().await;
    serve(&reddit.public, THREAD_JSON, blocked()).await;
    old_wants_a_login(&reddit).await;
    let home = home_with_a_logged_in_profile(&reddit).await;

    let engine = Scrapr::new(reddit.config(), Paths::with_home(home.path()))
        .await
        .expect("engine");
    let r = engine.fetch(THREAD_URL, &opts()).await;
    assert_is_the_thread(&r);
    assert_eq!(
        r.method,
        Method::RedditJson,
        "the profile's cookies, sent over HTTP"
    );
    assert!(has_warning(&r, "reddit_session:"), "{:?}", r.warnings);
    assert_no_secret(&r);
    let old = seen(&reddit.old).await;
    let last = old.last().unwrap();
    assert_eq!(last.url.path(), THREAD_JSON);
    assert!(
        header(last, "user-agent")
            .unwrap_or_default()
            .contains(":scrapr:")
    );
    assert!(
        header(last, "cookie")
            .unwrap_or_default()
            .contains(&format!("reddit_session={SESSION}"))
    );
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_browser_on_the_saved_profile_is_the_last_resort() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let reddit = Reddit::start().await;
    serve(&reddit.public, THREAD_JSON, blocked()).await;
    // This Reddit turns scrapr's HTTP client away even with the session,
    // and serves the logged-in browser.
    Mock::given(method("GET"))
        .and(path(THREAD_JSON))
        .and(header_regex("user-agent", ":scrapr:"))
        .and(header_regex("cookie", SESSION_COOKIE))
        .respond_with(blocked())
        .with_priority(1)
        .mount(&reddit.old)
        .await;
    Mock::given(method("GET"))
        .and(path(THREAD_PAGE))
        .and(header_regex("cookie", SESSION_COOKIE))
        .respond_with(html(200, fixture("reddit/old_thread.html")))
        .with_priority(1)
        .mount(&reddit.old)
        .await;
    Mock::given(method("GET"))
        .and(path(THREAD_JSON))
        .and(header_regex("cookie", SESSION_COOKIE))
        .respond_with(blocked())
        .with_priority(2)
        .mount(&reddit.old)
        .await;
    serve(&reddit.old, THREAD_JSON, to_login()).await;
    serve(&reddit.old, THREAD_PAGE, to_login()).await;
    serve(&reddit.old, "/login/", login_page()).await;
    let home = home_with_a_logged_in_profile(&reddit).await;

    let engine = Scrapr::new(reddit.config(), Paths::with_home(home.path()))
        .await
        .expect("engine");
    let r = engine.fetch(THREAD_URL, &opts()).await;
    assert_is_the_thread(&r);
    assert_eq!(
        r.method,
        Method::Browser,
        "read from the page in the logged-in browser"
    );
    assert!(has_warning(&r, "reddit_session_json:"), "{:?}", r.warnings);
    assert_no_secret(&r);
    engine.shutdown().await;

    // Without the saved profile the same Reddit only has a login page.
    let (engine, _other_home) = reddit.engine().await;
    let r = engine.fetch(THREAD_URL, &opts()).await;
    assert_eq!(r.status, Status::LoginRequired, "{:?}", r.error);
    engine.shutdown().await;
}

/// What Reddit did on 2026-12-20 with a logged-in profile: the session is
/// answered over plain HTTP, the headless browser is turned away.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_browser_is_not_blamed_on_the_login() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let reddit = Reddit::start().await;
    serve(&reddit.public, THREAD_JSON, blocked()).await;
    Mock::given(method("GET"))
        .and(path(THREAD_JSON))
        .and(header_regex("user-agent", ":scrapr:"))
        .and(header_regex("cookie", SESSION_COOKIE))
        .respond_with(json(fixture("reddit/thread.json")))
        .with_priority(1)
        .mount(&reddit.old)
        .await;
    serve(&reddit.old, THREAD_JSON, blocked()).await;
    serve(&reddit.old, THREAD_PAGE, blocked()).await;
    let home = home_with_a_logged_in_profile(&reddit).await;

    let engine = Scrapr::new(reddit.config(), Paths::with_home(home.path()))
        .await
        .expect("engine");
    let r = engine.fetch(THREAD_URL, &browser_opts()).await;
    assert_eq!(r.status, Status::Blocked, "{:?}", r.error);
    assert_eq!(r.method, Method::Browser, "the refusal was the browser's");
    assert_eq!(r.http_status, Some(403));
    assert_eq!(r.text, "");
    assert!(has_warning(&r, "reddit_browser:"), "{:?}", r.warnings);
    let error = r.error.as_deref().unwrap_or_default();
    assert!(
        error.contains("turned the headless browser away"),
        "{error}"
    );
    assert!(!error.contains("check-login"), "{error}");
    assert_no_secret(&r);

    // Outside browser mode the same session is read over plain HTTP.
    let r = engine.fetch(THREAD_URL, &opts()).await;
    assert_is_the_thread(&r);
    assert_eq!(r.method, Method::RedditJson);
    assert!(has_warning(&r, "reddit_session:"), "{:?}", r.warnings);
    assert_no_secret(&r);
    engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn check_login_asks_reddit_who_is_logged_in() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let reddit = Reddit::start().await;
    Mock::given(method("GET"))
        .and(path("/api/me.json"))
        .and(header_regex("cookie", SESSION_COOKIE))
        .respond_with(json(
            r#"{"kind": "t2", "data": {"name": "fixture_reader", "id": "abc12"}}"#,
        ))
        .with_priority(1)
        .mount(&reddit.old)
        .await;
    serve(&reddit.old, "/api/me.json", json("{}")).await;
    let site = resolve_site("reddit").unwrap();

    // No profile yet.
    let (engine, _home) = reddit.engine().await;
    let check = engine.check_login(&site).await;
    assert_eq!(check.state, LoginState::LoggedOut);
    assert!(!check.profile_exists);
    assert!(
        check.detail.contains("scrapr login reddit"),
        "{}",
        check.detail
    );
    engine.shutdown().await;

    // A profile that never logged in.
    let (engine, home) = reddit.engine().await;
    std::fs::create_dir_all(
        Paths::with_home(home.path())
            .profile_dir("default")
            .unwrap(),
    )
    .unwrap();
    let check = engine.check_login(&site).await;
    assert_eq!(check.state, LoginState::LoggedOut, "{}", check.detail);
    assert!(check.profile_exists);
    assert_eq!(check.account, None);
    assert!(check.session_cookies.is_empty());
    engine.shutdown().await;

    // A profile with a session.
    let home = home_with_a_logged_in_profile(&reddit).await;
    let engine = Scrapr::new(reddit.config(), Paths::with_home(home.path()))
        .await
        .expect("engine");
    let check = engine.check_login(&site).await;
    assert_eq!(check.state, LoginState::LoggedIn, "{}", check.detail);
    assert_eq!(check.account.as_deref(), Some("u/fixture_reader"));
    assert_eq!(check.session_cookies, ["reddit_session"]);
    assert!(check.detail.contains("over HTTP"), "{}", check.detail);
    let said = serde_json::to_string(&check).unwrap();
    assert!(!said.contains(SESSION), "{said}");
    engine.shutdown().await;
}

/// The JSON form of a refusal keeps the full result shape.
#[tokio::test]
async fn a_refusal_still_has_every_key_of_the_schema() {
    let reddit = Reddit::start().await;
    serve(&reddit.public, THREAD_JSON, blocked()).await;
    old_wants_a_login(&reddit).await;
    let (engine, _home) = reddit.engine().await;
    let r = engine.fetch(THREAD_URL, &opts()).await;
    let v: Value = serde_json::to_value(&r).unwrap();
    for key in [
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
        assert!(v.get(key).is_some(), "missing `{key}`");
    }
    assert_eq!(v["status"], "login_required");
    assert_eq!(v["method"], "reddit_json");
    assert_eq!(v["adapter"], "reddit");
    assert_eq!(v["data"], serde_json::json!({}));
}
