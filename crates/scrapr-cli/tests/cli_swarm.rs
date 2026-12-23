//! End-to-end tests of `scrapr swarm`: the real binary, in processes of
//! its own, against a local server that writes down every request.
//!
//! The benchmark is `#[ignore]`d; run it with
//! `cargo test --release -p scrapr-cli --test cli_swarm benchmark -- --ignored --nocapture`.

mod common;

use common::{Sandbox, article_html, browser_slot, code, json, stderr, stdout};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// One request the server got.
#[derive(Clone, Debug)]
struct Hit {
    at: Instant,
    host: String,
    path: String,
}

/// A server for `127.0.0.1` and `localhost`, which are two sites to scrapr.
/// `answer` gives status and body for a host and a path.
struct Site {
    port: u16,
    hits: Arc<Mutex<Vec<Hit>>>,
}

/// Whether the browser gets the pages under `/nobrowser`.
static OPEN_TO_BROWSERS: AtomicBool = AtomicBool::new(false);

type Answer = fn(host: &str, path: &str) -> (u16, String);

impl Site {
    async fn start(delay: Duration, answer: Answer) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let hits: Arc<Mutex<Vec<Hit>>> = Arc::default();
        let log = hits.clone();
        // On a thread of its own: starting a process holds up the thread of
        // the test, and the times of the hits have to be right.
        let listener = listener.into_std().expect("listener");
        let serve = async move {
            let listener = TcpListener::from_std(listener).expect("listener");
            while let Ok((mut stream, _)) = listener.accept().await {
                let log = log.clone();
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buf = [0u8; 4096];
                    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                        match stream.read(&mut buf).await {
                            Ok(n) if n > 0 => request.extend_from_slice(&buf[..n]),
                            _ => return,
                        }
                    }
                    let request = String::from_utf8_lossy(&request).into_owned();
                    let path = request.split(' ').nth(1).unwrap_or("/").to_string();
                    let host = request
                        .lines()
                        .find_map(|l| {
                            let (name, value) = l.split_once(':')?;
                            name.eq_ignore_ascii_case("host").then(|| value.trim())
                        })
                        .and_then(|h| h.rsplit_once(':').map(|(h, _)| h.to_string()))
                        .unwrap_or_default();
                    log.lock().unwrap().push(Hit {
                        at: Instant::now(),
                        host: host.clone(),
                        path: path.clone(),
                    });
                    tokio::time::sleep(delay).await;
                    // Pages under `/members` are for the browser only, which
                    // stands in for a login that was saved in it. So are
                    // those under `/refuses-visitors`, which do not say so.
                    let (status, body) = if path.starts_with("/members")
                        && !request.contains("HeadlessChrome")
                    {
                        (401, "<html><body>Log in</body></html>".to_string())
                    } else if (path.starts_with("/refuses-visitors")
                        && !request.contains("HeadlessChrome"))
                        || (path.starts_with("/nobrowser")
                            && request.contains("HeadlessChrome")
                            && !OPEN_TO_BROWSERS.load(Ordering::SeqCst))
                    {
                        (403, "<html><body>Forbidden</body></html>".to_string())
                    } else if path.starts_with("/check") && request.contains("HeadlessChrome") {
                        let words = "Verify you are human by completing the action below.";
                        let title = "<title>Just a moment...</title>";
                        (
                            200,
                            format!("<html><head>{title}</head><body>{words}</body></html>"),
                        )
                    } else if path.starts_with("/broken") && request.contains("HeadlessChrome") {
                        (503, "<html><body>Unavailable</body></html>".to_string())
                    } else {
                        answer(&host, &path)
                    };
                    // The body of a redirect is where it leads, and that of a
                    // 503 may be when to come back.
                    let location = match status {
                        302 => format!("Location: {body}\r\n"),
                        503 if body.parse::<u32>().is_ok() => format!("Retry-After: {body}\r\n"),
                        _ => String::new(),
                    };
                    let reply = format!(
                        "HTTP/1.1 {status} X\r\n{location}Content-Type: text/html; charset=utf-8\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(reply.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        };
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime")
                .block_on(serve)
        });
        Self { port, hits }
    }

    fn url(&self, host: &str, path: &str) -> String {
        format!("http://{host}:{}{path}", self.port)
    }

    fn hits(&self) -> Vec<Hit> {
        self.hits
            .lock()
            .unwrap()
            .iter()
            .filter(|h| h.path != "/favicon.ico")
            .cloned()
            .collect()
    }

    /// How often each path of `host` was asked for.
    fn count(&self, host: &str) -> HashMap<String, usize> {
        let mut n = HashMap::new();
        for hit in self.hits().into_iter().filter(|h| h.host == host) {
            *n.entry(hit.path).or_default() += 1;
        }
        n
    }
}

fn page(_: &str, path: &str) -> (u16, String) {
    (200, article_html(&format!("Page {path}"), "SWARM-MARKER."))
}

fn write_list(sb: &Sandbox, name: &str, urls: &[String]) -> String {
    let file = sb.path(name);
    std::fs::write(&file, urls.join("\n")).unwrap();
    file.to_str().unwrap().to_string()
}

/// `scrapr swarm <args>` that has to work, as JSON.
async fn swarm(sb: &Sandbox, args: &[&str]) -> Value {
    let out = sb.run(&[&["swarm"], args].concat()).await;
    assert!(!out.stdout.is_empty(), "swarm {args:?}: {}", stderr(&out));
    json(&out)
}

async fn start(sb: &Sandbox, args: &[&str]) -> String {
    let v = swarm(sb, &[&["run", "--allow-private", "-v"], args].concat()).await;
    v["run_id"].as_str().expect("run_id").to_string()
}

async fn until(sb: &Sandbox, run: &str, what: impl Fn(&Value) -> bool) -> Value {
    let started = Instant::now();
    loop {
        let v = swarm(sb, &["status", run]).await;
        if what(&v) {
            return v;
        }
        assert!(
            started.elapsed() < Duration::from_secs(90),
            "still waiting: {v}\n{}",
            std::fs::read_to_string(sb.path(&format!("swarm/{run}.log"))).unwrap_or_default()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn ended(v: &Value) -> bool {
    !["starting", "running"].contains(&v["state"].as_str().unwrap())
}

fn count(v: &Value, key: &str) -> i64 {
    v[key].as_i64().unwrap()
}

/// Every result line of a run.
async fn all_results(sb: &Sandbox, run: &str, state: &str) -> Vec<Value> {
    let out = sb
        .run(&["swarm", "results", run, "-f", "jsonl", "--state", state])
        .await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    stdout(&out)
        .lines()
        .map(|l| serde_json::from_str(l).expect("a line is JSON"))
        .collect()
}

/// End the process that works on `run`, without a chance to tidy up.
fn kill_worker(sb: &Sandbox, run: &str) {
    let log = std::fs::read_to_string(sb.path(&format!("swarm/{run}.log"))).expect("log");
    let pid: String = log
        .rsplit("pid=")
        .next()
        .expect("the log names the process")
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    let (program, args) = if cfg!(windows) {
        ("taskkill", ["/F", "/PID", &pid])
    } else {
        ("kill", ["-s", "KILL", &pid])
    };
    let done = std::process::Command::new(program).args(args).output();
    assert!(done.expect("kill runs").status.success(), "pid {pid}");
}

#[tokio::test]
async fn a_hundred_jobs_finish_once_each() {
    let sb = Sandbox::new();
    let site = Site::start(Duration::ZERO, page).await;
    let mut urls: Vec<String> = (0..100)
        .map(|i| site.url("127.0.0.1", &format!("/p{i}")))
        .collect();
    urls.push(format!("{}#part", urls[3]));
    urls.push(urls[4].clone());
    let list = write_list(&sb, "urls.txt", &urls);
    let flags = ["run", "--allow-private", "--rate", "100", "--file", &list];

    let begun = Instant::now();
    let v = swarm(&sb, &flags).await;
    assert!(
        begun.elapsed() < Duration::from_secs(10),
        "start returns at once"
    );
    assert_eq!(v["total"], 100, "{v}");
    assert_eq!(v["duplicates"], 2, "{v}");
    let run = v["run_id"].as_str().unwrap();

    let v = until(&sb, run, ended).await;
    assert_eq!(v["state"], "done", "{v}");
    assert_eq!(v["ok"], 100, "{v}");
    assert!(v["finished_at"].is_string() && v["error"].is_null(), "{v}");

    let results = all_results(&sb, run, "finished").await;
    let indexes: HashSet<i64> = results.iter().map(|r| count(r, "index")).collect();
    assert_eq!((results.len(), indexes.len()), (100, 100));
    for r in &results {
        assert_eq!(r["attempts"], 1, "{r}");
        assert_eq!(r["result"]["method"], "static", "{r}");
        let text = r["result"]["text"].as_str().unwrap();
        assert!(text.contains("SWARM-MARKER."), "{r}");
    }
    let seq: Vec<i64> = results.iter().map(|r| count(r, "seq")).collect();
    assert!(seq.windows(2).all(|w| w[0] < w[1]), "{seq:?}");
    let asked = site.count("127.0.0.1");
    assert_eq!(asked.len(), 100);
    assert!(asked.values().all(|n| *n == 1), "{asked:?}");

    // In parts, as JSON.
    let v = swarm(&sb, &["results", run, "--max", "60"]).await;
    assert_eq!(v["results"].as_array().map(Vec::len), Some(60));
    let next = v["next_after"].to_string();
    let v = swarm(&sb, &["results", run, "--max", "60", "--after", &next]).await;
    assert_eq!(v["results"].as_array().map(Vec::len), Some(40));
    assert!(v["next_after"].is_null());

    // Nothing is left to resume, and the cache serves a second run.
    let v = swarm(&sb, &["resume", run]).await;
    assert_eq!(v["state"], "done", "{v}");
    let v = swarm(&sb, &[&flags[..], &["--wait"]].concat()).await;
    assert_eq!(v["ok"], 100, "{v}");
    assert_eq!(site.hits().len(), 100, "the second run came from the cache");
}

#[tokio::test]
async fn a_killed_run_is_resumed_without_losing_or_repeating_a_job() {
    let sb = Sandbox::new();
    let site = Site::start(Duration::from_millis(150), page).await;
    let urls: Vec<String> = (0..60)
        .map(|i| site.url("127.0.0.1", &format!("/p{i}")))
        .collect();
    let list = write_list(&sb, "urls.txt", &urls);
    // No cache: a job that is done twice is asked for twice.
    let flags = ["--no-cache", "--rate", "7"];
    let args = [&flags[..], &["--workers", "8", "--file", &list]].concat();
    let run = start(&sb, &args).await;
    until(&sb, &run, |v| count(v, "ok") >= 15).await;

    // It cannot be resumed while it is running.
    let out = sb.run(&["swarm", "resume", &run]).await;
    assert_eq!(code(&out), 1, "{}", stdout(&out));
    assert!(stderr(&out).contains("still running"), "{}", stderr(&out));

    kill_worker(&sb, &run);
    let v = until(&sb, &run, ended).await;
    assert_eq!(v["state"], "interrupted", "{v}");
    let before = all_results(&sb, &run, "finished").await;
    assert!((15..60).contains(&before.len()), "{}", before.len());

    let resume = [&["resume", "--allow-private"], &flags[..], &[&run]].concat();
    swarm(&sb, &resume).await;
    let v = until(&sb, &run, ended).await;
    assert_eq!(v["state"], "done", "{v}");
    assert_eq!(v["ok"], 60, "{v}");

    let after = all_results(&sb, &run, "finished").await;
    assert_eq!(after.len(), 60);
    assert_eq!(
        after[..before.len()],
        before[..],
        "finished jobs are untouched"
    );
    let asked = site.count("127.0.0.1");
    assert_eq!(asked.len(), 60);
    for done in &before {
        let path = done["url"].as_str().unwrap().rsplit_once('/').unwrap().1;
        assert_eq!(asked[&format!("/{path}")], 1, "{path} was fetched again");
    }
    // Only what was under way at the kill was asked for again.
    let twice = asked.values().filter(|n| **n > 1).count();
    assert!(twice <= 8, "{asked:?}");
}

#[tokio::test]
async fn two_runs_with_64_workers_keep_to_one_rate_together() {
    const RPS: f64 = 20.0;
    let sb = Sandbox::new();
    let site = Site::start(Duration::from_millis(20), page).await;
    let mut runs = Vec::new();
    for name in ["a", "b"] {
        let urls: Vec<String> = (0..50)
            .map(|i| site.url("127.0.0.1", &format!("/{name}{i}")))
            .collect();
        let list = write_list(&sb, &format!("{name}.txt"), &urls);
        let args = ["--rate", "20", "--workers", "64", "--file", &list];
        runs.push(start(&sb, &args).await);
    }
    for run in &runs {
        let v = until(&sb, run, ended).await;
        assert_eq!(v["ok"], 50, "{v}");
    }
    let mut hits = site.hits();
    hits.sort_by_key(|h| h.at);
    assert_eq!(hits.len(), 100);
    let first = |name: &str| hits.iter().position(|h| h.path.starts_with(name)).unwrap();
    assert!(first("/a").max(first("/b")) < 90, "the runs overlapped");
    // A turn is given out every 1/RPS seconds. A request may reach the
    // server a little after its turn, so windows are judged with a margin.
    let margin = 0.35;
    for n in [10usize, 20, 40, 99] {
        for w in hits.windows(n + 1) {
            let took = (w[n].at - w[0].at).as_secs_f64();
            assert!(
                took >= n as f64 / RPS - margin,
                "{} requests within {took:.3} s",
                n + 1
            );
        }
    }
}

#[tokio::test]
async fn a_429_pauses_only_that_site() {
    fn answer(host: &str, path: &str) -> (u16, String) {
        match host {
            "localhost" => (429, "slow down".into()),
            _ => page(host, path),
        }
    }
    let sb = Sandbox::new();
    let site = Site::start(Duration::from_millis(50), answer).await;
    let urls: Vec<String> = (0..40)
        .map(|i| site.url(["127.0.0.1", "localhost"][i % 2], &format!("/p{i}")))
        .collect();
    let list = write_list(&sb, "urls.txt", &urls);
    let args = ["swarm", "run", "--allow-private", "--rate", "10"];
    let args = [&args[..], &["--wait", "--file", &list]].concat();
    let out = sb.run(&args).await;
    assert_eq!(code(&out), 4, "{}", stderr(&out));
    let v = json(&out);
    assert_eq!(v["state"], "paused", "{v}");
    assert_eq!(v["ok"], 20, "{v}");
    assert_eq!(v["paused"], 20, "{v}");
    let expected = serde_json::json!([{"site": "localhost", "reason": "blocked (HTTP 429)"}]);
    assert_eq!(v["paused_sites"], expected);
    let run = v["run_id"].as_str().unwrap();
    // One answer is enough. Requests that were on their way by then still
    // arrive (`localhost` can take a while to connect to: it may be tried
    // as `::1` first), but nothing new is sent.
    let refused: Vec<Hit> = site.hits();
    let refused: Vec<&Hit> = refused.iter().filter(|h| h.host == "localhost").collect();
    assert!((1..=8).contains(&refused.len()), "{}", refused.len());
    let later = refused[refused.len() - 1].at - refused[0].at;
    assert!(
        later < Duration::from_secs(1),
        "still asking after {later:?}"
    );
    // The job that met the 429 says so, the others were not tried.
    let paused = all_results(&sb, run, "paused").await;
    assert_eq!(paused.len(), 20);
    let (tried, untried): (Vec<&Value>, Vec<&Value>) =
        paused.iter().partition(|r| !r["result"].is_null());
    assert_eq!(tried.len(), refused.len());
    assert!(tried.iter().all(|r| r["result"]["http_status"] == 429));
    assert!(untried.iter().all(|r| r["attempts"] == 0));
}

#[tokio::test]
async fn a_403_and_a_login_wall_pause_their_site_too() {
    fn answer(host: &str, _: &str) -> (u16, String) {
        match host {
            "localhost" => (403, "<html><body>Forbidden</body></html>".into()),
            _ => (
                401,
                "<html><head><title>Log in</title></head><body>Log in</body></html>".into(),
            ),
        }
    }
    let sb = Sandbox::new();
    let site = Site::start(Duration::ZERO, answer).await;
    let urls: Vec<String> = (0..10)
        .map(|i| site.url(["127.0.0.1", "localhost"][i % 2], &format!("/p{i}")))
        .collect();
    let list = write_list(&sb, "urls.txt", &urls);
    let args = ["run", "--allow-private", "--static", "--wait", "--file"];
    let v = swarm(&sb, &[&args[..], &[&list]].concat()).await;
    assert_eq!(v["state"], "paused", "{v}");
    assert_eq!(v["paused"], 10, "{v}");
    assert_eq!(v["paused_sites"][0]["reason"], "login_required (HTTP 401)");
    assert_eq!(v["paused_sites"][1]["reason"], "blocked (HTTP 403)");
    assert_eq!(site.hits().len(), 2, "one request per site");
}

#[tokio::test]
async fn reading_on_after_a_resume_misses_nothing() {
    static OPEN: AtomicBool = AtomicBool::new(false);
    fn answer(host: &str, path: &str) -> (u16, String) {
        if OPEN.load(Ordering::SeqCst) {
            page(host, path)
        } else {
            (403, "<html><body>Forbidden</body></html>".into())
        }
    }
    let sb = Sandbox::new();
    let site = Site::start(Duration::ZERO, answer).await;
    let urls: Vec<String> = (0..6)
        .map(|i| site.url("127.0.0.1", &format!("/p{i}")))
        .collect();
    let list = write_list(&sb, "urls.txt", &urls);
    let flags = ["--allow-private", "--rate", "50", "--wait"];
    let v = swarm(&sb, &[&["run", "--file", &list], &flags[..]].concat()).await;
    assert_eq!(v["paused"], 6, "{v}");
    let run = v["run_id"].as_str().unwrap();
    let paused = all_results(&sb, run, "paused").await;
    let last = count(&paused[5], "seq").to_string();

    OPEN.store(true, Ordering::SeqCst);
    // It goes on with the flags it was started with.
    let v = swarm(&sb, &["resume", "--wait", run]).await;
    assert_eq!((&v["state"], &v["ok"]), (&"done".into(), &6.into()), "{v}");
    let v = swarm(&sb, &["results", run, "--after", &last]).await;
    assert_eq!(v["results"].as_array().map(Vec::len), Some(6), "{v}");
}

#[tokio::test]
async fn passing_failures_are_tried_again_and_only_so_often() {
    fn answer(host: &str, path: &str) -> (u16, String) {
        match path {
            "/broken" => (500, "<html><body>oops</body></html>".into()),
            "/gone" => (404, "<html><body>nothing here</body></html>".into()),
            _ => page(host, path),
        }
    }
    let sb = Sandbox::new();
    std::fs::write(
        sb.path("scrapr.toml"),
        "allow_private = true\n[rate_limit]\ndefault_rps = 50.0\n",
    )
    .unwrap();
    let site = Site::start(Duration::ZERO, answer).await;
    let [broken, gone, fine] = ["/broken", "/gone", "/fine"].map(|p| site.url("127.0.0.1", p));
    let args = ["run", "--static", "--attempts", "3", "--wait"];
    let v = swarm(&sb, &[&args[..], &[&broken, &gone, &fine]].concat()).await;
    assert_eq!(v["state"], "done", "{v}");
    assert_eq!(v["failed"], 2, "{v}");
    let asked = site.count("127.0.0.1");
    assert_eq!(
        (asked["/broken"], asked["/gone"], asked["/fine"]),
        (3, 1, 1)
    );
    let failed = all_results(&sb, v["run_id"].as_str().unwrap(), "failed").await;
    let attempts: HashMap<&str, i64> = failed
        .iter()
        .map(|r| (r["url"].as_str().unwrap(), count(r, "attempts")))
        .collect();
    assert_eq!((attempts[broken.as_str()], attempts[gone.as_str()]), (3, 1));
}

#[tokio::test]
async fn the_next_try_comes_when_the_server_said() {
    fn answer(host: &str, path: &str) -> (u16, String) {
        static LATE: AtomicBool = AtomicBool::new(false);
        if path == "/late" && !LATE.swap(true, Ordering::SeqCst) {
            return (408, String::new());
        }
        static FREE: AtomicBool = AtomicBool::new(false);
        // Busy every other time.
        if path == "/busy" && !FREE.fetch_xor(true, Ordering::SeqCst) {
            return (503, "4".to_string());
        }
        page(host, path)
    }
    let Some(_slot) = browser_slot().await else {
        return;
    };
    // HTTP 408 means no more than "try again".
    let sb = Sandbox::new();
    let site = Site::start(Duration::ZERO, answer).await;
    let url = site.url("127.0.0.1", "/late");
    let args = ["run", "--allow-private", "--rate", "20", "--wait", &url];
    let v = swarm(&sb, &args).await;
    assert_eq!(v["ok"], 1, "{v}");
    for options in [&[][..], &["--browser"][..]] {
        let sb = Sandbox::new();
        let site = Site::start(Duration::ZERO, answer).await;
        let url = site.url("127.0.0.1", "/busy");
        let args = ["run", "--allow-private", "--rate", "20", "--wait", &url];
        let v = swarm(&sb, &[&args[..], options].concat()).await;
        assert_eq!(v["ok"], 1, "{v}");
        let hits = site.hits();
        assert_eq!(hits.len(), 2, "{hits:?}");
        // The server says whole seconds, counted from its answer.
        let waited = hits[1].at - hits[0].at;
        assert!(waited > Duration::from_millis(3900), "{waited:?}");
    }
}

#[tokio::test]
async fn a_cancelled_run_keeps_its_results_and_can_be_resumed() {
    let sb = Sandbox::new();
    let site = Site::start(Duration::from_millis(50), page).await;
    let urls: Vec<String> = (0..40)
        .map(|i| site.url("127.0.0.1", &format!("/p{i}")))
        .collect();
    let list = write_list(&sb, "urls.txt", &urls);
    let run = start(&sb, &["--rate", "10", "--file", &list]).await;
    until(&sb, &run, |v| count(v, "ok") >= 5).await;
    let v = swarm(&sb, &["cancel", &run]).await;
    assert_eq!(v["state"], "cancelled", "{v}");
    let (ok, cancelled) = (count(&v, "ok"), count(&v, "cancelled"));
    assert!(ok >= 5 && ok + cancelled == 40, "{v}");
    assert_eq!(all_results(&sb, &run, "ok").await.len() as i64, ok);
    let left = all_results(&sb, &run, "cancelled").await;
    assert_eq!(left.len() as i64, cancelled);

    let resume = ["resume", "--allow-private", "--rate", "50", "--wait", &run];
    let v = swarm(&sb, &resume).await;
    assert_eq!(v["state"], "done", "{v}");
    assert_eq!(v["ok"], 40, "{v}");
}

#[tokio::test]
async fn bad_requests_are_refused_before_anything_starts() {
    let sb = Sandbox::new();
    for (args, why) in [
        (
            &["run", "http://a.example/", "ftp://b.example/"][..],
            "URL number 2",
        ),
        (
            &["run", "https://me:pw@a.example/"],
            "user name or password",
        ),
        (&["run", "a.example", "--rate", "0"], "request rate"),
        (&["run", "a.example", "--workers", "65"], "workers"),
        (&["run", "a.example", "--tabs", "0"], "tabs"),
        (&["run", "a.example", "--attempts", "4"], "attempts"),
        (&["status", "nope"], "no run `nope`"),
        (&["results", "../x"], "no run"),
        (&["resume", "nope"], "no run"),
        (&["cancel", "nope"], "no run"),
    ] {
        let out = sb.run(&[&["swarm"], args].concat()).await;
        assert_eq!(code(&out), 1, "{args:?}: {}", stdout(&out));
        assert!(stderr(&out).contains(why), "{args:?}: {}", stderr(&out));
        assert!(!stderr(&out).contains("me:pw"), "{}", stderr(&out));
    }
    assert_eq!(code(&sb.run(&["swarm", "run"]).await), 2);
    let v = swarm(&sb, &["status"]).await;
    assert_eq!(v["runs"], serde_json::json!([]));
    assert!(!sb.path("swarm").exists(), "no process was started");
}

#[tokio::test]
async fn secrets_stay_out_of_the_run_database_and_the_log() {
    let sb = Sandbox::new();
    let site = Site::start(Duration::ZERO, page).await;
    std::fs::write(
        sb.path("cookies.txt"),
        "# Netscape HTTP Cookie File\n\
         127.0.0.1\tFALSE\t/\tFALSE\t4102444800\tsid\tSECRET-COOKIE\n",
    )
    .unwrap();
    std::fs::write(
        sb.path("scrapr.toml"),
        format!(
            "allow_private = true\ncookie_file = '{}'\n\
             [headers]\nAuthorization = \"SECRET-TOKEN\"\n",
            sb.path("cookies.txt").display()
        ),
    )
    .unwrap();
    let url = site.url("127.0.0.1", "/a");
    let out = sb
        .command()
        .env("CLOAKBROWSER_LICENSE_KEY", "SECRET-KEY")
        .args(["swarm", "run", "-vvv", "--wait", &url])
        .output()
        .await
        .unwrap();
    assert_eq!(json(&out)["ok"], 1);
    let mut names = Vec::new();
    let mut dirs = vec![sb.home.path().to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            let name = entry.file_name().into_string().unwrap();
            if path.is_dir() {
                dirs.push(path);
            } else if !["scrapr.toml", "cookies.txt"].contains(&name.as_str()) {
                let bytes = std::fs::read(&path).unwrap();
                assert!(!bytes.windows(7).any(|w| w == b"SECRET-"), "{name}");
                names.push(name);
            }
        }
    }
    for expected in ["swarm.db", "rate.db", "cache.db", ".log"] {
        let found = names.iter().any(|n| n.ends_with(expected));
        assert!(found, "no {expected} among {names:?}");
    }
}

/// A page that is empty until its script has run.
fn shell(_: &str, path: &str) -> (u16, String) {
    (
        200,
        format!(
            "<!DOCTYPE html><html><head><title>App</title></head><body><div id=\"root\"></div>\
             <script>document.getElementById('root').innerHTML = '<h1>Page {path}</h1><p>' + \
             'RENDERED-MARKER. '.repeat(30) + '</p>';</script></body></html>"
        ),
    )
}

/// An application with some words in it before its script has run.
fn shell_with_words(host: &str, path: &str) -> (u16, String) {
    let (status, body) = shell(host, path);
    let words = "<noscript>You need to enable JavaScript to run this app.</noscript><p>Loading</p>";
    (status, body.replace("<body>", &format!("<body>{words}")))
}

#[tokio::test]
async fn pages_that_need_it_get_a_browser_tab() {
    fn answer(host: &str, path: &str) -> (u16, String) {
        if path.starts_with("/app") {
            shell(host, path)
        } else {
            page(host, path)
        }
    }
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let sb = Sandbox::new();
    let site = Site::start(Duration::ZERO, answer).await;
    let urls: Vec<String> = (0..12)
        .map(|i| {
            let kind = if i % 3 == 0 { "app" } else { "plain" };
            site.url("127.0.0.1", &format!("/{kind}{i}"))
        })
        .collect();
    let list = write_list(&sb, "urls.txt", &urls);
    let run = start(&sb, &["--rate", "20", "--file", &list]).await;
    let v = until(&sb, &run, ended).await;
    assert_eq!(v["ok"], 12, "{v}");
    for r in all_results(&sb, &run, "ok").await {
        let app = r["url"].as_str().unwrap().contains("/app");
        let method = if app { "browser" } else { "static" };
        assert_eq!(r["result"]["method"], method, "{}", r["url"]);
    }
}

#[tokio::test]
async fn a_slow_site_is_read_with_the_login_to_the_end() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let sb = Sandbox::new();
    let site = Site::start(Duration::ZERO, page).await;
    std::fs::create_dir_all(sb.path("profiles/default")).unwrap();
    std::fs::write(sb.path("profiles/default.sites"), "127.0.0.1\n").unwrap();
    // The profile may be held for 9 s. Turns are 4 s apart, so most pages
    // have to wait for theirs without holding it.
    std::fs::write(
        sb.path("scrapr.toml"),
        "allow_private = true\n[browser]\nlock_timeout_secs = 12\n\
         login_first = [\"127.0.0.1\"]\n[rate_limit]\ndefault_rps = 0.25\n",
    )
    .unwrap();
    let urls: Vec<String> = (0..6)
        .map(|i| site.url("127.0.0.1", &format!("/members{i}")))
        .collect();
    let list = write_list(&sb, "urls.txt", &urls);
    let args = ["run", "--tabs", "4", "--file", &list];
    let v = swarm(&sb, &[&args[..], &["-v"]].concat()).await;
    let run = v["run_id"].as_str().unwrap();
    let v = until(&sb, run, ended).await;
    assert_eq!((&v["state"], &v["ok"]), (&"done".into(), &6.into()), "{v}");
    let mut hits = site.hits();
    hits.sort_by_key(|h| h.at);
    assert!(hits.len() <= 8, "visitors were sent: {}", hits.len());
    assert_paced(&hits, 4.0);
}

#[tokio::test]
async fn what_a_refusal_spoiled_is_fetched_again_on_resume() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let sb = Sandbox::new();
    let site = Site::start(Duration::ZERO, shell_with_words).await;
    let urls: Vec<String> = (0..4)
        .map(|i| site.url("127.0.0.1", &format!("/nobrowser{i}")))
        .collect();
    let list = write_list(&sb, "urls.txt", &urls);
    let args = ["run", "--allow-private", "--rate", "2", "--wait", "--file"];
    let v = swarm(&sb, &[&args[..], &[&list]].concat()).await;
    // Every page had words over plain HTTP, but not the ones it renders.
    assert_eq!((&v["paused"], &v["ok"]), (&4.into(), &0.into()), "{v}");
    OPEN_TO_BROWSERS.store(true, Ordering::SeqCst);
    let run = v["run_id"].as_str().unwrap();
    let v = swarm(&sb, &["resume", "--ttl", "1", "--wait", run]).await;
    assert_eq!(v["ok"], 4, "{v}");
    for r in all_results(&sb, run, "ok").await {
        assert_eq!(r["result"]["method"], "browser", "{r}");
        assert_eq!(r["result"]["cached"], false, "{r}");
    }
    // The time to keep them is the one given last.
    tokio::time::sleep(Duration::from_millis(2100)).await;
    let out = sb.run(&["fetch", "--allow-private", &urls[3]]).await;
    assert_eq!(json(&out)["cached"], false);
}

#[tokio::test]
async fn words_over_plain_http_do_not_hide_what_the_browser_ran_into() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let sb = Sandbox::new();
    let site = Site::start(Duration::ZERO, shell_with_words).await;
    let run = ["run", "--allow-private", "--rate", "5", "--wait"];
    // A bot check that comes as an ordinary page.
    let urls: Vec<String> = (0..4)
        .map(|i| site.url("127.0.0.1", &format!("/check{i}")))
        .collect();
    let urls: Vec<&str> = urls.iter().map(String::as_str).collect();
    let v = swarm(&sb, &[&run[..], &["--tabs", "1"], &urls].concat()).await;
    assert_eq!((&v["paused"], &v["ok"]), (&4.into(), &0.into()), "{v}");
    let reason = &v["paused_sites"][0]["reason"];
    assert_eq!(reason, "blocked", "{v}");
    // A server that fails is asked again; the words are what is left then.
    let broken = site.url("127.0.0.1", "/broken");
    let v = swarm(&sb, &[&run[..], &["--attempts", "3", &broken]].concat()).await;
    assert_eq!((&v["state"], &v["ok"]), (&"done".into(), &1.into()), "{v}");
    // Each time over plain HTTP and in the browser.
    assert_eq!(site.count("127.0.0.1")["/broken"], 6);
}

#[tokio::test]
async fn a_login_wall_pauses_the_site_without_a_browser_too() {
    fn answer(host: &str, path: &str) -> (u16, String) {
        if path == "/gone" {
            return (451, "<html><body>Unavailable</body></html>".to_string());
        }
        page(host, path)
    }
    let sb = Sandbox::new();
    let site = Site::start(Duration::ZERO, answer).await;
    std::fs::write(
        sb.path("cookies.txt"),
        "# Netscape HTTP Cookie File\n127.0.0.1\tFALSE\t/\tFALSE\t4102444800\tsid\tx\n",
    )
    .unwrap();
    std::fs::write(
        sb.path("scrapr.toml"),
        format!(
            "allow_private = true\ncookie_file = '{}'\n[browser]\nchrome_path = '{}'\n",
            sb.path("cookies.txt").display(),
            sb.path("no-chrome.exe").display()
        ),
    )
    .unwrap();
    // What one page may not show for legal reasons is not about the site.
    let mut urls = vec![site.url("127.0.0.1", "/gone")];
    urls.extend((0..4).map(|i| site.url("127.0.0.1", &format!("/members{i}"))));
    let urls: Vec<&str> = urls.iter().map(String::as_str).collect();
    let args = ["run", "--workers", "1", "--rate", "20", "--wait"];
    let v = swarm(&sb, &[&args[..], &urls].concat()).await;
    assert_eq!((&v["paused"], &v["failed"]), (&4.into(), &1.into()), "{v}");
    let reason = &v["paused_sites"][0]["reason"];
    assert_eq!(reason, "login_required (HTTP 401)", "{v}");
    let hits = site.hits();
    let walls = hits.iter().filter(|h| h.path.starts_with("/members"));
    // The next one may have been asked for while the first was judged.
    assert!(walls.count() <= 2);
}

#[tokio::test]
async fn a_login_for_another_site_is_none_for_this_one() {
    let sb = Sandbox::new();
    let site = Site::start(Duration::ZERO, page).await;
    std::fs::write(
        sb.path("cookies.txt"),
        "# Netscape HTTP Cookie File\n.other.example\tTRUE\t/\tFALSE\t4102444800\tsid\tx\n",
    )
    .unwrap();
    let urls: Vec<String> = (0..12)
        .map(|i| site.url("127.0.0.1", &format!("/members{i}")))
        .collect();
    let list = write_list(&sb, "urls.txt", &urls);
    let cookies = sb.path("cookies.txt");
    let cookies = cookies.to_str().unwrap();
    let args = ["run", "--allow-private", "--rate", "2", "--wait"];
    let v = swarm(
        &sb,
        &[&args[..], &["--cookies", cookies, "--file", &list]].concat(),
    )
    .await;
    assert_eq!(count(&v, "paused"), 12, "{v}");
    // The next one may have been asked for while the first was judged.
    assert!(site.hits().len() <= 2, "{:?}", site.hits());
}

#[tokio::test]
async fn a_link_read_with_a_login_takes_the_login_along() {
    fn answer(host: &str, path: &str) -> (u16, String) {
        match path.strip_prefix("/to/") {
            Some(port) if host == "localhost" => (302, format!("http://127.0.0.1:{port}/linked")),
            _ => (403, "<html><body>Forbidden</body></html>".to_string()),
        }
    }
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let sb = Sandbox::new();
    let site = Site::start(Duration::ZERO, answer).await;
    std::fs::create_dir_all(sb.path("profiles/default")).unwrap();
    std::fs::write(sb.path("profiles/default.sites"), "127.0.0.1\nlocalhost\n").unwrap();
    let mut urls = vec![site.url("localhost", &format!("/to/{}", site.port))];
    urls.extend((0..3).map(|i| site.url("127.0.0.1", &format!("/own{i}"))));
    let list = write_list(&sb, "urls.txt", &urls);
    let args = ["run", "--allow-private", "--browser", "--tabs", "1"];
    let args = [&args[..], &["--rate", "5", "--wait", "--file", &list]].concat();
    let v = swarm(&sb, &args).await;
    assert_eq!(count(&v, "paused"), 4, "{v}");
    let reason = &v["paused_sites"][0]["reason"];
    assert_eq!(reason, "blocked (HTTP 403)", "{v}");
    let asked = site.count("127.0.0.1");
    assert_eq!(asked.values().sum::<usize>(), 1, "{asked:?}");
}

#[tokio::test]
async fn a_browser_with_a_login_that_fails_once_does_not_pause_the_site() {
    static RENDERED: AtomicBool = AtomicBool::new(false);
    fn answer(host: &str, path: &str) -> (u16, String) {
        // Plain HTTP never gets here: see `Site::start`.
        if RENDERED.swap(true, Ordering::SeqCst) {
            page(host, path)
        } else {
            (503, "<html><body>Unavailable</body></html>".to_string())
        }
    }
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let sb = Sandbox::new();
    let site = Site::start(Duration::ZERO, answer).await;
    let cookies = sb.path("cookies.txt");
    std::fs::write(
        &cookies,
        "# Netscape HTTP Cookie File\n127.0.0.1\tFALSE\t/\tFALSE\t4102444800\tsid\tx\n",
    )
    .unwrap();
    let urls: Vec<String> = (0..4)
        .map(|i| site.url("127.0.0.1", &format!("/members{i}")))
        .collect();
    let urls: Vec<&str> = urls.iter().map(String::as_str).collect();
    let args = [
        "run",
        "--allow-private",
        "--rate",
        "5",
        "--wait",
        "--cookies",
    ];
    let v = swarm(
        &sb,
        &[&args[..], &[cookies.to_str().unwrap()], &urls].concat(),
    )
    .await;
    assert_eq!((&v["state"], &v["ok"]), (&"done".into(), &4.into()), "{v}");
}

#[tokio::test]
async fn a_refusal_behind_a_link_is_not_held_against_the_links() {
    // As doi.org does: `/to/8000/x` leads to `/x` on another host.
    fn answer(host: &str, path: &str) -> (u16, String) {
        match path.strip_prefix("/to/").and_then(|to| to.split_once('/')) {
            Some((port, to)) => (302, format!("http://127.0.0.1:{port}/{to}")),
            None if path.starts_with("/check") => shell_with_words(host, path),
            None => page(host, path),
        }
    }
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let run = ["run", "--allow-private", "--rate", "5", "--workers", "1"];
    let run = [&run[..], &["--tabs", "1", "--wait"]].concat();
    // A login page; a bot check that only the browser gets; the same when
    // nothing but the browser is used.
    for (to, options) in [
        ("members", &[][..]),
        ("check", &[][..]),
        ("check", &["--browser"][..]),
    ] {
        let sb = Sandbox::new();
        let site = Site::start(Duration::ZERO, answer).await;
        let link = |i: usize| site.url("localhost", &format!("/to/{}/{to}{i}", site.port));
        let mut urls = vec![link(0)];
        urls.extend((1..4).map(|i| site.url("localhost", &format!("/plain{i}"))));
        urls.push(link(4));
        let urls: Vec<&str> = urls.iter().map(String::as_str).collect();
        let v = swarm(&sb, &[&run[..], options, &urls].concat()).await;
        assert_eq!((&v["ok"], &v["paused"]), (&3.into(), &2.into()), "{v}");
        let sites = v["paused_sites"].as_array().unwrap();
        assert_eq!(sites.len(), 1, "{v}");
        assert_eq!(sites[0]["site"], "127.0.0.1", "{v}");
        // Plain HTTP may look while the browser is still at the first one.
        let looks = usize::from(to == "check" && options.is_empty());
        let asked = site.count("127.0.0.1");
        let last = asked.get(&format!("/{to}4")).copied().unwrap_or(0);
        assert!(last <= looks, "{asked:?}");
    }
}

#[tokio::test]
async fn a_link_to_a_site_with_a_saved_login_does_not_keep_the_login_from_being_used() {
    fn answer(host: &str, path: &str) -> (u16, String) {
        match path.strip_prefix("/to/").and_then(|to| to.split_once('/')) {
            Some((port, to)) => (302, format!("http://127.0.0.1:{port}/{to}")),
            None => page(host, path),
        }
    }
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let sb = Sandbox::new();
    let site = Site::start(Duration::ZERO, answer).await;
    std::fs::create_dir_all(sb.path("profiles/default")).unwrap();
    std::fs::write(sb.path("profiles/default.sites"), "127.0.0.1\n").unwrap();
    let link = |i: usize| site.url("localhost", &format!("/to/{}/members{i}", site.port));
    let mut urls = vec![link(0)];
    urls.extend((1..4).map(|i| site.url("127.0.0.1", &format!("/members{i}"))));
    urls.push(link(4));
    let urls: Vec<&str> = urls.iter().map(String::as_str).collect();
    let args = ["run", "--allow-private", "--rate", "5", "--workers", "1"];
    let v = swarm(&sb, &[&args[..], &["--wait"], &urls].concat()).await;
    assert_eq!((&v["ok"], &v["paused"]), (&3.into(), &2.into()), "{v}");
    assert_eq!(v["paused_sites"][0]["site"], "127.0.0.1", "{v}");
    let asked = site.count("127.0.0.1");
    assert!(!asked.contains_key("/members4"), "{asked:?}");
    // Visitors are turned away, so the login is used from the start.
    assert!(asked.values().all(|n| *n == 1), "{asked:?}");
}

/// As a proxy, `Site` plays the sites themselves.
#[tokio::test]
async fn pages_that_no_adapter_takes_stop_at_the_first_refusal() {
    fn answer(_: &str, _: &str) -> (u16, String) {
        (403, "<html><body>Forbidden</body></html>".to_string())
    }
    let pages = |path: &str| (0..12).map(|i| path.replace('#', &i.to_string())).collect();
    let cases: [(Vec<String>, &[&str]); 3] = [
        (pages("http://www.reddit.com/r/s#/about"), &[]),
        (pages("http://x.com/someone#"), &[]),
        (
            pages("http://x.com/jack/status/2#"),
            &["--no-adapter", "--static"],
        ),
    ];
    for (urls, options) in cases {
        let sb = Sandbox::new();
        // The first answer takes longer than the turns of the next jobs.
        let site = Site::start(Duration::from_millis(700), answer).await;
        std::fs::write(
            sb.path("scrapr.toml"),
            format!(
                "allow_private = true\nproxy = '{}'\n",
                site.url("127.0.0.1", "")
            ),
        )
        .unwrap();
        let list = write_list(&sb, "urls.txt", &urls);
        let args = ["run", "--rate", "1", "--wait", "--file", &list];
        let v = swarm(&sb, &[&args[..], options].concat()).await;
        assert_eq!((&v["paused"], &v["failed"]), (&12.into(), &0.into()), "{v}");
        assert!(site.hits().len() <= 2, "{:?}", site.hits());
    }
}

#[tokio::test]
async fn a_saved_login_is_used_once_its_site_refused_a_visitor() {
    fn answer(_: &str, _: &str) -> (u16, String) {
        (403, "<html><body>Forbidden</body></html>".to_string())
    }
    let urls: Vec<String> = (0..12)
        .map(|i| format!("http://x.com/someone{i}"))
        .collect();
    for (options, by_browser) in [(&[][..], true), (&["--static"][..], false)] {
        let sb = Sandbox::new();
        let site = Site::start(Duration::from_millis(700), answer).await;
        std::fs::create_dir_all(sb.path("profiles/default")).unwrap();
        std::fs::write(sb.path("profiles/default.sites"), "x.com\n").unwrap();
        std::fs::write(
            sb.path("scrapr.toml"),
            format!(
                "allow_private = true\nproxy = '{}'\n[browser]\nchrome_path = '{}'\n",
                site.url("127.0.0.1", ""),
                sb.path("no-chrome.exe").display()
            ),
        )
        .unwrap();
        let list = write_list(&sb, "urls.txt", &urls);
        let args = ["run", "--rate", "1", "--wait", "--file", &list];
        let v = swarm(&sb, &[&args[..], options].concat()).await;
        // Plain HTTP does not have the login, so one refusal is enough.
        let refused = site.hits().len();
        assert!(refused <= 2, "{:?}", site.hits());
        let run = v["run_id"].as_str().unwrap();
        if by_browser {
            // The others were tried in the browser, which there is not.
            assert_eq!(count(&v, "paused") as usize, refused, "{v}");
            assert_eq!(count(&v, "failed") as usize, 12 - refused, "{v}");
            let v = swarm(&sb, &["resume", "--wait", run]).await;
            assert_eq!(count(&v, "failed"), 12, "{v}");
            assert_eq!(site.hits().len(), refused, "a visitor asked again");
        } else {
            assert_eq!(count(&v, "paused"), 12, "{v}");
        }
    }
}

#[tokio::test]
async fn a_login_saved_for_any_site_is_used_once_a_visitor_was_refused() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let sb = Sandbox::new();
    let site = Site::start(Duration::ZERO, page).await;
    std::fs::create_dir_all(sb.path("profiles/default")).unwrap();
    std::fs::write(sb.path("profiles/default.sites"), "127.0.0.1\n").unwrap();
    let urls: Vec<String> = (0..5)
        .map(|i| site.url("127.0.0.1", &format!("/refuses-visitors{i}")))
        .collect();
    let list = write_list(&sb, "urls.txt", &urls);
    let args = ["run", "--allow-private", "--rate", "5", "--workers", "1"];
    let v = swarm(&sb, &[&args[..], &["--wait", "--file", &list]].concat()).await;
    assert_eq!((&v["ok"], &v["paused"]), (&4.into(), &1.into()), "{v}");
    let run = v["run_id"].as_str().unwrap();
    let v = swarm(&sb, &["resume", "--wait", run]).await;
    assert_eq!((&v["state"], &v["ok"]), (&"done".into(), &5.into()), "{v}");
    // One refusal, and each page once with the login.
    assert_eq!(site.hits().len(), 6, "{:?}", site.hits());
}

#[tokio::test]
async fn a_refusal_without_a_word_that_a_script_leads_to_pauses_its_site() {
    fn answer(_: &str, path: &str) -> (u16, String) {
        // Leads from `localhost` to the other site.
        let Some((port, code)) = path.strip_prefix("/to/").and_then(|to| to.split_once('/')) else {
            let code = path.trim_matches(|c: char| !c.is_ascii_digit());
            return (code[..3].parse().unwrap(), String::new());
        };
        let to = format!("http://127.0.0.1:{port}/{code}");
        let body = "<div id=\"root\"></div>";
        let script = format!("<script>location.href = '{to}'</script>");
        (
            200,
            format!("<html><head>{script}</head><body>{body}</body></html>"),
        )
    }
    let Some(_slot) = browser_slot().await else {
        return;
    };
    for status in [403, 429] {
        let sb = Sandbox::new();
        let site = Site::start(Duration::ZERO, answer).await;
        let urls: Vec<String> = (0..4)
            .map(|i| site.url("localhost", &format!("/to/{}/{status}{i}", site.port)))
            .collect();
        let list = write_list(&sb, "urls.txt", &urls);
        let args = ["run", "--allow-private", "--browser", "--tabs", "1"];
        let args = [&args[..], &["--rate", "20", "--wait", "--file", &list]].concat();
        let v = swarm(&sb, &args).await;
        assert_eq!(v["paused"], 4, "{v}");
        let reason = format!("blocked (HTTP {status})");
        assert_eq!(v["paused_sites"][0]["reason"], reason, "{v}");
        assert_eq!(v["paused_sites"][0]["site"], "127.0.0.1", "{v}");
        let asked = site.count("127.0.0.1");
        assert_eq!(asked.values().sum::<usize>(), 1, "{asked:?}");
    }
}

#[tokio::test]
async fn waiting_for_a_turn_is_not_loading() {
    fn answer(host: &str, path: &str) -> (u16, String) {
        let to = |how: &str| {
            let body = format!("<html><head>{how}</head><body>Moving on</body></html>");
            (200, body)
        };
        match path {
            "/http" => (302, "/page".to_string()),
            "/meta" => to("<meta http-equiv=\"refresh\" content=\"0; url=/page\">"),
            "/script" => to("<script>location.href = '/page'</script>"),
            _ => page(host, path),
        }
    }
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let site = Site::start(Duration::ZERO, answer).await;
    for from in ["/http", "/meta", "/script"] {
        let sb = Sandbox::new();
        // A turn every five seconds, for a page that may load for three.
        std::fs::write(
            sb.path("scrapr.toml"),
            "allow_private = true\n[rate_limit]\ndefault_rps = 0.2\n\
             [browser]\nnav_timeout_secs = 3\nsettle_ms = 1000\n",
        )
        .unwrap();
        let before = site.hits().len();
        let out = sb
            .run(&["fetch", "--browser", &site.url("127.0.0.1", from)])
            .await;
        let v = json(&out);
        assert_eq!(v["status"], "ok", "{from}: {v}");
        assert!(v["text"].as_str().unwrap().contains("SWARM-MARKER"), "{v}");
        let hits = site.hits().split_off(before);
        assert_eq!(hits.len(), 2, "{hits:?}");
        assert_paced(&hits, 5.0);
    }
}

#[tokio::test]
async fn a_page_that_the_browser_is_led_to_waits_for_its_turn() {
    fn answer(_: &str, path: &str) -> (u16, String) {
        match path.strip_prefix("http://www.go") {
            Some(from) => {
                let n: String = from.chars().take_while(char::is_ascii_digit).collect();
                (302, format!("http://www.target.example/{n}"))
            }
            None => page("", path),
        }
    }
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let sb = Sandbox::new();
    let site = Site::start(Duration::ZERO, answer).await;
    std::fs::write(
        sb.path("scrapr.toml"),
        format!(
            "allow_private = true\nproxy = '{}'\n",
            site.url("127.0.0.1", "")
        ),
    )
    .unwrap();
    let urls: Vec<String> = (0..8)
        .map(|i| format!("http://www.go{i}.example/"))
        .collect();
    let list = write_list(&sb, "urls.txt", &urls);
    let args = ["run", "--browser", "--tabs", "4", "--rate", "1", "--wait"];
    let v = swarm(&sb, &[&args[..], &["--file", &list]].concat()).await;
    assert_eq!(v["ok"], 8, "{v}");
    let mut hits = site.hits();
    hits.retain(|h| h.path.starts_with("http://www.target.example/") && !h.path.contains("icon"));
    hits.sort_by_key(|h| h.at);
    assert_eq!(hits.len(), 8, "{hits:?}");
    assert_paced(&hits, 1.0);
}

#[tokio::test]
async fn a_refusal_behind_a_link_counts_for_all_that_would_be_asked_alike() {
    fn answer(_: &str, path: &str) -> (u16, String) {
        if path.starts_with("http://go.example.com/") {
            return (302, "http://x.com/linked".to_string());
        }
        (403, "<html><body>Forbidden</body></html>".to_string())
    }
    let mut urls = vec!["http://go.example.com/a".to_string()];
    urls.extend((0..3).map(|i| format!("http://x.com/own{i}")));
    urls.push("https://x.com/jack/status/20".to_string());
    // The link carries the login of a cookie file, so x.com is left alone
    // for good. A saved login is not there for plain HTTP: the post goes on.
    for (in_file, reason) in [
        (true, "blocked (HTTP 403)"),
        (
            false,
            "blocked (HTTP 403); only links and pages asked for as a visitor",
        ),
    ] {
        let sb = Sandbox::new();
        let site = Site::start(Duration::ZERO, answer).await;
        let here = site.url("127.0.0.1", "");
        let mut config = format!("allow_private = true\nproxy = '{here}'\n");
        if in_file {
            std::fs::write(
                sb.path("cookies.txt"),
                "# Netscape HTTP Cookie File\n.x.com\tTRUE\t/\tFALSE\t4102444800\tauth_token\tx\n",
            )
            .unwrap();
            config += &format!("cookie_file = '{}'\n", sb.path("cookies.txt").display());
        } else {
            std::fs::create_dir_all(sb.path("profiles/default")).unwrap();
            std::fs::write(sb.path("profiles/default.sites"), "x.com\n").unwrap();
        }
        config += &format!("[x]\nembed_url = '{here}/oembed'\n");
        std::fs::write(sb.path("scrapr.toml"), config).unwrap();
        let list = write_list(&sb, "urls.txt", &urls);
        let args = ["run", "--static", "--workers", "1", "--rate", "20"];
        let v = swarm(&sb, &[&args[..], &["--wait", "--file", &list]].concat()).await;
        assert_eq!(v["paused_sites"][0]["reason"], reason, "{v}");
        let hits = site.hits();
        let pages = hits.iter().filter(|h| h.path.starts_with("http://x.com/"));
        assert_eq!(pages.count(), 1, "{hits:?}");
        let posts = hits.iter().filter(|h| h.path.contains("/oembed?"));
        assert_eq!(posts.count(), usize::from(!in_file), "{hits:?}");
    }
}

#[tokio::test]
async fn routes_behind_a_hash_are_pages_of_their_own() {
    let sb = Sandbox::new();
    let site = Site::start(Duration::ZERO, page).await;
    let urls = ["/", "/#top", "/#/guide", "/#!/api", "/#/guide"].map(|p| site.url("127.0.0.1", p));
    let list = write_list(&sb, "urls.txt", &urls);
    let args = ["run", "--allow-private", "--rate", "20", "--file", &list];
    let v = swarm(&sb, &args).await;
    assert_eq!(
        (&v["total"], &v["duplicates"]),
        (&3.into(), &2.into()),
        "{v}"
    );
    let v = until(&sb, v["run_id"].as_str().unwrap(), ended).await;
    assert_eq!(v["ok"], 3, "{v}");
}

/// X behind a proxy: it refuses its pages, and the embed service has the
/// posts. `go.example.com` leads to it.
fn x_for_visitors(_: &str, path: &str) -> (u16, String) {
    if path.starts_with("http://go.example.com/") {
        return (302, "http://x.com/jack/status/20".to_string());
    }
    // X's embed service is asked through the proxy too.
    if !path.contains("/oembed?") {
        return (403, String::new());
    }
    let id = path.rsplit_once("%2F").map_or("", |(_, id)| id);
    let id: String = id.chars().take_while(char::is_ascii_digit).collect();
    let post = format!("https://x.com/jack/status/{id}");
    let html = format!(
        "<blockquote class=\"twitter-tweet\"><p lang=\"en\" dir=\"ltr\">just setting up my \
         twttr</p>&mdash; jack (@jack) <a href=\"{post}\">March 21, 2006</a></blockquote>"
    );
    let answer = serde_json::json!({
        "url": post, "author_name": "jack", "author_url": "https://x.com/jack",
        "html": html, "type": "rich",
    });
    (200, answer.to_string())
}

#[tokio::test]
async fn posts_are_not_asked_for_once_x_refused_the_login() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let sb = Sandbox::new();
    let site = Site::start(Duration::ZERO, x_for_visitors).await;
    let here = site.url("127.0.0.1", "");
    std::fs::write(
        sb.path("cookies.txt"),
        "# Netscape HTTP Cookie File\n127.0.0.1\tFALSE\t/\tFALSE\t4102444800\tauth_token\tx\n",
    )
    .unwrap();
    std::fs::write(
        sb.path("scrapr.toml"),
        format!(
            "allow_private = true\nproxy = '{here}'\ncookie_file = '{}'\n[x]\n\
             base_url = '{here}'\nembed_url = '{here}/oembed'\n",
            sb.path("cookies.txt").display()
        ),
    )
    .unwrap();
    let urls: Vec<String> = (20..28)
        .map(|i| format!("https://x.com/jack/status/{i}"))
        .collect();
    let list = write_list(&sb, "posts.txt", &urls);
    // Two seconds between turns: time to read the first answer before the
    // next tab's turn comes, on a slow machine too.
    let args = ["run", "--tabs", "4", "--rate", "0.5", "--wait", "--file"];
    let v = swarm(&sb, &[&args[..], &[&list]].concat()).await;
    assert_eq!(v["paused_sites"][0]["site"], "x.com", "{v}");
    let hits = site.hits();
    let pages = hits.iter().filter(|h| h.path.starts_with("/jack/status/"));
    assert_eq!(pages.count(), 1, "{hits:?}");
}

#[tokio::test]
async fn what_x_says_to_a_visitor_about_a_post_holds_for_its_other_pages() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let sb = Sandbox::new();
    let site = Site::start(Duration::ZERO, x_for_visitors).await;
    let here = site.url("127.0.0.1", "");
    std::fs::write(
        sb.path("guest.txt"),
        // Not a login: x.com gives this to everybody.
        "# Netscape HTTP Cookie File\n.x.com\tTRUE\t/\tFALSE\t4102444800\tguest_id\tx\n",
    )
    .unwrap();
    std::fs::write(
        sb.path("scrapr.toml"),
        format!(
            "allow_private = true\nproxy = '{here}'\ncookie_file = '{}'\n[x]\n\
             base_url = '{here}'\nembed_url = '{here}/oembed'\n",
            sb.path("guest.txt").display()
        ),
    )
    .unwrap();
    let mut urls: Vec<String> = (20..30)
        .map(|i| format!("https://x.com/jack/status/{i}"))
        .collect();
    let args = ["run", "--workers", "1", "--tabs", "1", "--rate", "20"];
    let args = [&args[..], &["--no-cache", "--wait", "--file"]].concat();
    let list = write_list(&sb, "posts.txt", &urls);
    let v = swarm(&sb, &[&args[..], &[&list]].concat()).await;
    assert_eq!((&v["state"], &v["ok"]), (&"done".into(), &10.into()), "{v}");
    assert_eq!(v["paused_sites"], serde_json::json!([]), "{v}");
    // Pages that wait for their turn in another tab are not asked for either.
    // The turns are far enough apart to read an answer in between.
    let more = ["run", "--tabs", "4", "--rate", "0.5", "--no-cache"];
    let more = [&more[..], &["--wait", "--file"]].concat();
    let few = write_list(&sb, "few.txt", &urls[..5]);
    let before = site.hits().len();
    let v = swarm(&sb, &[&more[..], &[&few]].concat()).await;
    assert_eq!((&v["state"], &v["ok"]), (&"done".into(), &5.into()), "{v}");
    let hits = site.hits().split_off(before);
    let pages = hits.iter().filter(|h| h.path.starts_with("/jack/status/"));
    assert_eq!(pages.count(), 1, "{hits:?}");
    // The other way round: a refused page saves the posts' pages a request.
    let mut other = vec!["http://x.com/nasa".to_string()];
    other.extend(
        urls.iter()
            .map(|url| url.replace("//x.com", "//twitter.com")),
    );
    let list = write_list(&sb, "other.txt", &other);
    let few = write_list(&sb, "few-other.txt", &other[..6]);
    // Those that wait in a tab, for Chrome or for their turn, included.
    for (args, list, posts) in [(&args, &list, 10), (&more, &few, 5)] {
        let before = site.hits().len();
        let v = swarm(&sb, &[&args[..], &[list]].concat()).await;
        assert_eq!((&v["ok"], &v["paused"]), (&posts.into(), &1.into()), "{v}");
        let hits = site.hits().split_off(before);
        let pages = hits.iter().filter(|h| h.path.starts_with("/jack/status/"));
        assert_eq!(pages.count(), 0, "{hits:?}");
    }
    urls.push("http://x.com/jack".to_string());
    let list = write_list(&sb, "all.txt", &urls);
    let v = swarm(&sb, &[&args[..], &[&list]].concat()).await;
    assert_eq!((&v["ok"], &v["paused"]), (&10.into(), &1.into()), "{v}");
    assert_eq!(v["paused_sites"][0]["site"], "x.com", "{v}");
    let hits = site.hits();
    assert!(
        !hits.iter().any(|h| h.path == "http://x.com/jack"),
        "{hits:?}"
    );
}

#[tokio::test]
async fn pages_that_only_visitors_get_do_not_stop_the_posts_of_the_same_site() {
    let sb = Sandbox::new();
    let site = Site::start(Duration::ZERO, x_for_visitors).await;
    let here = site.url("127.0.0.1", "");
    std::fs::write(
        sb.path("scrapr.toml"),
        format!(
            "allow_private = true\nproxy = '{here}'\n[x]\nbase_url = '{here}'\n\
             embed_url = '{here}/oembed'\n[browser]\nchrome_path = '{}'\n",
            sb.path("no-chrome.exe").display()
        ),
    )
    .unwrap();
    let posts = (0..3).map(|i| format!("https://x.com/jack/status/2{i}"));
    for (first, saved_login) in [
        ("http://x.com/nasa", false),
        ("http://go.example.com/a", false),
        // Ordinary pages are first asked for without it. Once that is refused,
        // the next one is tried with it, which fails here for want of a Chrome.
        ("http://x.com/nasa", true),
    ] {
        if saved_login {
            std::fs::create_dir_all(sb.path("profiles/default")).unwrap();
            std::fs::write(sb.path("profiles/default.sites"), "x.com\n").unwrap();
        }
        let mut urls = vec![first.to_string()];
        urls.extend(posts.clone());
        urls.push(first.replace("nasa", "esa").replace("/a", "/b"));
        let urls: Vec<&str> = urls.iter().map(String::as_str).collect();
        let args = ["run", "--rate", "20", "--workers", "1", "--no-cache"];
        let before = site.hits().len();
        let v = swarm(&sb, &[&args[..], &["--wait"], &urls].concat()).await;
        let counts = [&v["ok"], &v["paused"], &v["failed"]];
        let failed = u8::from(saved_login);
        assert_eq!(counts, [3, 2 - failed, failed], "{v}");
        assert_eq!(v["paused_sites"][0]["site"], "x.com", "{v}");
        let hits = site.hits().split_off(before);
        let refused = hits.iter().filter(|h| h.path.starts_with("http://x.com/"));
        assert_eq!(refused.count(), 1, "{hits:?}");
    }
}

#[tokio::test]
async fn a_login_wall_that_the_browser_never_gets_past_pauses_the_site() {
    fn answer(_: &str, _: &str) -> (u16, String) {
        // Plain HTTP never gets here: see `Site::start`.
        (503, "<html><body>Unavailable</body></html>".to_string())
    }
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let sb = Sandbox::new();
    let site = Site::start(Duration::ZERO, answer).await;
    let cookies = sb.path("cookies.txt");
    std::fs::write(
        &cookies,
        "# Netscape HTTP Cookie File\n127.0.0.1\tFALSE\t/\tFALSE\t4102444800\tsid\tx\n",
    )
    .unwrap();
    let urls: Vec<String> = (0..12)
        .map(|i| site.url("127.0.0.1", &format!("/members{i}")))
        .collect();
    let urls: Vec<&str> = urls.iter().map(String::as_str).collect();
    let args = ["run", "--allow-private", "--rate", "5", "--tabs", "1"];
    let args = [&args[..], &["--wait", "--cookies"]].concat();
    let v = swarm(
        &sb,
        &[&args[..], &[cookies.to_str().unwrap()], &urls].concat(),
    )
    .await;
    assert_eq!((&v["paused"], &v["failed"]), (&12.into(), &0.into()), "{v}");
    let reason = &v["paused_sites"][0]["reason"];
    assert_eq!(reason, "login_required (HTTP 401)", "{v}");
}

#[tokio::test]
async fn pages_that_wait_for_a_tab_do_not_hold_up_other_sites() {
    fn answer(host: &str, path: &str) -> (u16, String) {
        if host == "127.0.0.1" {
            shell(host, path)
        } else {
            page(host, path)
        }
    }
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let sb = Sandbox::new();
    let site = Site::start(Duration::ZERO, answer).await;
    let mut urls: Vec<String> = (0..20)
        .map(|i| site.url("127.0.0.1", &format!("/app{i}")))
        .collect();
    urls.extend((0..20).map(|i| site.url("localhost", &format!("/plain{i}"))));
    let list = write_list(&sb, "urls.txt", &urls);
    let args = ["--rate", "10", "--tabs", "1", "--file", &list];
    let run = start(&sb, &args).await;
    let v = until(&sb, &run, ended).await;
    assert_eq!(v["ok"], 40, "{v}");
    let mut hits = site.hits();
    hits.sort_by_key(|h| h.at);
    let last_plain = hits.iter().rposition(|h| h.host == "localhost").unwrap();
    let rendered_later = hits[last_plain..]
        .iter()
        .filter(|h| h.host == "127.0.0.1")
        .count();
    assert!(rendered_later >= 8, "only {rendered_later}");
}

#[tokio::test]
async fn a_page_for_the_browser_is_not_kept_waiting_by_plain_ones() {
    fn answer(host: &str, path: &str) -> (u16, String) {
        if path == "/app" {
            shell(host, path)
        } else {
            page(host, path)
        }
    }
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let sb = Sandbox::new();
    let site = Site::start(Duration::ZERO, answer).await;
    std::fs::create_dir_all(sb.path("profiles/default")).unwrap();
    std::fs::write(sb.path("profiles/default.sites"), "127.0.0.1\n").unwrap();
    std::fs::write(
        sb.path("scrapr.toml"),
        "allow_private = true\n[browser]\nlock_timeout_secs = 18\n\
         [rate_limit]\ndefault_rps = 0.41\n",
    )
    .unwrap();
    let mut urls = vec![site.url("127.0.0.1", "/app")];
    urls.extend((0..10).map(|i| site.url("127.0.0.1", &format!("/plain{i}"))));
    let list = write_list(&sb, "urls.txt", &urls);
    let run = start(&sb, &["--file", &list]).await;
    let v = until(&sb, &run, ended).await;
    assert_eq!(v["ok"], 11, "{v}");
    let mut hits = site.hits();
    hits.sort_by_key(|h| h.at);
    let rendered = hits.iter().rposition(|h| h.path == "/app").unwrap();
    assert!((1..=8).contains(&rendered), "it was number {rendered}");
    assert_paced(&hits, 1.0 / 0.41);
}

/// The turns of a site are `period` seconds apart. A request may come late
/// for its turn, when Chrome takes its time to open a tab, but none of them
/// comes early: over any stretch the pace is kept.
fn assert_paced(hits: &[Hit], period: f64) {
    for (i, first) in hits.iter().enumerate() {
        for (n, later) in hits[i..].iter().enumerate().skip(1) {
            let took = (later.at - first.at).as_secs_f64();
            let least = (n as f64 - 0.75) * period;
            assert!(took > least, "{n} turns after {i} in {took:.1} s");
        }
    }
}

/// How many browsers are using a throwaway profile of `sb`.
#[cfg(windows)]
fn browsers_running(sb: &Sandbox) -> usize {
    std::fs::read_dir(sb.path("tmp"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| scrapr_core::profile::chrome_is_using(&e.path()))
        .count()
}

#[cfg(windows)]
async fn no_browser_is_left(sb: &Sandbox) {
    let since = Instant::now();
    while browsers_running(sb) > 0 {
        assert!(since.elapsed() < Duration::from_secs(10), "still running");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Windows only: elsewhere a browser is not tied to the process that
/// started it (see `scrapr_core::procguard`).
#[cfg(windows)]
#[tokio::test]
async fn a_killed_run_leaves_no_browser_behind() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let sb = Sandbox::new();
    let site = Site::start(Duration::ZERO, shell).await;
    let urls: Vec<String> = (0..40)
        .map(|i| site.url("127.0.0.1", &format!("/app{i}")))
        .collect();
    let list = write_list(&sb, "urls.txt", &urls);
    let run = start(&sb, &["--browser", "--rate", "4", "--file", &list]).await;
    until(&sb, &run, |v| count(v, "ok") >= 2).await;
    assert_eq!(browsers_running(&sb), 1);
    kill_worker(&sb, &run);
    no_browser_is_left(&sb).await;
    // Neither does one that is cancelled.
    let resume = ["resume", "--allow-private", "-v", "--rate", "4", &run];
    swarm(&sb, &resume).await;
    until(&sb, &run, |v| {
        v["state"] == "running" && browsers_running(&sb) > 0
    })
    .await;
    // It may have been about to start, and ends with the run's process then.
    swarm(&sb, &["cancel", &run]).await;
    no_browser_is_left(&sb).await;
}

#[tokio::test]
async fn others_get_at_the_saved_profile_while_a_run_uses_it() {
    let Some(_slot) = browser_slot().await else {
        return;
    };
    let sb = Sandbox::new();
    let site = Site::start(Duration::ZERO, shell).await;
    // As `scrapr login` leaves it, without a human here to log in.
    std::fs::create_dir_all(sb.path("profiles/default")).unwrap();
    std::fs::write(sb.path("profiles/default.sites"), "127.0.0.1\n").unwrap();
    std::fs::write(
        sb.path("scrapr.toml"),
        "allow_private = true\n[browser]\nlock_timeout_secs = 16\n\
         [rate_limit]\ndefault_rps = 2.0\n",
    )
    .unwrap();
    let urls: Vec<String> = (0..80)
        .map(|i| site.url("127.0.0.1", &format!("/app{i}")))
        .collect();
    let list = write_list(&sb, "urls.txt", &urls);
    let run = start(&sb, &["--file", &list]).await;
    until(&sb, &run, |v| count(v, "ok") >= 1).await;
    let out = sb.run(&["fetch", &site.url("127.0.0.1", "/single")]).await;
    let v = json(&out);
    assert_eq!(v["status"], "ok", "{v}");
    assert_eq!(v["method"], "browser", "{v}");
    // The run was not over, and goes on without a failure.
    let v = swarm(&sb, &["status", &run]).await;
    assert_eq!(v["state"], "running", "{v}");
    let seen = count(&v, "ok");
    let v = until(&sb, &run, |v| count(v, "ok") >= seen + 3).await;
    assert_eq!(v["failed"], 0, "{v}");
    swarm(&sb, &["cancel", &run]).await;
}

#[tokio::test]
#[ignore = "a benchmark, not a test"]
async fn benchmark() {
    let site = Site::start(Duration::from_millis(200), page).await;
    println!("200 pages on one local site, 200 ms each, 1000 requests/s allowed");
    for workers in ["1", "4", "16", "64"] {
        let sb = Sandbox::new();
        let urls: Vec<String> = (0..200)
            .map(|i| site.url("127.0.0.1", &format!("/{workers}/p{i}")))
            .collect();
        let list = write_list(&sb, "urls.txt", &urls);
        let args = ["run", "--allow-private", "--rate", "1000", "--wait"];
        let args = [&args[..], &["--workers", workers, "--file", &list]].concat();
        let begun = Instant::now();
        let v = swarm(&sb, &args).await;
        let took = begun.elapsed().as_secs_f64();
        assert_eq!(v["ok"], 200, "{v}");
        println!(
            "{workers:>2} workers: {took:6.2} s, {:6.1} pages/s",
            200.0 / took
        );
    }
}
