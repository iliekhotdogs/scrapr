//! Per-domain rate limiting.
//!
//! One budget (burst 1) per registrable domain, so `www.reddit.com` and
//! `old.reddit.com` share it. All scrapr processes with the same home
//! directory share it too: the next free moment of each domain is a row in
//! `<home>/rate.db`, and a request reserves its turn there (see
//! [`SharedSlots`]). No process owns the file. When it cannot be used, the
//! limiter falls back to pacing this process alone.

use governor::{DefaultDirectRateLimiter, Quota, RateLimiter as Governor};
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions, SqliteSynchronous,
};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How long a site is left alone after HTTP 429 when it does not say.
pub const DEFAULT_PAUSE: Duration = Duration::from_secs(60);
/// The longest pause a `Retry-After` can ask for.
const MAX_PAUSE: Duration = Duration::from_secs(3600);
/// A turn further ahead than this is not a queue but a clock that was set
/// back; it is ignored.
const MAX_AHEAD_US: i64 = 3_600_000_000;

fn now_us() -> i64 {
    chrono::Utc::now().timestamp_micros()
}

/// The time between two turns.
fn period_of(rps: f64) -> Duration {
    Duration::from_secs_f64((1.0 / rps).clamp(0.000_001, 86_400.0))
}

fn micros(d: Duration) -> i64 {
    i64::try_from(d.as_micros()).unwrap_or(i64::MAX)
}

/// The turns of every domain, in an SQLite file shared between processes.
struct SharedSlots {
    path: PathBuf,
    /// Opened on first use. A failure is not remembered: the next request
    /// tries again.
    pool: tokio::sync::OnceCell<SqlitePool>,
    /// The failure was reported.
    complained: AtomicBool,
}

/// A turn is further away than the caller can wait: by this much.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TooFar(pub Duration);

impl SharedSlots {
    async fn open(path: &Path) -> Result<SqlitePool, sqlx::Error> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(sqlx::Error::Io)?;
        }
        let opts = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            // Losing the last turns in a power cut does no harm.
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(Duration::from_secs(10));
        // One connection: tasks of one process line up here instead of
        // fighting over the file's write lock.
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(60));
        let schema = "CREATE TABLE IF NOT EXISTS domains (
                domain       TEXT PRIMARY KEY,
                next_slot    INTEGER NOT NULL DEFAULT 0,
                paused_until INTEGER NOT NULL DEFAULT 0
            )";
        crate::sqlite::open(pool, opts, &[schema]).await
    }

    async fn pool(&self) -> Option<&SqlitePool> {
        match self.pool.get_or_try_init(|| Self::open(&self.path)).await {
            Ok(pool) => Some(pool),
            Err(e) => {
                if !self.complained.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        "cannot open {}: {e}; requests are paced within this process only",
                        self.path.display()
                    );
                }
                None
            }
        }
    }

    /// Take the next free turn of `domain` and say how long it is until
    /// then. Turns are `period_us` apart, whoever takes them. A turn that is
    /// more than `most_us` away is not taken.
    async fn reserve(
        &self,
        domain: &str,
        period_us: i64,
        most_us: i64,
    ) -> Option<Result<Duration, TooFar>> {
        let length = |us: i64| Duration::from_micros(us.max(0).unsigned_abs());
        let pool = self.pool().await?;
        let taken = async {
            // The write lock comes first and the clock is read under it, so
            // no two turns are worked out from the same state.
            let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
            let now = now_us();
            let next: Option<(i64,)> =
                sqlx::query_as("SELECT next_slot FROM domains WHERE domain = ?")
                    .bind(domain)
                    .fetch_optional(&mut *tx)
                    .await?;
            let slot = next
                .map(|(at,)| at)
                .filter(|at| *at - now < MAX_AHEAD_US.max(period_us.saturating_mul(100)))
                .map_or(now, |at| at.max(now));
            if slot - now > most_us {
                tx.rollback().await?;
                return Ok(Err(TooFar(length(slot - now))));
            }
            sqlx::query(
                "INSERT INTO domains (domain, next_slot) VALUES (?, ?)
                 ON CONFLICT(domain) DO UPDATE SET next_slot = excluded.next_slot",
            )
            .bind(domain)
            .bind(slot.saturating_add(period_us))
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            Ok::<_, sqlx::Error>(Ok(length(slot - now_us())))
        }
        .await;
        match taken {
            Ok(answer) => Some(answer),
            Err(e) => {
                tracing::warn!("the shared rate limiter failed: {e}");
                None
            }
        }
    }

    async fn pause(&self, domain: &str, until_us: i64) {
        let Some(pool) = self.pool().await else {
            return;
        };
        let done = sqlx::query(
            "INSERT INTO domains (domain, paused_until) VALUES (?, ?)
             ON CONFLICT(domain) DO UPDATE
             SET paused_until = max(paused_until, excluded.paused_until)",
        )
        .bind(domain)
        .bind(until_us)
        .execute(pool)
        .await;
        if let Err(e) = done {
            tracing::warn!("the shared rate limiter failed: {e}");
        }
    }

    async fn paused_until(&self, domain: &str) -> Option<i64> {
        let pool = self.pool().await?;
        sqlx::query_as::<_, (i64,)>("SELECT paused_until FROM domains WHERE domain = ?")
            .bind(domain)
            .fetch_optional(pool)
            .await
            .ok()
            .flatten()
            .map(|(at,)| at)
    }
}

/// The error of a request that was not made because of [`RateLimiter::stop`].
pub const SITE_STOPPED: &str = "not requested: the site refused earlier requests of this run";

pub struct RateLimiter {
    default_rps: f64,
    overrides: HashMap<String, f64>,
    limiters: Mutex<HashMap<String, Arc<DefaultDirectRateLimiter>>>,
    shared: Option<SharedSlots>,
    /// Sites this process makes no more requests to.
    stopped: Mutex<HashSet<String>>,
    /// The sites that links from elsewhere are not followed to.
    closed_to_links: Mutex<HashSet<String>>,
    /// The ways into a site that an adapter was turned away on.
    closed_ways: Mutex<HashSet<String>>,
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
            shared: None,
            stopped: Mutex::new(HashSet::new()),
            closed_to_links: Mutex::new(HashSet::new()),
            closed_ways: Mutex::new(HashSet::new()),
        }
    }

    /// Share the budget with every other process that uses `path`. The file
    /// is opened (and created) on the first request that has to be paced.
    pub fn shared_at(mut self, path: impl Into<PathBuf>) -> Self {
        self.shared = Some(SharedSlots {
            path: path.into(),
            pool: tokio::sync::OnceCell::new(),
            complained: AtomicBool::new(false),
        });
        self
    }

    /// The site told scrapr to slow down (HTTP 429): note it for the runs
    /// that ask [`RateLimiter::paused_for`]. Single fetches go on as before.
    pub async fn pause(&self, host: &str, retry_after: Option<Duration>) {
        if let Some(shared) = &self.shared {
            let pause = retry_after.unwrap_or(DEFAULT_PAUSE).min(MAX_PAUSE);
            let until = now_us().saturating_add(i64::try_from(pause.as_micros()).unwrap_or(0));
            shared.pause(&registrable_domain(host), until).await;
        }
    }

    /// How much longer `host` asked to be left alone, if it did.
    pub async fn paused_for(&self, host: &str) -> Option<Duration> {
        let until = self
            .shared
            .as_ref()?
            .paused_until(&registrable_domain(host))
            .await?;
        let left = (until - now_us()).min(i64::try_from(MAX_PAUSE.as_micros()).ok()?);
        (left > 0).then(|| Duration::from_micros(left.unsigned_abs()))
    }

    /// Make no more requests to the site of `host` from this process.
    pub fn stop(&self, host: &str) {
        self.stopped
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(registrable_domain(host));
    }

    /// Whether [`RateLimiter::stop`] was called for the site of `host`. To
    /// be asked after [`RateLimiter::acquire`], which may have waited long.
    pub fn is_stopped(&self, host: &str) -> bool {
        let stopped = self.stopped.lock().unwrap_or_else(|e| e.into_inner());
        !stopped.is_empty() && stopped.contains(&registrable_domain(host))
    }

    /// Follow no more links from other sites to the site of `host`.
    pub fn close_to_links(&self, host: &str) {
        self.closed_to_links
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(registrable_domain(host));
    }

    /// Whether [`RateLimiter::close_to_links`] was called for the site of
    /// `host`.
    pub fn is_closed_to_links(&self, host: &str) -> bool {
        let closed = self
            .closed_to_links
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        !closed.is_empty() && closed.contains(&registrable_domain(host))
    }

    /// An adapter was turned away on this way into a site (a server, asked
    /// with a login or without one): make no more requests on it, those that
    /// wait for their turn included.
    pub fn close_way(&self, way: &str) {
        self.closed_ways
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(way.to_string());
    }

    /// Whether [`RateLimiter::close_way`] was called for `way`.
    pub fn is_way_closed(&self, way: &str) -> bool {
        self.closed_ways
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(way)
    }

    /// Whether a request that began at the host `from` must not go to
    /// `host`: the site is left alone, or it is closed to links and this is
    /// one, or the like of one (`visitor`).
    pub fn is_off_limits(&self, host: &str, from: &str, visitor: bool) -> bool {
        self.is_stopped(host)
            || (self.is_closed_to_links(host)
                && (visitor || registrable_domain(host) != registrable_domain(from)))
    }

    /// Close the shared file, if it was opened.
    pub async fn close(&self) {
        if let Some(pool) = self.shared.as_ref().and_then(|s| s.pool.get()) {
            pool.close().await;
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
        let _ = self.acquire_within(host, None).await;
    }

    /// Take the next turn of `host` and say when it comes, without waiting
    /// for it.
    pub async fn take_turn(&self, host: &str) -> Instant {
        let rps = self.rps_for(host);
        if let Some(shared) = &self.shared
            && rps.is_finite()
            && rps > 0.0
        {
            let (key, period_us) = (registrable_domain(host), micros(period_of(rps)).max(1));
            if let Some(Ok(wait)) = shared.reserve(&key, period_us, i64::MAX).await {
                return Instant::now() + wait;
            }
        }
        self.acquire(host).await;
        Instant::now()
    }

    /// Wait until a request to `host` is allowed, if that is no longer than
    /// `most` from now. Otherwise no turn is taken and nothing waited for.
    pub async fn acquire_within(&self, host: &str, most: Option<Duration>) -> Result<(), TooFar> {
        let rps = self.rps_for(host);
        if !rps.is_finite() || rps <= 0.0 {
            return Ok(());
        }
        let key = registrable_domain(host);
        let period = period_of(rps);
        if let Some(shared) = &self.shared {
            let period_us = micros(period).max(1);
            let most_us = most.map_or(i64::MAX, micros);
            if let Some(answer) = shared.reserve(&key, period_us, most_us).await {
                let wait = answer?;
                if !wait.is_zero() {
                    tokio::time::sleep(wait).await;
                }
                return Ok(());
            }
        }
        let limiter = {
            let mut map = self.limiters.lock().unwrap_or_else(|e| e.into_inner());
            match map.get(&key) {
                Some(l) => l.clone(),
                None => {
                    let Some(quota) = Quota::with_period(period) else {
                        return Ok(());
                    };
                    let l = Arc::new(Governor::direct(quota));
                    map.insert(key, l.clone());
                    l
                }
            }
        };
        match most {
            None => limiter.until_ready().await,
            Some(most) => tokio::time::timeout(most, limiter.until_ready())
                .await
                .map_err(|_| TooFar(period))?,
        }
        Ok(())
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
    async fn limiters_on_one_file_share_the_budget() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("sub").join("rate.db");
        let make = || Arc::new(RateLimiter::new(20.0, &BTreeMap::new()).shared_at(&file));
        // Two limiters stand in for two processes: 8 turns of 50 ms.
        let (a, b) = (make(), make());
        let start = Instant::now();
        let mut tasks = tokio::task::JoinSet::new();
        for i in 0..8 {
            let limiter = if i % 2 == 0 { a.clone() } else { b.clone() };
            tasks.spawn(async move { limiter.acquire("www.example.com").await });
        }
        tasks.join_all().await;
        let elapsed = start.elapsed();
        assert!(elapsed >= Duration::from_millis(340), "{elapsed:?}");
        // Another domain does not wait for this one.
        let start = Instant::now();
        a.acquire("other.example").await;
        assert!(start.elapsed() < Duration::from_millis(500));
        a.close().await;
        b.close().await;
    }

    #[tokio::test]
    async fn a_pause_is_seen_by_the_other_processes_and_ends() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("rate.db");
        let a = RateLimiter::new(100.0, &BTreeMap::new()).shared_at(&file);
        let b = RateLimiter::new(100.0, &BTreeMap::new()).shared_at(&file);
        assert_eq!(b.paused_for("example.com").await, None);
        a.pause("www.example.com", Some(Duration::from_secs(30)))
            .await;
        let left = b.paused_for("example.com").await.unwrap();
        assert!(left > Duration::from_secs(25) && left <= Duration::from_secs(30));
        // A shorter pause does not cut a longer one short.
        b.pause("example.com", Some(Duration::from_millis(1))).await;
        assert!(a.paused_for("example.com").await.unwrap() > Duration::from_secs(25));
        assert_eq!(a.paused_for("other.example").await, None);
        a.pause("short.example", Some(Duration::from_millis(5)))
            .await;
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(a.paused_for("short.example").await, None);
        // A turn is still given out: only swarm runs heed a pause.
        a.acquire("example.com").await;
        a.close().await;
        b.close().await;
    }

    #[tokio::test]
    async fn a_turn_too_far_ahead_is_not_taken() {
        let dir = tempfile::tempdir().unwrap();
        let rl = RateLimiter::new(1.0, &BTreeMap::new()).shared_at(dir.path().join("rate.db"));
        rl.acquire("example.com").await;
        let start = Instant::now();
        let most = Some(Duration::from_millis(300));
        for _ in 0..3 {
            let TooFar(by) = rl.acquire_within("example.com", most).await.unwrap_err();
            assert!(by > Duration::from_millis(300) && by <= Duration::from_secs(1));
        }
        assert!(start.elapsed() < Duration::from_millis(600), "no waiting");
        let most = Some(Duration::from_secs(5));
        rl.acquire_within("example.com", most).await.unwrap();
        // One that is taken in advance is not given to anybody else.
        let turn = rl.take_turn("example.com").await;
        let TooFar(next) = rl
            .acquire_within("example.com", Some(Duration::ZERO))
            .await
            .unwrap_err();
        let gap = (Instant::now() + next).duration_since(turn);
        assert!(gap > Duration::from_millis(900), "{gap:?}");
        assert!(start.elapsed() < Duration::from_millis(1500), "{start:?}");
        rl.close().await;
    }

    #[tokio::test]
    async fn an_unusable_file_leaves_the_process_pacing_itself() {
        let dir = tempfile::tempdir().unwrap();
        // A directory where the file should be.
        let rl = RateLimiter::new(20.0, &BTreeMap::new()).shared_at(dir.path());
        let start = Instant::now();
        for _ in 0..3 {
            rl.acquire("example.com").await;
        }
        assert!(start.elapsed() >= Duration::from_millis(90));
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
