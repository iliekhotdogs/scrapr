//! Helpers for tests that run the real `scrapr` binary.
#![allow(dead_code)]

/// The stand-in for yt-dlp, shared with the core tests.
#[path = "../../../scrapr-core/tests/common/fake_yt_dlp.rs"]
pub mod fake_yt_dlp;

use std::path::PathBuf;
use std::process::{Output, Stdio};
use tempfile::TempDir;
use tokio::sync::{Semaphore, SemaphorePermit};

/// Each browser test starts its own Chrome; keep the number running sane.
static BROWSER_GATE: Semaphore = Semaphore::const_new(3);

/// Take a slot for a test that needs a browser, or `None` when there is
/// none installed (the test is then skipped with a notice). Set
/// SCRAPR_REQUIRE_BROWSER=1 to make a missing browser a failure.
pub async fn browser_slot() -> Option<SemaphorePermit<'static>> {
    if scrapr_core::config::find_chrome(&scrapr_core::Config::default().browser).is_none() {
        if std::env::var_os("SCRAPR_REQUIRE_BROWSER").is_some_and(|v| v == "1") {
            panic!("SCRAPR_REQUIRE_BROWSER=1 but no Chrome or Edge was found");
        }
        eprintln!("SKIPPED: no Chrome or Edge found, browser test not run");
        return None;
    }
    Some(BROWSER_GATE.acquire().await.expect("gate"))
}

/// A private scrapr home directory, so tests never see (or touch) the
/// user's real config, cache or browser profiles.
pub struct Sandbox {
    pub home: TempDir,
}

impl Sandbox {
    pub fn new() -> Self {
        Self {
            home: tempfile::tempdir().expect("temp home"),
        }
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.home.path().join(name)
    }

    pub fn command(&self) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_scrapr"));
        cmd.env("SCRAPR_HOME", self.home.path())
            .env_remove("SCRAPR_CONFIG")
            .env_remove("SCRAPR_CHROME")
            .env_remove("SCRAPR_YT_DLP")
            .stdin(Stdio::null())
            .kill_on_drop(true);
        cmd
    }

    pub async fn run(&self, args: &[&str]) -> Output {
        self.command()
            .args(args)
            .output()
            .await
            .expect("scrapr binary runs")
    }
}

pub fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

pub fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

pub fn json(out: &Output) -> serde_json::Value {
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout is not JSON ({e}):\n{}\nstderr:\n{}",
            stdout(out),
            stderr(out)
        )
    })
}

pub fn code(out: &Output) -> i32 {
    out.status.code().expect("exit code")
}

/// Every key of the result schema, as listed in the PRD.
pub const SCHEMA_KEYS: [&str; 16] = [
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
];

/// Assert `v` is a well-formed result object.
pub fn assert_schema(v: &serde_json::Value) {
    let obj = v.as_object().expect("result is an object");
    for key in SCHEMA_KEYS {
        assert!(obj.contains_key(key), "missing key `{key}` in {v}");
    }
    let status = v["status"].as_str().expect("status is a string");
    assert!(
        [
            "ok",
            "blocked",
            "login_required",
            "not_found",
            "timeout",
            "error"
        ]
        .contains(&status),
        "bad status {status}"
    );
    let method = v["method"].as_str().expect("method is a string");
    assert!(
        ["static", "browser", "reddit_json", "yt_dlp"].contains(&method),
        "bad method {method}"
    );
    let adapter = v["adapter"].as_str().expect("adapter is a string");
    assert!(
        ["generic", "reddit", "youtube", "x"].contains(&adapter),
        "bad adapter {adapter}"
    );
    assert!(v["url"].is_string() && v["final_url"].is_string());
    assert!(v["text"].is_string() && v["markdown"].is_string());
    assert!(v["links"].is_array() && v["warnings"].is_array());
    assert!(v["data"].is_object());
    assert!(v["cached"].is_boolean());
    let fetched_at = v["fetched_at"].as_str().expect("fetched_at is a string");
    assert!(
        fetched_at.len() >= 20 && fetched_at.contains('T'),
        "fetched_at is not RFC 3339: {fetched_at}"
    );
    if status == "ok" {
        assert!(v["error"].is_null(), "ok result with an error: {v}");
        let hash = v["content_hash"].as_str().expect("ok result has a hash");
        assert!(hash.starts_with("sha256:") && hash.len() == 71, "{hash}");
    } else {
        assert!(
            v["error"].is_string(),
            "failed result without an error: {v}"
        );
        assert_eq!(v["text"], "", "failed result carries text: {v}");
    }
}

/// A page with enough prose for the readability pass to accept it.
pub fn article_html(title: &str, marker: &str) -> String {
    format!(
        r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8"><title>{title}</title></head>
<body>
<nav><a href="/">Home</a> <a href="/about">About</a></nav>
<article>
<h1>{title}</h1>
<p>{marker} This is the first paragraph of a test article. It has several sentences so that
the readability pass recognises it as real content rather than boilerplate or navigation.</p>
<p>The second paragraph continues the story with more detail about the subject, adding enough
words that the page is clearly an article. It links to <a href="/next">the next page</a>.</p>
<p>A third paragraph rounds things off. Nothing here is important, but there is plenty of it,
which is exactly what a test fixture needs in order to look like a normal web page.</p>
</article>
</body></html>"#
    )
}
