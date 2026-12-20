//! End-to-end tests of browser mode and the login flow: the real binary,
//! a real Chrome, a local mock server.
//!
//! These need Chrome (or Edge) and are skipped with a notice when there is
//! none. The one test that opens a *visible* window is `#[ignore]`d; run it
//! with `cargo test -p scrapr-cli --test cli_browser -- --ignored`.
//!
//! The login-wall test prints what each step came to; see it with
//! `cargo test -p scrapr-cli --test cli_browser the_login_wall -- --nocapture`.

mod common;

use common::{Sandbox, article_html, assert_schema, browser_slot, code, json, stderr, stdout};
use wiremock::matchers::{header_regex, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn html(body: impl Into<String>) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.into(), "text/html; charset=utf-8")
}

/// Say what a step of the login-wall flow came to (shown with
/// `--nocapture`): what scrapr answered, not what the test hoped for.
fn show(step: &str, out: &std::process::Output) {
    let exit = code(out);
    match serde_json::from_slice::<serde_json::Value>(&out.stdout) {
        Ok(v) if v.get("status").is_some() => eprintln!(
            "[login-wall] {step}: exit {exit}, status {}, method {}, members-only text {}",
            v["status"].as_str().unwrap_or("?"),
            v["method"].as_str().unwrap_or("?"),
            if v["text"]
                .as_str()
                .is_some_and(|t| t.contains("MEMBERS-ONLY-CONTENT."))
            {
                "present"
            } else {
                "absent"
            },
        ),
        Ok(v) if v.get("state").is_some() => eprintln!(
            "[login-wall] {step}: exit {exit}, state {}",
            v["state"].as_str().unwrap_or("?")
        ),
        _ => eprintln!(
            "[login-wall] {step}: exit {exit}, {}",
            stdout(out).lines().next().unwrap_or("").trim()
        ),
    }
}

/// A page that is empty until its script runs.
const SHELL: &str = r#"<!DOCTYPE html><html><head><title>App</title></head>
<body><div id="root"></div><script src="/app.js"></script></body></html>"#;

const APP_JS: &str = r#"document.getElementById('root').innerHTML =
  '<h1>Rendered Title</h1><p>JS-RENDERED-MARKER. This paragraph only exists after the script ran. '
  + 'It is long enough to count as real content for the extraction pass, which wants prose.</p>'
  + '<p>A second paragraph keeps the article detector happy and adds a <a href="/next">link</a>.</p>';"#;

/// A page whose content arrives two seconds after load.
const LATE: &str = r#"<!DOCTYPE html><html><head><title>Late</title></head>
<body><main><h1>Loading</h1><p>Please wait while the page loads its content for you. This
placeholder text is long enough to look like a page that has finished loading already.</p>
<p>It keeps going for a second paragraph so that the page settles as real content.</p></main>
<script>setTimeout(function () {
  var p = document.createElement('p');
  p.id = 'late';
  p.textContent = 'LATE-ARRIVAL-MARKER appeared after two seconds.';
  document.querySelector('main').appendChild(p);
}, 2000);</script></body></html>"#;

async fn js_site() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(path("/app"))
        .respond_with(html(SHELL))
        .mount(&server)
        .await;
    Mock::given(path("/app.js"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(APP_JS, "application/javascript; charset=utf-8"),
        )
        .mount(&server)
        .await;
    Mock::given(path("/late"))
        .respond_with(html(LATE))
        .mount(&server)
        .await;
    Mock::given(path("/article"))
        .respond_with(html(article_html("Plain Article", "STATIC-MARKER.")))
        .mount(&server)
        .await;
    server
}

/// Members-only content behind a cookie, a login form, and a page that
/// starts a session (the stand-in for a person logging in).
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
               <form method="post"><input name="user"><input type="password" name="pw">
               <button>Sign in</button></form></body></html>"#,
        ))
        .mount(&server)
        .await;
    Mock::given(path("/session/start"))
        .respond_with(
            html(article_html("Signed in", "SESSION-STARTED."))
                .insert_header("set-cookie", "session=valid; Max-Age=86400; Path=/"),
        )
        .mount(&server)
        .await;
    server
}

#[tokio::test(flavor = "multi_thread")]
async fn browser_mode_renders_javascript() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let server = js_site().await;
    let sb = Sandbox::new();
    let url = format!("{}/app", server.uri());

    // Plain HTTP sees only the empty shell.
    let out = sb
        .run(&["fetch", &url, "--static", "--allow-private", "--no-cache"])
        .await;
    assert_ne!(code(&out), 0);
    assert!(!stdout(&out).contains("JS-RENDERED-MARKER"));

    let out = sb
        .run(&["fetch", &url, "--browser", "--allow-private", "--no-cache"])
        .await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let v = json(&out);
    assert_schema(&v);
    assert_eq!(v["status"], "ok");
    assert_eq!(v["method"], "browser");
    assert_eq!(v["http_status"], 200);
    assert!(v["text"].as_str().unwrap().contains("JS-RENDERED-MARKER."));
    assert!(v["markdown"].as_str().unwrap().contains("Rendered Title"));
    // No browser, profile or temp directory is left behind.
    let leftovers: Vec<_> = std::fs::read_dir(sb.path("tmp"))
        .map(|d| d.flatten().collect())
        .unwrap_or_default();
    assert!(leftovers.is_empty(), "{leftovers:?}");
    assert!(!sb.path("profiles").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn auto_mode_uses_the_browser_only_when_the_page_needs_it() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let server = js_site().await;
    let sb = Sandbox::new();

    let out = sb
        .run(&[
            "fetch",
            &format!("{}/app", server.uri()),
            "--allow-private",
            "--no-cache",
        ])
        .await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let v = json(&out);
    assert_eq!(v["method"], "browser");
    assert!(v["text"].as_str().unwrap().contains("JS-RENDERED-MARKER."));
    let warnings = v["warnings"].to_string();
    assert!(warnings.contains("auto_browser:"), "{warnings}");

    let out = sb
        .run(&[
            "fetch",
            &format!("{}/article", server.uri()),
            "--allow-private",
            "--no-cache",
        ])
        .await;
    assert_eq!(code(&out), 0);
    let v = json(&out);
    assert_eq!(v["method"], "static");
    assert!(v["text"].as_str().unwrap().contains("STATIC-MARKER."));
}

#[tokio::test(flavor = "multi_thread")]
async fn wait_for_waits_for_late_content() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let server = js_site().await;
    let sb = Sandbox::new();
    let url = format!("{}/late", server.uri());

    // --wait-for implies the browser.
    let out = sb
        .run(&[
            "fetch",
            &url,
            "--wait-for",
            "#late",
            "--allow-private",
            "--no-cache",
            "-f",
            "text",
        ])
        .await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(
        stdout(&out).contains("LATE-ARRIVAL-MARKER"),
        "{}",
        stdout(&out)
    );

    // A selector that never matches is reported, and the page still comes
    // back with what was there.
    let out = sb
        .run(&[
            "fetch",
            &url,
            "--wait-for",
            "#never-there",
            "--allow-private",
            "--no-cache",
        ])
        .await;
    let v = json(&out);
    assert_eq!(v["method"], "browser");
    assert!(
        v["warnings"].to_string().contains("wait_for"),
        "{}",
        v["warnings"]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_login_wall_flow_without_a_human() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let server = login_site().await;
    let sb = Sandbox::new();
    let private = format!("{}/private", server.uri());

    // 1. No session: login_required in every mode, and no content leaks.
    for mode in [&["--static"][..], &["--browser"][..], &[][..]] {
        let mut args = vec!["fetch", private.as_str(), "--allow-private", "--no-cache"];
        args.extend_from_slice(mode);
        let out = sb.run(&args).await;
        show(
            &format!("1. no session, fetch {}", mode.first().unwrap_or(&"(auto)")),
            &out,
        );
        assert_eq!(code(&out), 5, "{mode:?}: {}", stderr(&out));
        let v = json(&out);
        assert_schema(&v);
        assert_eq!(v["status"], "login_required", "{mode:?}");
        assert_eq!(v["text"], "");
        assert!(!stdout(&out).contains("MEMBERS-ONLY-CONTENT"));
    }
    let out = sb.run(&["check-login", &private, "--allow-private"]).await;
    show("1. no session, check-login", &out);
    assert_eq!(code(&out), 5, "{}", stderr(&out));
    assert!(stdout(&out).contains("not logged in"), "{}", stdout(&out));

    // 2. An imported cookie file: ok, with plain HTTP and in the browser.
    let host = server.address().ip().to_string();
    let cookie_file = sb.path("cookies.txt");
    std::fs::write(
        &cookie_file,
        format!("# Netscape HTTP Cookie File\n{host}\tFALSE\t/\tFALSE\t0\tsession\tvalid\n"),
    )
    .unwrap();
    for mode in ["--static", "--browser"] {
        let out = sb
            .run(&[
                "fetch",
                &private,
                "--allow-private",
                "--no-cache",
                mode,
                "--cookies",
                cookie_file.to_str().unwrap(),
            ])
            .await;
        show(&format!("2. cookie file, fetch {mode}"), &out);
        assert_eq!(code(&out), 0, "{mode}: {}", stderr(&out));
        let v = json(&out);
        assert_eq!(v["status"], "ok", "{mode}");
        assert!(
            v["text"]
                .as_str()
                .unwrap()
                .contains("MEMBERS-ONLY-CONTENT.")
        );
        // The cookie value is never echoed.
        assert!(!stdout(&out).contains("session=valid"));
        assert!(!stderr(&out).contains("session=valid"));
    }
    // Without the file the wall is back: the cookie was not saved anywhere.
    let out = sb
        .run(&[
            "fetch",
            &private,
            "--allow-private",
            "--no-cache",
            "--browser",
        ])
        .await;
    show("2. cookie file taken away, fetch --browser", &out);
    assert_eq!(code(&out), 5);

    // 3. A persistent browser profile that holds a session cookie: ok.
    //    `scrapr login` registers the site for the profile; nobody is here
    //    to close a login window, so that one step is done by hand and the
    //    server's "start session" page stands in for the person logging in.
    std::fs::create_dir_all(sb.path("profiles/default")).unwrap();
    std::fs::write(sb.path("profiles/default.sites"), format!("{host}\n")).unwrap();
    let out = sb
        .run(&[
            "fetch",
            &format!("{}/session/start", server.uri()),
            "--browser",
            "--allow-private",
            "--no-cache",
        ])
        .await;
    show("3. saved profile, the site sets its session cookie", &out);
    assert_eq!(code(&out), 0, "{}", stderr(&out));

    // A new process and a new Chrome: the session is still there.
    let out = sb
        .run(&[
            "fetch",
            &private,
            "--browser",
            "--allow-private",
            "--no-cache",
        ])
        .await;
    show("3. saved profile, new process, fetch --browser", &out);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let v = json(&out);
    assert_schema(&v);
    assert_eq!(v["status"], "ok");
    assert_eq!(v["method"], "browser");
    assert!(
        v["text"]
            .as_str()
            .unwrap()
            .contains("MEMBERS-ONLY-CONTENT.")
    );

    // Auto mode finds its way there: plain HTTP hits the wall, a session is
    // saved for the site, so the browser is tried.
    let out = sb
        .run(&["fetch", &private, "--allow-private", "--no-cache"])
        .await;
    show("3. saved profile, fetch (auto)", &out);
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let v = json(&out);
    assert_eq!(v["method"], "browser");
    assert!(v["warnings"].to_string().contains("login wall"));

    let out = sb.run(&["check-login", &private, "--allow-private"]).await;
    show("3. saved profile, check-login", &out);
    assert_eq!(code(&out), 0, "{}", stdout(&out));
    assert!(stdout(&out).contains(": logged in"), "{}", stdout(&out));
    let out = sb
        .run(&["check-login", &private, "--allow-private", "--json"])
        .await;
    assert_eq!(code(&out), 0);
    let v = json(&out);
    assert_eq!(v["state"], "logged_in");
    assert_eq!(v["profile"], "default");
    assert_eq!(v["profile_exists"], true);

    // The session belongs to that profile only.
    let out = sb
        .run(&[
            "fetch",
            &private,
            "--browser",
            "--allow-private",
            "--no-cache",
            "--profile",
            "other",
        ])
        .await;
    show("4. another profile, fetch --browser", &out);
    assert_eq!(code(&out), 5);
    let out = sb
        .run(&[
            "check-login",
            &private,
            "--allow-private",
            "--profile",
            "other",
        ])
        .await;
    assert_eq!(code(&out), 5);
}

/// A post on X, through the adapter: a local server plays x.com and X's
/// embed service.
#[tokio::test(flavor = "multi_thread")]
async fn a_post_on_x_is_fetched_through_its_adapter() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    const POST_URL: &str = "https://x.com/ada_example/status/1867998500877242593";
    const REFUSED_URL: &str = "https://x.com/ada_example/status/1868000000000000001";
    const UNKNOWN_URL: &str = "https://x.com/ada_example/status/1868000000000000002";
    let server = MockServer::start().await;
    // The embed service knows the post whose page is refused below.
    Mock::given(path("/oembed"))
        .and(query_param("url", REFUSED_URL))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(
                include_str!("../../scrapr-core/tests/fixtures/x/embed.json")
                    .replace("1867998500877242593", "1868000000000000001"),
                "application/json; charset=utf-8",
            ),
        )
        .mount(&server)
        .await;
    Mock::given(path("/ada_example/status/1868000000000000002"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&server)
        .await;
    Mock::given(path("/ada_example/status/1867998500877242593"))
        .respond_with(html(include_str!(
            "../../scrapr-core/tests/fixtures/x/post_2026.html"
        )))
        .mount(&server)
        .await;
    // What x.com answered the headless browser with on 2026-12-20.
    Mock::given(path("/ada_example/status/1868000000000000001"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&server)
        .await;
    // Nobody is logged in here: the home timeline sends them to log in.
    Mock::given(path("/home"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/i/flow/login"))
        .mount(&server)
        .await;
    Mock::given(path("/i/flow/login"))
        .respond_with(html(
            r#"<html><head><title>Log in to X</title></head><body><h1>Sign in to X</h1>
               <input autocomplete="username" name="text"></body></html>"#,
        ))
        .mount(&server)
        .await;
    let sb = Sandbox::new();
    std::fs::write(
        sb.path("scrapr.toml"),
        format!(
            "allow_private = true\n\n[rate_limit]\ndefault_rps = 0\n\n[x]\nbase_url = \"{0}\"\n\
             embed_url = \"{0}/oembed\"\n",
            server.uri()
        ),
    )
    .unwrap();

    let out = sb.run(&["fetch", POST_URL, "--no-cache"]).await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let v = json(&out);
    assert_schema(&v);
    assert_eq!(v["status"], "ok");
    assert_eq!(v["adapter"], "x");
    assert_eq!(v["method"], "browser");
    assert_eq!(v["final_url"], POST_URL);
    assert_eq!(v["data"]["post"]["author_handle"], "ada_example");
    assert_eq!(v["data"]["replies"].as_array().unwrap().len(), 3);
    assert!(
        v["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap().starts_with("x_best_effort:")),
        "{v}"
    );

    // As Markdown, with the number of replies capped.
    let out = sb
        .run(&["fetch", POST_URL, "--no-cache", "-f", "md", "--limit", "1"])
        .await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let md = stdout(&out);
    assert!(
        md.contains("# Post by Ada Example 🌊 (@ada_example)"),
        "{md}"
    );
    assert!(md.contains("## Replies (1 of 42 shown)"), "{md}");
    assert!(!md.contains("datos históricos"), "{md}");

    // The page is refused: the post alone comes from the embed service,
    // and the result says so.
    let out = sb.run(&["fetch", REFUSED_URL, "--no-cache"]).await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let v = json(&out);
    assert_schema(&v);
    assert_eq!(v["status"], "ok");
    assert_eq!(v["adapter"], "x");
    assert_eq!(v["method"], "static");
    assert_eq!(v["final_url"], REFUSED_URL);
    assert_eq!(v["data"]["source"], "embed");
    assert!(
        v["text"]
            .as_str()
            .unwrap()
            .contains("The tide tables for the harbour are finally machine readable."),
        "{v}"
    );
    let warnings: Vec<&str> = v["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|w| w.as_str())
        .collect();
    assert!(
        warnings
            .iter()
            .any(|w| w.starts_with("x_page_unread: x.com refused the headless browser (HTTP 403)")),
        "{warnings:?}"
    );
    assert!(
        warnings.iter().any(|w| w.starts_with("x_embed_only:")),
        "{warnings:?}"
    );

    // `--browser` asks for the page and nothing else: the refusal, with
    // exit code 4.
    let out = sb
        .run(&["fetch", REFUSED_URL, "--no-cache", "--browser"])
        .await;
    assert_eq!(code(&out), 4, "{}", stderr(&out));
    let v = json(&out);
    assert_schema(&v);
    assert_eq!(v["status"], "blocked");
    assert_eq!(v["http_status"], 403);
    assert_eq!(v["adapter"], "x");
    assert_eq!(v["method"], "browser");
    assert!(
        v["error"]
            .as_str()
            .unwrap()
            .contains("refused the headless browser (HTTP 403)"),
        "{v}"
    );

    // `--static` asks the embed service and nothing else.
    let out = sb
        .run(&["fetch", REFUSED_URL, "--no-cache", "--static", "-f", "text"])
        .await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(
        stdout(&out).starts_with("Post by Ada Example 🌊 (@ada_example)\n2024-12-14"),
        "{}",
        stdout(&out)
    );

    // Refused by x.com and unknown to the embed service: blocked, and the
    // error says both.
    let out = sb.run(&["fetch", UNKNOWN_URL, "--no-cache"]).await;
    assert_eq!(code(&out), 4, "{}", stderr(&out));
    let v = json(&out);
    assert_schema(&v);
    assert_eq!(v["status"], "blocked");
    let error = v["error"].as_str().unwrap();
    assert!(
        error.contains("refused the headless browser (HTTP 403)")
            && error.contains("embed service has no such post either"),
        "{error}"
    );

    // No saved login for x: `check-login` says so (exit code 5).
    let out = sb.run(&["check-login", "x"]).await;
    assert_eq!(code(&out), 5, "{}", stderr(&out));
    assert!(
        stdout(&out).starts_with("x: not logged in"),
        "{}",
        stdout(&out)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn check_login_without_a_profile_says_how_to_log_in() {
    // No browser is needed (or started) when there is no profile yet.
    let sb = Sandbox::new();
    for site in ["reddit", "x", "youtube"] {
        let out = sb.run(&["check-login", site]).await;
        assert_eq!(code(&out), 5, "{site}: {}", stderr(&out));
        let text = stdout(&out);
        assert!(
            text.starts_with(&format!("{site}: not logged in")),
            "{text}"
        );
        assert!(text.contains(&format!("scrapr login {site}")), "{text}");
    }
    let out = sb.run(&["check-login", "reddit", "--json"]).await;
    assert_eq!(code(&out), 5);
    let v = json(&out);
    assert_eq!(v["site"], "reddit");
    assert_eq!(v["state"], "logged_out");
    assert_eq!(v["profile_exists"], false);
    assert!(v["account"].is_null());
    assert!(!sb.path("profiles").exists(), "checking creates nothing");
}

#[tokio::test(flavor = "multi_thread")]
async fn login_refuses_bad_targets_before_opening_a_window() {
    let sb = Sandbox::new();
    let out = sb.run(&["login", "ftp://example.com/"]).await;
    assert_eq!(code(&out), 2, "{}", stderr(&out));

    // A private address needs --allow-private, like any fetch.
    let out = sb.run(&["login", "http://127.0.0.1:9/login"]).await;
    assert_eq!(code(&out), 1, "{}", stderr(&out));
    assert!(stderr(&out).contains("SSRF guard"), "{}", stderr(&out));
    assert!(!sb.path("profiles").exists());

    let out = sb.run(&["login", "reddit", "--profile", "../escape"]).await;
    assert_eq!(code(&out), 1, "{}", stderr(&out));
    assert!(!sb.path("profiles").exists());
}

/// The real `scrapr login` flow, end to end, with a visible window.
///
/// A person logging in is replaced by a local page that starts a session
/// when it is opened. Nothing is typed anywhere.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "opens a visible Chrome window for a few seconds"]
async fn the_login_window_saves_a_session_that_headless_fetches_reuse() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let server = login_site().await;
    let sb = Sandbox::new();
    let private = format!("{}/private", server.uri());
    let start_session = format!("{}/session/start", server.uri());

    let out = sb
        .run(&[
            "fetch",
            &private,
            "--browser",
            "--allow-private",
            "--no-cache",
        ])
        .await;
    assert_eq!(code(&out), 5, "before login: {}", stderr(&out));

    // The headed window opens on the "login" page and closes after 6 s.
    let out = sb
        .run(&[
            "login",
            &start_session,
            "--close-after",
            "6",
            "--allow-private",
        ])
        .await;
    println!("--- scrapr login: exit {} ---", code(&out));
    println!("{}", stderr(&out));
    println!("{}", stdout(&out));
    assert!(sb.path("profiles/default").is_dir(), "profile dir created");
    let sites = std::fs::read_to_string(sb.path("profiles/default.sites")).unwrap();
    assert!(sites.contains("127.0.0.1"), "{sites}");

    // A separate, headless run reuses the session the window left behind.
    let out = sb
        .run(&["fetch", &private, "--allow-private", "--no-cache"])
        .await;
    println!("--- scrapr fetch /private: exit {} ---", code(&out));
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let v = json(&out);
    assert_eq!(v["status"], "ok");
    assert_eq!(v["method"], "browser");
    assert!(
        v["text"]
            .as_str()
            .unwrap()
            .contains("MEMBERS-ONLY-CONTENT.")
    );

    let out = sb.run(&["check-login", &private, "--allow-private"]).await;
    println!("--- scrapr check-login: exit {} ---", code(&out));
    println!("{}", stdout(&out));
    assert_eq!(code(&out), 0);
}
