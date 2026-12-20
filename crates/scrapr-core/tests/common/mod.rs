//! Shared helpers for integration tests.
#![allow(dead_code)]

pub mod fake_yt_dlp;

use scrapr_core::config::find_chrome;
use scrapr_core::{Config, Paths, Scrapr};
use tempfile::TempDir;
use tokio::sync::{Semaphore, SemaphorePermit};

/// Each browser test starts its own Chrome; keep the number running at
/// once sane.
static BROWSER_GATE: Semaphore = Semaphore::const_new(4);

/// Take a slot for a browser test, or `None` when there is no browser (the
/// test is then skipped with a notice). Set SCRAPR_REQUIRE_BROWSER=1 to
/// make a missing browser a failure instead.
pub async fn browser_slot() -> Option<SemaphorePermit<'static>> {
    if find_chrome(&Config::default().browser).is_none() {
        if std::env::var_os("SCRAPR_REQUIRE_BROWSER").is_some_and(|v| v == "1") {
            panic!("SCRAPR_REQUIRE_BROWSER=1 but no Chrome or Edge was found");
        }
        eprintln!("SKIPPED: no Chrome or Edge found, browser test not run");
        return None;
    }
    Some(BROWSER_GATE.acquire().await.expect("gate"))
}

/// The text of a file under `tests/fixtures`.
pub fn fixture(name: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// A config suited to tests against a local mock server: private addresses
/// allowed, no rate limiting, fast retries, no cache unless asked for.
pub fn test_config() -> Config {
    let mut c = Config {
        allow_private: true,
        retry_backoff_ms: 10,
        timeout_secs: 10,
        ..Config::default()
    };
    c.rate_limit.default_rps = 0.0;
    c.cache.enabled = false;
    c
}

/// An engine with its own throwaway home directory.
pub async fn engine_with(config: Config) -> (Scrapr, TempDir) {
    let home = tempfile::tempdir().expect("temp home");
    let engine = Scrapr::new(config, Paths::with_home(home.path()))
        .await
        .expect("engine");
    (engine, home)
}

pub async fn engine() -> (Scrapr, TempDir) {
    engine_with(test_config()).await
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
<footer><a href="https://other.example.org/">Elsewhere</a></footer>
</body></html>"#
    )
}
