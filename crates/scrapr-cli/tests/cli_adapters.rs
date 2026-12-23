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
use wiremock::matchers::{method, path, path_regex};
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
        a_swarm_run_leaves_youtube_alone_after_a_429,
        what_youtube_forbids_visitors_is_asked_for_with_the_login,
        a_swarm_run_leaves_reddit_alone_once_it_refuses_the_login,
        a_swarm_run_asks_for_broken_captions_again,
        a_swarm_run_counts_the_tries_for_reddit_too,
        a_swarm_run_asks_reddit_as_a_visitor_only_until_it_refuses,
        a_swarm_run_asks_youtube_as_a_visitor_only_until_it_refuses,
        a_private_community_does_not_stop_a_swarm_run,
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

async fn a_private_community_does_not_stop_a_swarm_run() {
    let (sb, public, _old) = reddit_sandbox().await;
    Mock::given(path("/r/hidden/.json"))
        .respond_with(ResponseTemplate::new(403).set_body_raw(
            r#"{"reason":"private","message":"Forbidden","error":403}"#,
            "application/json",
        ))
        .mount(&public)
        .await;
    Mock::given(path_regex("^/r/rust/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(THREAD_FIXTURE, "application/json"))
        .mount(&public)
        .await;
    let args = ["swarm", "run", "--wait", "--workers", "1", "--rate", "20"];
    let urls = ["https://www.reddit.com/r/hidden/", THREAD_URL];
    let v = json(&sb.run(&[&args[..], &urls].concat()).await);
    assert_eq!((&v["state"], &v["ok"]), (&"done".into(), &1.into()), "{v}");
    assert_eq!(v["failed"], 1, "{v}");
}

async fn a_swarm_run_counts_the_tries_for_reddit_too() {
    let (sb, public, old) = reddit_sandbox().await;
    let config = std::fs::read_to_string(sb.path("scrapr.toml")).unwrap();
    let config = config.replace("retries = 0", "retries = 2");
    std::fs::write(sb.path("scrapr.toml"), config).unwrap();
    for server in [&public, &old] {
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(503))
            .mount(server)
            .await;
    }
    let args = ["swarm", "run", "--wait", "--rate", "20", "--attempts", "1"];
    let v = json(&sb.run(&[&args[..], &[THREAD_URL]].concat()).await);
    assert_eq!(v["failed"], 1, "{v}");
    for server in [public, old] {
        let asked = server.received_requests().await.unwrap().len();
        assert!(asked <= 1, "{asked} requests for one try");
    }
}

async fn a_swarm_run_asks_reddit_as_a_visitor_only_until_it_refuses() {
    for login in [false, true] {
        let (sb, public, old) = reddit_sandbox().await;
        let config = std::fs::read_to_string(sb.path("scrapr.toml")).unwrap();
        // Slow enough for the others to be in line when the first is refused.
        let mut config = config.replace("default_rps = 0", "default_rps = 4");
        if login {
            std::fs::write(
                sb.path("cookies.txt"),
                "# Netscape HTTP Cookie File\n127.0.0.1\tFALSE\t/\tFALSE\t4102444800\t\
                 reddit_session\tx\n",
            )
            .unwrap();
            let file = sb.path("cookies.txt");
            config = format!("cookie_file = '{}'\n{config}", file.display());
        }
        std::fs::write(sb.path("scrapr.toml"), config).unwrap();
        Mock::given(wiremock::matchers::header_exists("cookie"))
            .and(path(THREAD_JSON))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(THREAD_FIXTURE, "application/json"),
            )
            .with_priority(1)
            .mount(&old)
            .await;
        // A share link leads to the thread.
        let thread = THREAD_JSON.trim_end_matches(".json");
        Mock::given(wiremock::matchers::header_exists("cookie"))
            .and(wiremock::matchers::path_regex("^/r/rust/s/"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", thread))
            .with_priority(1)
            .mount(&old)
            .await;
        for server in [&public, &old] {
            Mock::given(method("GET"))
                .respond_with(
                    ResponseTemplate::new(403).set_body_string("blocked by network security"),
                )
                .mount(server)
                .await;
        }
        // The same thread by different addresses, and share links.
        let mut urls: Vec<String> = (0..5).map(|i| format!("{THREAD_URL}?n={i}")).collect();
        urls.extend((0..3).map(|i| format!("https://www.reddit.com/r/rust/s/token{i}")));
        let list = sb.path("urls.txt");
        std::fs::write(&list, urls.join("\n")).unwrap();
        let list = list.to_str().unwrap();
        let args = ["swarm", "run", "--wait", "--file", list];
        let v = json(&sb.run(&args).await);
        for server in [public, old] {
            let asked = server.received_requests().await.unwrap();
            let visitors = asked.iter().filter(|r| !r.headers.contains_key("cookie"));
            assert!(visitors.count() <= 2, "login {login}: {v}");
        }
        if login {
            assert_eq!(v["ok"], 8, "{v}");
        } else {
            assert_eq!(v["paused"], 8, "{v}");
        }
    }
}

async fn a_swarm_run_leaves_reddit_alone_once_it_refuses_the_login() {
    for share_links in [false, true] {
        let (sb, public, old) = reddit_sandbox().await;
        let config = std::fs::read_to_string(sb.path("scrapr.toml")).unwrap();
        let config = config.replace("default_rps = 0", "default_rps = 4");
        std::fs::write(
            sb.path("cookies.txt"),
            "# Netscape HTTP Cookie File\n127.0.0.1\tFALSE\t/\tFALSE\t4102444800\t\
             reddit_session\tx\n",
        )
        .unwrap();
        // There is a profile, which the login is not brought to either. A
        // browser that does not start must not hide the refusal.
        std::fs::create_dir_all(sb.path("profiles/default")).unwrap();
        std::fs::write(sb.path("profiles/default.sites"), "127.0.0.1\n").unwrap();
        let config = format!(
            "cookie_file = '{}'\n{config}\n[browser]\nchrome_path = '{}'\n",
            sb.path("cookies.txt").display(),
            sb.path("no-browser-here.exe").display()
        );
        std::fs::write(sb.path("scrapr.toml"), config).unwrap();
        for server in [&public, &old] {
            Mock::given(method("GET"))
                .respond_with(
                    ResponseTemplate::new(403).set_body_string("blocked by network security"),
                )
                .mount(server)
                .await;
        }
        let urls: Vec<String> = (0..5)
            .map(|i| match share_links {
                false => format!("{THREAD_URL}?n={i}"),
                true => format!("https://www.reddit.com/r/rust/s/token{i}"),
            })
            .collect();
        let list = sb.path("urls.txt");
        std::fs::write(&list, urls.join("\n")).unwrap();
        let args = ["swarm", "run", "--wait", "--file", list.to_str().unwrap()];
        let out = sb.run(&args).await;
        let v = json(&out);
        assert_eq!(
            (&v["state"], &v["paused"]),
            (&"paused".into(), &5.into()),
            "{v}"
        );
        let asked = old.received_requests().await.unwrap();
        let logged_in = asked.iter().filter(|r| r.headers.contains_key("cookie"));
        assert_eq!(logged_in.count(), 1, "share links {share_links}: {v}");
    }
}

async fn a_swarm_run_asks_youtube_as_a_visitor_only_until_it_refuses() {
    let sb = Sandbox::new();
    let cookies = sb.path("cookies.txt");
    std::fs::write(
        &cookies,
        "# Netscape HTTP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\t4102444800\tSID\tx\n",
    )
    .unwrap();
    // One that visitors get, until YouTube is asked for the captions.
    let mut videos = vec![watch(fake::CAPTIONED)];
    videos.extend((0..5).map(|i| watch(&format!("{}{i}", fake::NO_VISITORS))));
    let list = sb.path("urls.txt");
    std::fs::write(&list, videos.join("\n")).unwrap();
    let args = ["swarm", "run", "--wait", "--rate", "2", "--tabs", "2"];
    let files = [
        "--cookies",
        cookies.to_str().unwrap(),
        "--file",
        list.to_str().unwrap(),
    ];
    let v = json(&run_with_fake_yt_dlp(&sb, &[&args[..], &files].concat()).await);
    assert_eq!((&v["state"], &v["ok"]), (&"done".into(), &6.into()), "{v}");
    let runs = fake::logged_runs(sb.home.path());
    let visitors = runs.iter().filter(|r| r.cookie_file_had_login.is_none());
    assert!(visitors.count() <= 3, "{runs:?}");
    // Who the login was sent for says so.
    let run = v["run_id"].as_str().unwrap();
    let v = json(&sb.run(&["swarm", "results", run]).await);
    for job in v["results"].as_array().unwrap() {
        let result = &job["result"];
        assert_eq!(result["viewed_as"], "logged_in", "{result}");
    }
}

async fn a_swarm_run_leaves_youtube_alone_after_a_429() {
    for refused in [
        fake::CAPTION_429,
        fake::PARTIAL_429,
        fake::FORBIDDEN,
        fake::RATE_LIMITED,
        fake::CAPTCHA,
    ] {
        leaves_youtube_alone_after(refused).await;
    }
}

async fn what_youtube_forbids_visitors_is_asked_for_with_the_login() {
    let sb = Sandbox::new();
    let cookies = sb.path("cookies.txt");
    std::fs::write(
        &cookies,
        "# Netscape HTTP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\t4102444800\tSID\tx\n",
    )
    .unwrap();
    let cookies = cookies.to_str().unwrap();
    for video in [fake::FORBIDDEN_TO_VISITORS, fake::CAPTION_403] {
        let args = ["fetch", "--cookies", cookies, &watch(video)];
        let v = json(&run_with_fake_yt_dlp(&sb, &args).await);
        assert_eq!(v["status"], "ok", "{v}");
        assert_eq!(v["viewed_as"], "logged_in", "{v}");
        assert!(v["data"]["transcript"].is_object(), "{v}");
    }
}

async fn a_swarm_run_asks_for_broken_captions_again() {
    let sb = Sandbox::new();
    let video = watch(fake::CAPTION_503);
    let args = ["swarm", "run", "--wait", "--rate", "20", &video];
    let v = json(&run_with_fake_yt_dlp(&sb, &args).await);
    assert_eq!((&v["state"], &v["ok"]), (&"done".into(), &1.into()), "{v}");
    let captions = || {
        let runs = fake::logged_runs(sb.home.path());
        runs.iter().filter(|r| r.has("--load-info-json")).count()
    };
    assert_eq!(captions(), 2, "one try and one more");
    // A copy without its transcript is not kept.
    let v = json(&run_with_fake_yt_dlp(&sb, &["fetch", &video]).await);
    assert_eq!(v["cached"], false, "{v}");
    assert_eq!(captions(), 3);
    // Nor is one whose transcript was refused.
    let video = watch(fake::CAPTION_429);
    for _ in 0..2 {
        let v = json(&run_with_fake_yt_dlp(&sb, &["fetch", &video]).await);
        assert_eq!((&v["status"], &v["cached"]), (&"ok".into(), &false.into()));
    }
}

async fn leaves_youtube_alone_after(refused: &str) {
    let sb = Sandbox::new();
    let videos = [refused, fake::CAPTIONED, fake::AUTO_ONLY].map(watch);
    // One worker: they come to the tab in this order.
    let args = [
        "swarm",
        "run",
        "-vv",
        "--wait",
        "--tabs",
        "1",
        "--workers",
        "1",
    ];
    let args = [
        &args[..],
        &["--rate", "20", "--proxy", "http://me:SECRETPW@127.0.0.1:9"],
        &videos.each_ref().map(String::as_str),
    ]
    .concat();
    let out = run_with_fake_yt_dlp(&sb, &args).await;
    assert_eq!(code(&out), 4, "{}", stderr(&out));
    let v = json(&out);
    assert_eq!((&v["state"], &v["paused"]), (&"paused".into(), &3.into()));
    assert_eq!(v["paused_sites"][0]["site"], "youtube.com", "{v}");
    for run in fake::logged_runs(sb.home.path()) {
        let asked = run.args.join(" ");
        assert!(!asked.contains(fake::CAPTIONED), "{asked}");
        assert!(!asked.contains(fake::AUTO_ONLY), "{asked}");
    }
    let id = v["run_id"].as_str().unwrap();
    let log = std::fs::read_to_string(sb.path(&format!("swarm/{id}.log"))).unwrap();
    assert!(log.contains("running yt-dlp"), "{log}");
    assert!(!log.contains("SECRETPW"), "{log}");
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
