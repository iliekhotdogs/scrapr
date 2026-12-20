//! End-to-end tests of `scrapr fetch` and `scrapr config`: the real binary
//! against a local mock server.

mod common;

use common::{Sandbox, article_html, assert_schema, code, json, stderr, stdout};
use std::time::Duration;
use wiremock::matchers::{header_regex, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn html(body: impl Into<String>) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.into(), "text/html; charset=utf-8")
}

async fn site() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(path("/article"))
        .respond_with(html(article_html("CLI Test Page", "CLI-MARKER.")))
        .mount(&server)
        .await;
    Mock::given(path("/shop"))
        .respond_with(html(
            r#"<html><head><title>Shop</title></head><body><h1>Shop</h1>
            <div class="item"><a href="/p/1">Widget</a> <span class="price">$4.50</span></div>
            <div class="item"><a href="/p/2">Gadget</a> <span class="price">$12.00</span></div>
            </body></html>"#,
        ))
        .mount(&server)
        .await;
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
               </form></body></html>"#,
        ))
        .mount(&server)
        .await;
    Mock::given(path("/forbidden"))
        .respond_with(ResponseTemplate::new(403).set_body_string("Access denied"))
        .mount(&server)
        .await;
    Mock::given(path("/slow"))
        .respond_with(html("<p>late</p>").set_delay(Duration::from_secs(8)))
        .mount(&server)
        .await;
    server
}

#[tokio::test(flavor = "multi_thread")]
async fn fetch_prints_the_result_schema_and_exits_zero() {
    let server = site().await;
    let sb = Sandbox::new();
    let url = format!("{}/article", server.uri());
    let out = sb.run(&["fetch", &url, "--allow-private"]).await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let v = json(&out);
    assert_schema(&v);
    assert_eq!(v["status"], "ok");
    assert_eq!(v["method"], "static");
    assert_eq!(v["adapter"], "generic");
    assert_eq!(v["http_status"], 200);
    assert_eq!(v["url"], url);
    assert_eq!(v["final_url"], url);
    assert_eq!(v["title"], "CLI Test Page");
    assert_eq!(v["cached"], false);
    assert!(v["text"].as_str().unwrap().contains("CLI-MARKER."));
    assert!(v.get("html").is_none(), "html is opt-in");
    // pretty-printed by default
    assert!(stdout(&out).contains("\n  \"status\": \"ok\""));
    // nothing but the result on stdout, nothing at all on stderr
    assert_eq!(stderr(&out), "");
}

#[tokio::test(flavor = "multi_thread")]
async fn content_formats_print_only_the_content() {
    let server = site().await;
    let sb = Sandbox::new();
    let url = format!("{}/article", server.uri());

    let md = sb
        .run(&["fetch", &url, "--allow-private", "-f", "markdown"])
        .await;
    assert_eq!(code(&md), 0, "{}", stderr(&md));
    assert!(
        stdout(&md).starts_with("# CLI Test Page"),
        "{}",
        stdout(&md)
    );
    assert!(stdout(&md).contains("[the next page]("));

    let text = sb
        .run(&["fetch", &url, "--allow-private", "--format", "text"])
        .await;
    assert_eq!(code(&text), 0);
    assert!(stdout(&text).contains("CLI-MARKER."));
    assert!(!stdout(&text).contains("<p>"));

    let raw = sb
        .run(&["fetch", &url, "--allow-private", "-f", "html"])
        .await;
    assert_eq!(code(&raw), 0);
    assert!(stdout(&raw).contains("<article>"));

    let compact = sb
        .run(&["fetch", &url, "--allow-private", "--compact"])
        .await;
    assert_eq!(stdout(&compact).trim_end().lines().count(), 1);
    assert_schema(&json(&compact));
}

#[tokio::test(flavor = "multi_thread")]
async fn failures_have_distinct_statuses_and_exit_codes() {
    let server = site().await;
    let sb = Sandbox::new();

    // 404 -> not_found, exit 3
    let out = sb
        .run(&[
            "fetch",
            &format!("{}/nope", server.uri()),
            "--allow-private",
        ])
        .await;
    assert_eq!(code(&out), 3);
    let v = json(&out);
    assert_schema(&v);
    assert_eq!(v["status"], "not_found");
    assert_eq!(v["http_status"], 404);

    // 403 -> blocked, exit 4
    let out = sb
        .run(&[
            "fetch",
            &format!("{}/forbidden", server.uri()),
            "--allow-private",
        ])
        .await;
    assert_eq!(code(&out), 4);
    let v = json(&out);
    assert_schema(&v);
    assert_eq!(v["status"], "blocked");

    // login wall -> login_required, exit 5
    let out = sb
        .run(&[
            "fetch",
            &format!("{}/private", server.uri()),
            "--allow-private",
            "--static",
            "--rate",
            "0",
        ])
        .await;
    assert_eq!(code(&out), 5);
    let v = json(&out);
    assert_schema(&v);
    assert_eq!(v["status"], "login_required");
    assert!(!stdout(&out).contains("MEMBERS-ONLY-CONTENT"));

    // timeout -> exit 6
    let out = sb
        .run(&[
            "fetch",
            &format!("{}/slow", server.uri()),
            "--allow-private",
            "--timeout",
            "1",
        ])
        .await;
    assert_eq!(code(&out), 6);
    let v = json(&out);
    assert_schema(&v);
    assert_eq!(v["status"], "timeout");

    // SSRF guard (no --allow-private) -> error, exit 1, and no request made
    let before = server.received_requests().await.unwrap().len();
    let out = sb
        .run(&["fetch", &format!("{}/article", server.uri())])
        .await;
    assert_eq!(code(&out), 1);
    let v = json(&out);
    assert_schema(&v);
    assert_eq!(v["status"], "error");
    assert!(v["error"].as_str().unwrap().contains("SSRF guard"));
    assert_eq!(server.received_requests().await.unwrap().len(), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_fetch_prints_no_content_in_text_formats() {
    let server = site().await;
    let sb = Sandbox::new();
    let out = sb
        .run(&[
            "fetch",
            &format!("{}/private", server.uri()),
            "--allow-private",
            "--static",
            "--rate",
            "0",
            "-f",
            "text",
        ])
        .await;
    assert_eq!(code(&out), 5);
    assert_eq!(stdout(&out), "", "a login wall must not print as content");
    assert!(stderr(&out).contains("login_required"), "{}", stderr(&out));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cookie_file_gets_past_the_login_wall() {
    let server = site().await;
    let sb = Sandbox::new();
    let url = format!("{}/private", server.uri());
    let cookie_value = "valid";
    let cookies = sb.path("cookies.txt");
    std::fs::write(
        &cookies,
        format!(
            "# Netscape HTTP Cookie File\n127.0.0.1\tFALSE\t/\tFALSE\t4102444800\tsession\t{cookie_value}\n"
        ),
    )
    .unwrap();
    let out = sb
        .run(&[
            "fetch",
            &url,
            "--allow-private",
            "--static",
            "--cookies",
            cookies.to_str().unwrap(),
            "-vv",
        ])
        .await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let v = json(&out);
    assert_schema(&v);
    assert_eq!(v["status"], "ok");
    assert!(
        v["text"]
            .as_str()
            .unwrap()
            .contains("MEMBERS-ONLY-CONTENT.")
    );
    // Even at debug verbosity the cookie never reaches the logs.
    assert!(
        !stderr(&out).contains("session=valid") && !stderr(&out).contains("\tvalid"),
        "cookie value leaked into the log:\n{}",
        stderr(&out)
    );

    // A missing cookie file is a setup error, not a silent logged-out fetch.
    let out = sb
        .run(&[
            "fetch",
            &url,
            "--allow-private",
            "--cookies",
            sb.path("absent.txt").to_str().unwrap(),
        ])
        .await;
    assert_eq!(code(&out), 1);
    assert!(
        stderr(&out).contains("cookie file error"),
        "{}",
        stderr(&out)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn selectors_and_csv_output() {
    let server = site().await;
    let sb = Sandbox::new();
    let url = format!("{}/shop", server.uri());

    let out = sb
        .run(&["fetch", &url, "--allow-private", "--select", ".price"])
        .await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let v = json(&out);
    assert_eq!(
        v["data"]["selections"][0]["matches"],
        serde_json::json!(["$4.50", "$12.00"])
    );

    let out = sb
        .run(&[
            "fetch",
            &url,
            "--allow-private",
            "--select",
            ".item a",
            "--attr",
            "href",
            "-f",
            "csv",
        ])
        .await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let expected = format!(
        "selector,index,value\n.item a,0,{0}/p/1\n.item a,1,{0}/p/2\n",
        server.uri()
    );
    assert_eq!(stdout(&out).replace("\r\n", "\n"), expected);

    // A bad selector is a usage error and makes no request.
    let before = server.received_requests().await.unwrap().len();
    let out = sb
        .run(&["fetch", &url, "--allow-private", "--select", "div["])
        .await;
    assert_eq!(code(&out), 2);
    assert!(
        stderr(&out).contains("invalid CSS selector"),
        "{}",
        stderr(&out)
    );
    assert_eq!(server.received_requests().await.unwrap().len(), before);
}

#[tokio::test(flavor = "multi_thread")]
async fn named_selectors_come_from_the_config_file() {
    let server = site().await;
    let sb = Sandbox::new();
    std::fs::write(
        sb.path("scrapr.toml"),
        "allow_private = true\n\n[selectors.price]\ncss = \".price\"\n\n[selectors.link]\ncss = \".item a\"\nattr = \"href\"\n",
    )
    .unwrap();
    let url = format!("{}/shop", server.uri());
    let out = sb
        .run(&["fetch", &url, "--selector", "price", "--selector", "link"])
        .await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let v = json(&out);
    assert_eq!(v["data"]["selections"][0]["name"], "price");
    assert_eq!(
        v["data"]["selections"][0]["matches"],
        serde_json::json!(["$4.50", "$12.00"])
    );
    assert_eq!(v["data"]["selections"][1]["count"], 2);

    let out = sb.run(&["fetch", &url, "--selector", "nope"]).await;
    assert_eq!(code(&out), 2);
    assert!(stderr(&out).contains("no selector named `nope`"));
}

#[tokio::test(flavor = "multi_thread")]
async fn output_can_go_to_a_file() {
    let server = site().await;
    let sb = Sandbox::new();
    let target = sb.path("out").join("page.md");
    let out = sb
        .run(&[
            "fetch",
            &format!("{}/article", server.uri()),
            "--allow-private",
            "-f",
            "md",
            "-o",
            target.to_str().unwrap(),
        ])
        .await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert_eq!(stdout(&out), "");
    let written = std::fs::read_to_string(&target).unwrap();
    assert!(written.starts_with("# CLI Test Page"));
    assert!(written.ends_with('\n'));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_cache_persists_between_runs() {
    let server = site().await;
    let sb = Sandbox::new();
    let url = format!("{}/article", server.uri());

    let first = json(&sb.run(&["fetch", &url, "--allow-private"]).await);
    assert_eq!(first["cached"], false);
    let second = json(&sb.run(&["fetch", &url, "--allow-private"]).await);
    assert_eq!(second["cached"], true);
    assert_eq!(second["content_hash"], first["content_hash"]);
    assert_eq!(second["fetched_at"], first["fetched_at"]);
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    assert!(sb.path("cache.db").is_file());

    let third = json(
        &sb.run(&["fetch", &url, "--allow-private", "--no-cache"])
            .await,
    );
    assert_eq!(third["cached"], false);
    assert_eq!(server.received_requests().await.unwrap().len(), 2);

    // --ttl 0 means "do not store"
    let sb2 = Sandbox::new();
    json(
        &sb2.run(&["fetch", &url, "--allow-private", "--ttl", "0"])
            .await,
    );
    let again = json(
        &sb2.run(&["fetch", &url, "--allow-private", "--ttl", "0"])
            .await,
    );
    assert_eq!(again["cached"], false);
}

#[tokio::test(flavor = "multi_thread")]
async fn config_commands_work() {
    let sb = Sandbox::new();

    let out = sb.run(&["config", "path"]).await;
    assert_eq!(code(&out), 0);
    let text = stdout(&out);
    assert!(text.contains("not present, using defaults"), "{text}");
    assert!(text.contains("cache.db"));
    assert!(text.contains("profiles"));

    let out = sb.run(&["config", "show"]).await;
    assert_eq!(code(&out), 0);
    let text = stdout(&out);
    assert!(text.contains("# source: built-in defaults"), "{text}");
    assert!(text.contains("personal research tool"), "{text}");
    assert!(text.contains("default_rps = 1.0"), "{text}");
    assert!(text.contains("allow_private = false"), "{text}");

    let out = sb.run(&["config", "init"]).await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(sb.path("scrapr.toml").is_file());
    // the template itself is a valid config
    let out = sb.run(&["config", "show"]).await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(stdout(&out).contains("scrapr.toml"));
    // and is not overwritten by accident
    let out = sb.run(&["config", "init"]).await;
    assert_eq!(code(&out), 1);
    assert!(stderr(&out).contains("already exists"));
    let out = sb.run(&["config", "init", "--force"]).await;
    assert_eq!(code(&out), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn config_show_redacts_credentials() {
    let sb = Sandbox::new();
    std::fs::write(
        sb.path("scrapr.toml"),
        "proxy = \"http://alice:hunter2@proxy.example:8080\"\n\n[headers]\nAuthorization = \"Bearer abc123\"\nX-Plain = \"visible\"\n",
    )
    .unwrap();
    let out = sb.run(&["config", "show"]).await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let text = stdout(&out);
    assert!(!text.contains("hunter2"), "{text}");
    assert!(!text.contains("abc123"), "{text}");
    assert!(text.contains("visible"), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
async fn bad_input_is_reported_clearly() {
    let sb = Sandbox::new();

    // unknown flag: clap usage error
    let out = sb.run(&["fetch", "example.com", "--frobnicate"]).await;
    assert_eq!(code(&out), 2);

    // no subcommand
    let out = sb.run(&[]).await;
    assert_eq!(code(&out), 2);

    // a broken config file names the file and the problem
    std::fs::write(sb.path("scrapr.toml"), "timeout_secs = \"soon\"\n").unwrap();
    let out = sb.run(&["config", "show"]).await;
    assert_eq!(code(&out), 1);
    assert!(stderr(&out).contains("scrapr.toml"), "{}", stderr(&out));

    // unknown keys are rejected rather than silently ignored
    std::fs::write(sb.path("scrapr.toml"), "user_agnet = \"typo\"\n").unwrap();
    let out = sb.run(&["config", "show"]).await;
    assert_eq!(code(&out), 1);
    assert!(stderr(&out).contains("user_agnet"), "{}", stderr(&out));
}

#[tokio::test(flavor = "multi_thread")]
async fn version_and_help_are_available() {
    let sb = Sandbox::new();
    let out = sb.run(&["--version"]).await;
    assert_eq!(code(&out), 0);
    assert!(stdout(&out).starts_with("scrapr "));
    let out = sb.run(&["--help"]).await;
    assert_eq!(code(&out), 0);
    let help = stdout(&out);
    assert!(help.contains("fetch"));
    assert!(help.contains("Exit codes"));
    assert!(help.contains("untrusted"));
}
