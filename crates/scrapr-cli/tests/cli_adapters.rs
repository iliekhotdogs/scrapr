//! `scrapr fetch` on Reddit and YouTube addresses: the real binary, with
//! local servers playing Reddit and this test binary playing yt-dlp.
//!
//! The test target has its own `main` (`harness = false`): started with
//! yt-dlp's arguments it answers as the fake yt-dlp of the core tests.
//! Nothing here touches the network.

mod common;

use common::fake_yt_dlp as fake;
use common::{Sandbox, assert_schema, code, json, stderr, stdout};
use libtest_mimic::{Arguments, Trial};
use std::future::Future;
use std::process::{ExitCode, Output};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const THREAD_FIXTURE: &str = include_str!("../../scrapr-core/tests/fixtures/reddit/thread.json");
const THREAD_URL: &str = "https://www.reddit.com/r/rust/comments/1abc2de/what_is_the_practical_difference_between_boxdyn/";
const THREAD_JSON: &str =
    "/r/rust/comments/1abc2de/what_is_the_practical_difference_between_boxdyn/.json";

fn block_on<F: Future<Output = ()>>(test: F) {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(test);
}

macro_rules! trials {
    ($($name:ident),* $(,)?) => {
        vec![$(Trial::test(stringify!($name), || {
            block_on($name());
            Ok(())
        })),*]
    };
}

fn main() -> ExitCode {
    if fake::is_invocation() {
        return fake::run();
    }
    let args = Arguments::from_args();
    let tests = trials![
        a_reddit_thread_is_fetched_through_the_json_adapter,
        a_reddit_refusal_exits_with_login_required,
        a_youtube_video_is_fetched_as_a_transcript,
        youtube_options_reach_yt_dlp,
        youtube_failures_have_their_exit_codes,
        config_check_reports_the_tools,
    ];
    libtest_mimic::run(&args, tests).exit_code()
}

/// A sandbox whose config points the Reddit adapter at local servers.
async fn reddit_sandbox() -> (Sandbox, MockServer, MockServer) {
    let public = MockServer::start().await;
    let old = MockServer::start().await;
    let sb = Sandbox::new();
    std::fs::write(
        sb.path("scrapr.toml"),
        format!(
            "allow_private = true\nretries = 0\n\n[rate_limit]\ndefault_rps = 0\n\n\
             [reddit]\npublic_base = \"{}\"\nsession_base = \"{}\"\n",
            public.uri(),
            old.uri()
        ),
    )
    .unwrap();
    (sb, public, old)
}

/// Run scrapr with this test binary as its yt-dlp.
async fn run_with_fake_yt_dlp(sb: &Sandbox, args: &[&str]) -> Output {
    sb.command()
        .env(
            "SCRAPR_YT_DLP",
            std::env::current_exe().expect("test binary"),
        )
        .args(args)
        .output()
        .await
        .expect("scrapr binary runs")
}

fn watch(id: &str) -> String {
    format!("https://www.youtube.com/watch?v={id}")
}

async fn a_reddit_thread_is_fetched_through_the_json_adapter() {
    let (sb, public, old) = reddit_sandbox().await;
    Mock::given(method("GET"))
        .and(path(THREAD_JSON))
        .respond_with(ResponseTemplate::new(200).set_body_raw(THREAD_FIXTURE, "application/json"))
        .mount(&public)
        .await;

    let out = sb.run(&["fetch", THREAD_URL, "--no-cache"]).await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let v = json(&out);
    assert_schema(&v);
    assert_eq!(v["status"], "ok");
    assert_eq!(v["method"], "reddit_json");
    assert_eq!(v["adapter"], "reddit");
    assert_eq!(v["final_url"], THREAD_URL);
    assert_eq!(v["data"]["kind"], "thread");
    let comments = v["data"]["comments"].as_array().expect("comments");
    let depths: Vec<u64> = comments
        .iter()
        .filter_map(|c| c["depth"].as_u64())
        .collect();
    assert_eq!(depths, [0, 0, 1, 2, 1, 0], "the comment tree, flattened");
    for c in comments {
        for key in ["author", "score", "created", "permalink", "body"] {
            assert!(c.get(key).is_some(), "comment without `{key}`: {c}");
        }
    }

    // The readable forms, and the item limit.
    let out = sb
        .run(&[
            "fetch",
            THREAD_URL,
            "--no-cache",
            "-f",
            "markdown",
            "--limit",
            "5",
        ])
        .await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let md = stdout(&out);
    assert!(
        md.starts_with("# What is the practical difference between Box<dyn Trait>"),
        "{md}"
    );
    assert!(md.contains("trait_wizard"), "{md}");
    let out = sb
        .run(&["fetch", THREAD_URL, "--no-cache", "-f", "text"])
        .await;
    assert!(stdout(&out).contains("Is one of them slower?"));

    let asked = public.received_requests().await.unwrap();
    assert_eq!(asked.len(), 3);
    let limit = |i: usize| {
        asked[i]
            .url
            .query_pairs()
            .find(|(k, _)| k == "limit")
            .map(|(_, v)| v.into_owned())
    };
    assert_eq!(limit(0).as_deref(), Some("200"));
    assert_eq!(limit(1).as_deref(), Some("5"));
    assert!(old.received_requests().await.unwrap().is_empty());
}

async fn a_reddit_refusal_exits_with_login_required() {
    let (sb, public, old) = reddit_sandbox().await;
    Mock::given(method("GET"))
        .and(path(THREAD_JSON))
        .respond_with(ResponseTemplate::new(403).set_body_raw(
            "<html><body>You've been blocked by network security.</body></html>",
            "text/html",
        ))
        .mount(&public)
        .await;
    Mock::given(method("GET"))
        .and(path(THREAD_JSON))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/login/?reason=lor2"))
        .mount(&old)
        .await;
    Mock::given(method("GET"))
        .and(path("/login/"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw("<html>Welcome to Reddit</html>", "text/html"),
        )
        .mount(&old)
        .await;

    let out = sb.run(&["fetch", THREAD_URL, "--no-cache"]).await;
    assert_eq!(code(&out), 5, "{}", stderr(&out));
    let v = json(&out);
    assert_schema(&v);
    assert_eq!(v["status"], "login_required");
    assert_eq!(v["adapter"], "reddit");
    assert!(
        v["error"]
            .as_str()
            .is_some_and(|e| e.contains("scrapr login reddit")),
        "{v}"
    );

    // In a text format there is nothing to print: the reason goes to
    // stderr, the exit code says what happened.
    let out = sb
        .run(&["fetch", THREAD_URL, "--no-cache", "-f", "text"])
        .await;
    assert_eq!(code(&out), 5);
    assert_eq!(stdout(&out), "");
    assert!(
        stderr(&out).contains("scrapr login reddit"),
        "{}",
        stderr(&out)
    );
}

async fn a_youtube_video_is_fetched_as_a_transcript() {
    let sb = Sandbox::new();
    let out = run_with_fake_yt_dlp(
        &sb,
        &["fetch", &format!("https://youtu.be/{}", fake::CAPTIONED)],
    )
    .await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let v = json(&out);
    assert_schema(&v);
    assert_eq!(v["status"], "ok");
    assert_eq!(v["method"], "yt_dlp");
    assert_eq!(v["adapter"], "youtube");
    assert_eq!(v["final_url"], watch(fake::CAPTIONED));
    assert_eq!(v["title"], "Me at the zoo");
    assert_eq!(v["data"]["transcript"]["language"], "en");
    assert_eq!(v["data"]["transcript"]["kind"], "manual");
    let segments = v["data"]["transcript"]["segments"]
        .as_array()
        .expect("segments");
    assert!(!segments.is_empty());
    assert!(segments[0]["start"].is_number() && segments[0]["text"].is_string());

    // The same again comes from the cache.
    let out = run_with_fake_yt_dlp(
        &sb,
        &["fetch", &format!("https://youtu.be/{}", fake::CAPTIONED)],
    )
    .await;
    assert_eq!(json(&out)["cached"], true);
    assert_eq!(fake::logged_runs(sb.home.path()).len(), 2);

    let out = run_with_fake_yt_dlp(
        &sb,
        &["fetch", &watch(fake::CAPTIONED), "-f", "text", "--no-cache"],
    )
    .await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert!(
        stdout(&out).contains("in front of the elephants"),
        "{}",
        stdout(&out)
    );
}

async fn youtube_options_reach_yt_dlp() {
    let sb = Sandbox::new();
    let out = run_with_fake_yt_dlp(
        &sb,
        &[
            "fetch",
            &watch(fake::CAPTIONED),
            "--no-cache",
            "--lang",
            "de",
            "--comments",
            "--limit",
            "2",
        ],
    )
    .await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let v = json(&out);
    assert_eq!(v["data"]["transcript"]["language"], "de");
    assert_eq!(v["data"]["comments"].as_array().map(Vec::len), Some(2));
    let runs = fake::logged_runs(sb.home.path());
    assert_eq!(
        runs[0].value_of("--extractor-args"),
        Some("youtube:max_comments=2,all,0,0;comment_sort=top")
    );
    assert_eq!(runs[1].value_of("--sub-langs"), Some("de"));

    // A language code that is not one is a usage error before anything runs.
    let out = run_with_fake_yt_dlp(
        &sb,
        &[
            "fetch",
            &watch(fake::CAPTIONED),
            "--no-cache",
            "--lang",
            "en,de",
        ],
    )
    .await;
    assert_eq!(code(&out), 1, "{}", stderr(&out));
    assert_eq!(json(&out)["status"], "error");
    assert_eq!(fake::logged_runs(sb.home.path()).len(), 2);
}

async fn youtube_failures_have_their_exit_codes() {
    let sb = Sandbox::new();
    std::fs::write(sb.path("scrapr.toml"), "[youtube]\ntimeout_secs = 1\n").unwrap();
    for (id, exit, status) in [
        (fake::GONE, 3, "not_found"),
        (fake::BOT_CHECK, 4, "blocked"),
        (fake::PRIVATE, 5, "login_required"),
        (fake::SLOW, 6, "timeout"),
        (fake::GARBAGE, 1, "error"),
    ] {
        let out = run_with_fake_yt_dlp(&sb, &["fetch", &watch(id), "--no-cache"]).await;
        assert_eq!(code(&out), exit, "{id}: {}", stderr(&out));
        let v = json(&out);
        assert_schema(&v);
        assert_eq!(v["status"], status, "{id}");
        assert_eq!(v["adapter"], "youtube", "{id}");
    }

    // No yt-dlp at all: an error that says what to do.
    let missing = sb.path("no-such-yt-dlp.exe");
    std::fs::write(
        sb.path("scrapr.toml"),
        format!(
            "[youtube]\nyt_dlp_path = '{}'\n",
            missing.display().to_string().replace('\'', "")
        ),
    )
    .unwrap();
    let out = sb
        .run(&["fetch", &watch(fake::CAPTIONED), "--no-cache"])
        .await;
    assert_eq!(code(&out), 1);
    assert!(
        json(&out)["error"]
            .as_str()
            .is_some_and(|e| e.starts_with("yt-dlp was not found")),
        "{}",
        stdout(&out)
    );
}

async fn config_check_reports_the_tools() {
    let sb = Sandbox::new();
    let out = run_with_fake_yt_dlp(&sb, &["config", "check"]).await;
    let said = format!("{}{}", stdout(&out), stderr(&out));
    let me = std::env::current_exe().expect("test binary");
    assert!(
        said.contains(&me.display().to_string()),
        "the yt-dlp in use is named: {said}"
    );
}
