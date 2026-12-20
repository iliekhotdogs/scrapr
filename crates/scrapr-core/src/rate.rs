//! Per-domain rate limiting.
//!
//! One token bucket (burst 1) per registrable domain, so `www.reddit.com`
//! and `old.reddit.com` share a budget. The limiter lives in the process:
//! a long-running `scrapr mcp` server or a crawl is paced correctly, while
//! separate CLI invocations are not coordinated with each other.

use governor::{DefaultDirectRateLimiter, Quota, RateLimiter as Governor};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub struct RateLimiter {
    default_rps: f64,
    overrides: HashMap<String, f64>,
    limiters: Mutex<HashMap<String, Arc<DefaultDirectRateLimiter>>>,
}

impl std::fmt::Debug for RateLimiter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RateLimiter")
            .field("default_rps", &self.default_rps)
            .field("overrides", &self.overrides)
            .finish_non_exhaustive()
    }
}

impl RateLimiter {
    pub fn new(default_rps: f64, overrides: &BTreeMap<String, f64>) -> Self {
        Self {
            default_rps,
            overrides: overrides
                .iter()
                .map(|(k, v)| (k.trim().trim_start_matches('.').to_ascii_lowercase(), *v))
                .collect(),
            limiters: Mutex::new(HashMap::new()),
        }
    }

    /// Requests per second allowed for `host`: an exact-host override, then
    /// a registrable-domain override, then the default.
    pub fn rps_for(&self, host: &str) -> f64 {
        let host = host.to_ascii_lowercase();
        if let Some(rps) = self.overrides.get(&host) {
            return *rps;
        }
        if let Some(rps) = self.overrides.get(&registrable_domain(&host)) {
            return *rps;
        }
        self.default_rps
    }

    /// Wait until a request to `host` is allowed.
    pub async fn acquire(&self, host: &str) {
        let rps = self.rps_for(host);
        if !rps.is_finite() || rps <= 0.0 {
            return;
        }
        let key = registrable_domain(host);
        let limiter = {
            let mut map = self.limiters.lock().unwrap_or_else(|e| e.into_inner());
            match map.get(&key) {
                Some(l) => l.clone(),
                None => {
                    let period = Duration::from_secs_f64((1.0 / rps).clamp(0.000_001, 86_400.0));
                    let Some(quota) = Quota::with_period(period) else {
                        return;
                    };
                    let l = Arc::new(Governor::direct(quota));
                    map.insert(key, l.clone());
                    l
                }
            }
        };
        limiter.until_ready().await;
    }
}

/// Best-effort registrable domain (eTLD+1) without a public suffix list:
/// the last two labels, or the last three when the second-level label is a
/// generic one under a country code (`bbc.co.uk`, `abc.net.au`).
pub fn registrable_domain(host: &str) -> String {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.parse::<std::net::IpAddr>().is_ok() || host.starts_with('[') {
        return host;
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() <= 2 {
        return host;
    }
    let tld = labels[labels.len() - 1];
    let sld = labels[labels.len() - 2];
    let generic_sld = matches!(
        sld,
        "co" | "com" | "org" | "net" | "ac" | "gov" | "edu" | "ne" | "or" | "go" | "gob" | "nom"
    );
    let take = if tld.len() == 2 && generic_sld { 3 } else { 2 };
    labels[labels.len() - take..].join(".")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn registrable_domain_groups_subdomains() {
        assert_eq!(registrable_domain("www.reddit.com"), "reddit.com");
        assert_eq!(registrable_domain("old.reddit.com"), "reddit.com");
        assert_eq!(registrable_domain("reddit.com"), "reddit.com");
        assert_eq!(registrable_domain("a.b.c.example.org"), "example.org");
        assert_eq!(registrable_domain("www.bbc.co.uk"), "bbc.co.uk");
        assert_eq!(registrable_domain("news.abc.net.au"), "abc.net.au");
        assert_eq!(registrable_domain("WWW.Example.COM."), "example.com");
        assert_eq!(registrable_domain("localhost"), "localhost");
        assert_eq!(registrable_domain("127.0.0.1"), "127.0.0.1");
        assert_eq!(registrable_domain("youtu.be"), "youtu.be");
    }

    #[test]
    fn overrides_match_exact_host_then_domain() {
        let mut o = BTreeMap::new();
        o.insert("reddit.com".to_string(), 0.5);
        o.insert("api.example.com".to_string(), 10.0);
        let rl = RateLimiter::new(1.0, &o);
        assert_eq!(rl.rps_for("www.reddit.com"), 0.5);
        assert_eq!(rl.rps_for("OLD.reddit.com"), 0.5);
        assert_eq!(rl.rps_for("api.example.com"), 10.0);
        assert_eq!(rl.rps_for("www.example.com"), 1.0);
        assert_eq!(rl.rps_for("other.org"), 1.0);
    }

    #[tokio::test]
    async fn requests_to_one_domain_are_spaced_out() {
        // 10 rps -> 100 ms between requests; 4 requests need >= 300 ms.
        let rl = RateLimiter::new(10.0, &BTreeMap::new());
        let start = Instant::now();
        for host in [
            "a.example.com",
            "b.example.com",
            "example.com",
            "a.example.com",
        ] {
            rl.acquire(host).await;
        }
        let elapsed = start.elapsed();
        assert!(
            elapsed >= Duration::from_millis(280),
            "too fast: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_millis(2000),
            "too slow: {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn different_domains_do_not_wait_for_each_other() {
        let rl = RateLimiter::new(0.5, &BTreeMap::new());
        let start = Instant::now();
        rl.acquire("one.example").await;
        rl.acquire("two.example").await;
        rl.acquire("three.example").await;
        assert!(start.elapsed() < Duration::from_millis(500));
    }

    #[tokio::test]
    async fn zero_rps_disables_limiting() {
        let rl = RateLimiter::new(0.0, &BTreeMap::new());
        let start = Instant::now();
        for _ in 0..50 {
            rl.acquire("example.com").await;
        }
        assert!(start.elapsed() < Duration::from_millis(200));
    }
}
