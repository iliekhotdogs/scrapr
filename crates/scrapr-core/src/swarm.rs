//! Fetching many URLs at once, in a process of its own.
//!
//! A run is a list of jobs (one per distinct URL) in `<home>/swarm.db`.
//! [`Swarm::create`] writes it down, [`Swarm::work`] carries it out, and
//! any process can look at it, cancel it or read its results meanwhile.
//!
//! * One process works on a run. It holds `<home>/swarm/<run>.lock` while
//!   it does, so whether a run is alive is a question to the operating
//!   system and not to a timestamp. The jobs it is busy with are leased to
//!   it in the database; when it dies, its lock and with it its leases are
//!   void, and [`Swarm::prepare_resume`] puts those jobs back in line.
//! * Every job is tried over plain HTTP first and moves on to the lane of
//!   browser tabs only if the page needs one. Each lane has its own limit.
//! * Sites take turns, and one site gets no more workers than its request
//!   rate can keep busy. The rate itself is shared with every other scrapr
//!   process (see [`crate::rate`]).
//! * A site that answers 403 or 429, or that wants a login, is left alone
//!   for the rest of the run. Its remaining jobs are set aside as `paused`.
//!
//! The database holds URLs, fetch options, command-line flags and results. It
//! never holds the configuration, headers, cookies, passwords or keys.

use crate::adapters::{Route, X_VISITORS, has_adapter, is_ordinary, reddit, route, youtube};
use crate::config::{Config, Paths};
use crate::engine::{
    FetchOptions, FirstStep, HeavyFetch, Mode, Scrapr, parse_target_url, refusal_text,
};
use crate::error::{Result, ScraprError};
use crate::http::is_passing_status;
use crate::profile::{ProfileLock, site_key};
use crate::result::{AdapterKind, FetchResult, Method, Status, now_rfc3339};
use serde::Serialize;
use sqlx::sqlite::{
    SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions, SqliteSynchronous,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::task::JoinSet;
use url::Url;

/// Most URLs one run takes.
pub const MAX_URLS: usize = 10_000;
pub const MAX_WORKERS: usize = 64;
pub const MAX_TABS: usize = 4;
pub const MAX_ATTEMPTS: u32 = 3;

/// How long the process that works on a new run may take to show up.
const START_GRACE_MS: i64 = 15_000;
/// How long one step of a job (plain HTTP, or the browser) may take.
const STEP_LIMIT: Duration = Duration::from_secs(300);
/// How often a running swarm looks for a cancellation and for sites whose
/// pause is over.
const TICK: Duration = Duration::from_millis(250);
/// Pages of one site that may wait for a tab, per tab, before no more of the
/// site's are fetched.
const BACKLOG_PER_TAB: usize = 4;
/// Pages of all sites that may wait for a tab: they are held in memory.
const MOST_BACKLOG: usize = 256;

fn db(e: sqlx::Error) -> ScraprError {
    ScraprError::Other(format!("swarm database: {e}"))
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// The limits of a run and how its pages are fetched.
#[derive(Debug, Clone)]
pub struct SwarmOptions {
    /// Jobs in the plain HTTP lane at a time.
    pub workers: usize,
    /// Browser tabs at a time.
    pub tabs: usize,
    /// How often a job is tried when it fails for a passing reason.
    pub attempts: u32,
    pub fetch: FetchOptions,
    /// Kept with the run for whoever resumes it (see [`Swarm::flags`]).
    /// Nothing secret belongs here.
    pub flags: Vec<String>,
}

impl Default for SwarmOptions {
    fn default() -> Self {
        Self {
            workers: 16,
            tabs: 2,
            attempts: 2,
            fetch: FetchOptions::default(),
            flags: Vec::new(),
        }
    }
}

impl SwarmOptions {
    pub fn validate(&self) -> Result<()> {
        for (name, value, most) in [
            ("workers", self.workers, MAX_WORKERS),
            ("tabs", self.tabs, MAX_TABS),
            ("attempts", self.attempts as usize, MAX_ATTEMPTS as usize),
        ] {
            if !(1..=most).contains(&value) {
                return Err(ScraprError::Config(format!(
                    "{name} must be between 1 and {most}, got {value}"
                )));
            }
        }
        for s in &self.fetch.selectors {
            s.validate()?;
        }
        Ok(())
    }
}

/// A swarm never runs without a request rate.
fn check_rates(config: &Config) -> Result<()> {
    let limit = &config.rate_limit;
    let unlimited = |rps: f64| !rps.is_finite() || rps <= 0.0;
    if unlimited(limit.default_rps) {
        return Err(ScraprError::Config(
            "a swarm needs a request rate, but rate_limit.default_rps (or --rate) is 0".into(),
        ));
    }
    if let Some((domain, _)) = limit.domains.iter().find(|(_, rps)| unlimited(**rps)) {
        return Err(ScraprError::Config(format!(
            "a swarm needs a request rate, but rate_limit.domains sets `{domain}` to 0"
        )));
    }
    Ok(())
}

/// The site a URL counts towards. The addresses the site adapters know
/// count as the site they lead to (`youtu.be`, `redd.it`, `twitter.com`).
fn site_of(url: &Url) -> String {
    match route(url) {
        Route::Reddit => "reddit.com".into(),
        Route::Youtube(_) => "youtube.com".into(),
        Route::X(_) => "x.com".into(),
        Route::Generic => site_key(url.host_str().unwrap_or("")),
    }
}

/// What [`Swarm::create`] made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NewRun {
    pub run_id: String,
    /// Jobs: distinct URLs.
    pub total: usize,
    /// URLs left out because they were in the list already.
    pub duplicates: usize,
}

/// A site a run no longer asks for anything.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PausedSite {
    pub site: String,
    pub reason: String,
}

/// How a run stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunStatus {
    pub run_id: String,
    /// `starting`, `running`, `interrupted` (its process is gone; it can be
    /// resumed), `done`, `paused` (finished, except for the sites that
    /// refused; it can be resumed) or `cancelled`.
    pub state: String,
    pub created_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub workers: i64,
    pub tabs: i64,
    pub attempts: i64,
    pub total: i64,
    pub queued: i64,
    pub running: i64,
    pub ok: i64,
    pub failed: i64,
    pub paused: i64,
    pub cancelled: i64,
    pub paused_sites: Vec<PausedSite>,
    /// Why the run could not go on, if it could not.
    pub error: Option<String>,
}

impl RunStatus {
    /// Is a process working on it, or about to?
    pub fn is_active(&self) -> bool {
        matches!(self.state.as_str(), "starting" | "running")
    }
}

/// Which jobs [`Swarm::results`] lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum JobFilter {
    /// Every job that has a result.
    #[default]
    Finished,
    Ok,
    Failed,
    Paused,
    Cancelled,
}

impl JobFilter {
    pub const ALL: [Self; 5] = [
        JobFilter::Finished,
        JobFilter::Ok,
        JobFilter::Failed,
        JobFilter::Paused,
        JobFilter::Cancelled,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            JobFilter::Finished => "finished",
            JobFilter::Ok => "ok",
            JobFilter::Failed => "failed",
            JobFilter::Paused => "paused",
            JobFilter::Cancelled => "cancelled",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|f| f.as_str() == name)
    }
}

/// One job that came to an end.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct JobRecord {
    /// Its place in the order in which jobs ended: where to go on reading.
    pub seq: i64,
    /// Its place in the list of distinct URLs, from 0.
    pub index: i64,
    pub url: String,
    /// `done`, `paused` or `cancelled`.
    pub state: String,
    pub attempts: i64,
    /// What the fetch returned; null for a job that was never tried.
    pub result: Option<FetchResult>,
}

/// The runs in one home directory.
#[derive(Debug, Clone)]
pub struct Swarm {
    pool: SqlitePool,
    paths: Paths,
}

const SCHEMA: [&str; 4] = [
    "CREATE TABLE IF NOT EXISTS runs (
        id          TEXT PRIMARY KEY,
        state       TEXT NOT NULL,
        created_at  TEXT NOT NULL,
        started_at  TEXT,
        finished_at TEXT,
        starts_by   INTEGER NOT NULL,
        cancel      INTEGER NOT NULL DEFAULT 0,
        workers     INTEGER NOT NULL,
        tabs        INTEGER NOT NULL,
        attempts    INTEGER NOT NULL,
        options     TEXT NOT NULL,
        flags       TEXT NOT NULL,
        last_seq    INTEGER NOT NULL DEFAULT 0,
        error       TEXT
    )",
    "CREATE TABLE IF NOT EXISTS jobs (
        run_id        TEXT NOT NULL,
        idx           INTEGER NOT NULL,
        url           TEXT NOT NULL,
        site          TEXT NOT NULL,
        state         TEXT NOT NULL DEFAULT 'queued',
        attempts      INTEGER NOT NULL DEFAULT 0,
        lease_owner   TEXT,
        seq           INTEGER,
        result_status TEXT,
        result        TEXT,
        PRIMARY KEY (run_id, idx),
        UNIQUE (run_id, url)
    )",
    "CREATE INDEX IF NOT EXISTS jobs_seq ON jobs (run_id, seq)",
    "CREATE TABLE IF NOT EXISTS paused_sites (
        run_id TEXT NOT NULL,
        site   TEXT NOT NULL,
        reason TEXT NOT NULL,
        PRIMARY KEY (run_id, site)
    )",
];

/// The highest `seq` a job of run `?` ever had. Numbers are not given out
/// twice, not even when a resumed job loses its own, so that who reads on
/// after the last number seen misses nothing.
macro_rules! last_seq {
    ($run:literal) => {
        concat!(
            "(SELECT max(r.last_seq, coalesce((SELECT max(j.seq) FROM jobs j
                 WHERE j.run_id = r.id), 0)) FROM runs r WHERE r.id = ",
            $run,
            ")"
        )
    };
}

impl Swarm {
    pub async fn open(paths: &Paths) -> Result<Self> {
        std::fs::create_dir_all(&paths.home)?;
        let opts = SqliteConnectOptions::new()
            .filename(paths.swarm_db())
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            // A power cut may cost the last results (they are fetched again
            // on resume), never the file.
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(Duration::from_secs(10));
        let pool = SqlitePoolOptions::new().max_connections(1);
        let pool = crate::sqlite::open(pool, opts, &SCHEMA).await.map_err(db)?;
        Ok(Self {
            pool,
            paths: paths.clone(),
        })
    }

    pub async fn close(&self) {
        self.pool.close().await;
    }

    fn lock_path(&self, run: &str) -> PathBuf {
        self.paths.swarm_dir().join(format!("{run}.lock"))
    }

    /// Where the process that works on `run` writes its messages.
    pub fn log_path(&self, run: &str) -> PathBuf {
        self.paths.swarm_dir().join(format!("{run}.log"))
    }

    /// The run's lock, if nobody is working on it.
    async fn try_lock(&self, run: &str, wait: Duration) -> Result<Option<ProfileLock>> {
        Ok(ProfileLock::acquire(&self.lock_path(run), wait).await?)
    }

    /// Ids become part of file names, so only known ones are let through.
    async fn check_known(&self, run: &str) -> Result<()> {
        let known: Option<(i64,)> = sqlx::query_as("SELECT 1 FROM runs WHERE id = ?")
            .bind(run)
            .fetch_optional(&self.pool)
            .await
            .map_err(db)?;
        match known {
            Some(_) => Ok(()),
            None => Err(ScraprError::Other(format!("there is no run `{run}`"))),
        }
    }

    /// Write down a new run. Nothing is fetched until [`Swarm::work`].
    pub async fn create(
        &self,
        config: &Config,
        urls: &[String],
        opts: &SwarmOptions,
    ) -> Result<NewRun> {
        opts.validate()?;
        check_rates(config)?;
        let mut seen: HashSet<String> = HashSet::new();
        let mut jobs: Vec<(String, String)> = Vec::new();
        let mut duplicates = 0;
        for (i, given) in urls.iter().enumerate() {
            let bad = |why: String| {
                ScraprError::Other(format!("URL number {} is not usable: {why}", i + 1))
            };
            let mut url = parse_target_url(given).map_err(bad)?;
            if !url.username().is_empty() || url.password().is_some() {
                return Err(bad("it contains a user name or password".into()));
            }
            // `#/guide` is a page of its own on some sites, `#top` is not.
            if !url.fragment().is_some_and(|f| f.starts_with(['/', '!'])) {
                url.set_fragment(None);
            }
            if seen.insert(url.to_string()) {
                jobs.push((url.to_string(), site_of(&url)));
            } else {
                duplicates += 1;
            }
        }
        if jobs.is_empty() {
            return Err(ScraprError::Other("no URLs were given".into()));
        }
        if jobs.len() > MAX_URLS {
            return Err(ScraprError::Other(format!(
                "a run takes at most {MAX_URLS} URLs, got {}",
                jobs.len()
            )));
        }

        let mut fetch = opts.fetch.clone();
        // The raw pages would only fill the database.
        fetch.include_html = false;
        let options = serde_json::to_string(&fetch)
            .map_err(|e| ScraprError::Other(format!("cannot store the options: {e}")))?;
        let flags = serde_json::to_string(&opts.flags)
            .map_err(|e| ScraprError::Other(format!("cannot store the flags: {e}")))?;
        let run_id = format!(
            "{}-{:06x}",
            chrono::Utc::now().format("%Y%m%d-%H%M%S"),
            fastrand::u32(..) & 0xff_ffff
        );
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        sqlx::query(
            "INSERT INTO runs (id, state, created_at, starts_by, workers, tabs, attempts,
                               options, flags)
             VALUES (?, 'queued', ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&run_id)
        .bind(now_rfc3339())
        .bind(now_ms() + START_GRACE_MS)
        .bind(opts.workers as i64)
        .bind(opts.tabs as i64)
        .bind(i64::from(opts.attempts))
        .bind(options)
        .bind(flags)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        for (i, (url, site)) in jobs.iter().enumerate() {
            sqlx::query("INSERT INTO jobs (run_id, idx, url, site) VALUES (?, ?, ?, ?)")
                .bind(&run_id)
                .bind(i as i64)
                .bind(url)
                .bind(site)
                .execute(&mut *tx)
                .await
                .map_err(db)?;
        }
        tx.commit().await.map_err(db)?;
        Ok(NewRun {
            run_id,
            total: jobs.len(),
            duplicates,
        })
    }

    /// The [`SwarmOptions::flags`] a run was made with.
    pub async fn flags(&self, run: &str) -> Result<Vec<String>> {
        self.check_known(run).await?;
        let (flags,): (String,) = sqlx::query_as("SELECT flags FROM runs WHERE id = ?")
            .bind(run)
            .fetch_one(&self.pool)
            .await
            .map_err(db)?;
        serde_json::from_str(&flags)
            .map_err(|e| ScraprError::Other(format!("the stored flags are broken: {e}")))
    }

    /// How a run stands. Fails if there is no such run.
    pub async fn status(&self, run: &str) -> Result<RunStatus> {
        self.check_known(run).await?;
        // Looked at from outside, a run that ends (or begins) between the
        // two questions "is it alive" and "what does it say" can seem
        // interrupted. Such an answer is only believed the second time.
        let first = self.status_once(run).await?;
        if first.state == "interrupted" {
            tokio::time::sleep(Duration::from_millis(300)).await;
            return self.status_once(run).await;
        }
        Ok(first)
    }

    async fn status_once(&self, run: &str) -> Result<RunStatus> {
        type Row = (
            String,
            String,
            Option<String>,
            Option<String>,
            i64,
            i64,
            i64,
            i64,
            Option<String>,
        );
        let alive = self.try_lock(run, Duration::ZERO).await?.is_none();
        let row: Row = sqlx::query_as(
            "SELECT state, created_at, started_at, finished_at, starts_by,
                    workers, tabs, attempts, error
             FROM runs WHERE id = ?",
        )
        .bind(run)
        .fetch_one(&self.pool)
        .await
        .map_err(db)?;
        let (
            stored,
            created_at,
            started_at,
            finished_at,
            starts_by,
            workers,
            tabs,
            attempts,
            error,
        ) = row;
        let state = match stored.as_str() {
            "queued" | "running" if alive => "running".to_string(),
            "queued" if error.is_none() && now_ms() < starts_by => "starting".to_string(),
            "queued" | "running" => "interrupted".to_string(),
            _ => stored,
        };
        let count: Vec<(String, i64)> = sqlx::query_as(
            "SELECT CASE WHEN state <> 'done' THEN state
                         WHEN result_status = 'ok' THEN 'ok' ELSE 'failed' END, COUNT(*)
             FROM jobs WHERE run_id = ? GROUP BY 1",
        )
        .bind(run)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        let of = |name: &str| count.iter().find(|(s, _)| s == name).map_or(0, |(_, n)| *n);
        let paused_sites = sqlx::query_as::<_, (String, String)>(
            "SELECT site, reason FROM paused_sites WHERE run_id = ? ORDER BY site",
        )
        .bind(run)
        .fetch_all(&self.pool)
        .await
        .map_err(db)?
        .into_iter()
        .map(|(site, reason)| PausedSite { site, reason })
        // Where nothing had to wait for it, a refusal made no difference.
        .filter(|_| of("paused") > 0)
        .collect();
        Ok(RunStatus {
            run_id: run.to_string(),
            state,
            created_at,
            started_at,
            finished_at,
            workers,
            tabs,
            attempts,
            total: count.iter().map(|(_, n)| n).sum(),
            queued: of("queued"),
            running: of("leased"),
            ok: of("ok"),
            failed: of("failed"),
            paused: of("paused"),
            cancelled: of("cancelled"),
            paused_sites,
            error,
        })
    }

    /// The ids of the latest runs, newest first.
    pub async fn latest(&self, most: u32) -> Result<Vec<String>> {
        let rows: Vec<(String,)> =
            sqlx::query_as("SELECT id FROM runs ORDER BY rowid DESC LIMIT ?")
                .bind(i64::from(most))
                .fetch_all(&self.pool)
                .await
                .map_err(db)?;
        Ok(rows.into_iter().map(|(id,)| id).collect())
    }

    /// Jobs that came to an end, in that order, starting after `after`.
    pub async fn results(
        &self,
        run: &str,
        after: i64,
        most: u32,
        filter: JobFilter,
    ) -> Result<Vec<JobRecord>> {
        type Row = (i64, i64, String, String, i64, Option<String>);
        self.check_known(run).await?;
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT seq, idx, url, state, attempts, result FROM jobs
             WHERE run_id = ?1 AND seq > ?2 AND CASE ?3
                WHEN 'ok' THEN state = 'done' AND result_status = 'ok'
                WHEN 'failed' THEN state = 'done' AND result_status <> 'ok'
                WHEN 'finished' THEN result IS NOT NULL
                ELSE state = ?3 END
             ORDER BY seq LIMIT ?4",
        )
        .bind(run)
        .bind(after)
        .bind(filter.as_str())
        .bind(i64::from(most))
        .fetch_all(&self.pool)
        .await
        .map_err(db)?;
        rows.into_iter()
            .map(|(seq, index, url, state, attempts, result)| {
                let result = result
                    .map(|text| serde_json::from_str(&text))
                    .transpose()
                    .map_err(|e| ScraprError::Other(format!("a stored result is broken: {e}")))?;
                Ok(JobRecord {
                    seq,
                    index,
                    url,
                    state,
                    attempts,
                    result,
                })
            })
            .collect()
    }

    /// Ask a run to stop. Requests under way are abandoned. A run that has
    /// ended already stays as it is.
    pub async fn cancel(&self, run: &str) -> Result<()> {
        self.check_known(run).await?;
        sqlx::query("UPDATE runs SET cancel = 1 WHERE id = ? AND finished_at IS NULL")
            .bind(run)
            .execute(&self.pool)
            .await
            .map_err(db)?;
        // With nobody working on it, the run ends here and now. (Somebody
        // asking for the status holds the lock for an instant.)
        if let Some(_lock) = self.try_lock(run, Duration::from_millis(500)).await? {
            self.finish(run).await?;
        }
        Ok(())
    }

    /// Put the jobs of a run that were cancelled, set aside or cut off back
    /// in line and return how many there are to do. Finished jobs stay
    /// finished. Fails while a process is working on the run.
    pub async fn prepare_resume(&self, run: &str) -> Result<i64> {
        self.check_known(run).await?;
        let Some(_lock) = self.try_lock(run, Duration::from_secs(1)).await? else {
            return Err(ScraprError::Other(format!("run {run} is still running")));
        };
        self.void_leases(run).await?;
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        sqlx::query(concat!(
            "UPDATE runs SET last_seq = ",
            last_seq!("?1"),
            " WHERE id = ?1"
        ))
        .bind(run)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        // An old result stays until there is a new one, and marks the job
        // as one that was tried: those go last, so that a job its site
        // always refuses does not keep the others from their turn.
        sqlx::query(
            "UPDATE jobs SET state = 'queued', attempts = 0, seq = NULL
             WHERE run_id = ? AND state IN ('paused', 'cancelled')",
        )
        .bind(run)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        let (waiting,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM jobs WHERE run_id = ? AND state = 'queued'")
                .bind(run)
                .fetch_one(&mut *tx)
                .await
                .map_err(db)?;
        if waiting > 0 {
            sqlx::query("DELETE FROM paused_sites WHERE run_id = ?")
                .bind(run)
                .execute(&mut *tx)
                .await
                .map_err(db)?;
            sqlx::query(
                "UPDATE runs SET state = 'queued', cancel = 0, finished_at = NULL,
                        error = NULL, starts_by = ? WHERE id = ?",
            )
            .bind(now_ms() + START_GRACE_MS)
            .bind(run)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        }
        tx.commit().await.map_err(db)?;
        if waiting == 0 {
            // Its process may have ended right after the last job.
            self.finish(run).await?;
        }
        Ok(waiting)
    }

    /// Note why nobody could work on a run.
    pub async fn note_failure(&self, run: &str, why: &str) -> Result<()> {
        sqlx::query("UPDATE runs SET error = ? WHERE id = ? AND finished_at IS NULL")
            .bind(why)
            .bind(run)
            .execute(&self.pool)
            .await
            .map_err(db)?;
        Ok(())
    }

    /// Take back what a process that is gone was working on; the try does
    /// not count. To be called with the run's lock held.
    async fn void_leases(&self, run: &str) -> Result<()> {
        sqlx::query(
            "UPDATE jobs SET state = 'queued', lease_owner = NULL,
                    attempts = max(attempts - 1, 0)
             WHERE run_id = ? AND state = 'leased'",
        )
        .bind(run)
        .execute(&self.pool)
        .await
        .map_err(db)?;
        Ok(())
    }

    /// Settle how a run ended. To be called with the run's lock held.
    async fn finish(&self, run: &str) -> Result<()> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        sqlx::query(concat!(
            "UPDATE jobs SET state = 'cancelled', lease_owner = NULL, seq = idx + 1 + ",
            last_seq!("?1"),
            " WHERE run_id = ?1 AND state IN ('queued', 'leased')
               AND (SELECT cancel FROM runs WHERE id = ?1) = 1"
        ))
        .bind(run)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        sqlx::query(
            "UPDATE runs SET finished_at = ?2, state = CASE
                WHEN cancel = 1 THEN 'cancelled'
                WHEN EXISTS (SELECT 1 FROM jobs WHERE run_id = ?1 AND state = 'paused')
                    THEN 'paused'
                ELSE 'done' END
             WHERE id = ?1 AND finished_at IS NULL",
        )
        .bind(run)
        .bind(now_rfc3339())
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(())
    }

    /// Carry out a run: returns when every job has ended or the run was
    /// cancelled. Fails if another process is working on it. `ttl_secs`, if
    /// given, is how long results are cached instead of what the run was
    /// made with.
    pub async fn work(&self, run: &str, config: Config, ttl_secs: Option<u64>) -> Result<()> {
        self.check_known(run).await?;
        // Somebody asking for the status holds the lock for an instant.
        let Some(_lock) = self.try_lock(run, Duration::from_secs(5)).await? else {
            return Err(ScraprError::Other(format!(
                "run {run} is already being worked on"
            )));
        };
        tracing::info!(run, pid = std::process::id(), "working on the run");
        let done = self.work_locked(run, config, ttl_secs).await;
        if let Err(e) = &done {
            self.note_failure(run, &e.to_string()).await?;
        }
        done
    }

    async fn work_locked(&self, run: &str, config: Config, ttl_secs: Option<u64>) -> Result<()> {
        check_rates(&config)?;
        let (workers, tabs, attempts, options): (i64, i64, i64, String) =
            sqlx::query_as("SELECT workers, tabs, attempts, options FROM runs WHERE id = ?")
                .bind(run)
                .fetch_one(&self.pool)
                .await
                .map_err(db)?;
        let mut fetch: FetchOptions = serde_json::from_str(&options)
            .map_err(|e| ScraprError::Other(format!("the stored options are broken: {e}")))?;
        fetch.ttl_secs = ttl_secs.or(fetch.ttl_secs);
        self.void_leases(run).await?;
        sqlx::query(
            "UPDATE runs SET state = 'running', error = NULL,
                    started_at = coalesce(started_at, ?) WHERE id = ? AND finished_at IS NULL",
        )
        .bind(now_rfc3339())
        .bind(run)
        .execute(&self.pool)
        .await
        .map_err(db)?;

        let tabs = usize::try_from(tabs).unwrap_or(1).clamp(1, MAX_TABS);
        let engine = Arc::new(Scrapr::new_for_swarm(config, self.paths.clone(), tabs).await?);
        // Hands the saved browser profile over to waiting processes. Told
        // to stop rather than aborted, which could leave a browser behind.
        let (stop, mut stopped) = tokio::sync::watch::channel(());
        let handover = tokio::spawn({
            let engine = engine.clone();
            async move {
                let mut tick = tokio::time::interval(Duration::from_millis(500));
                while tokio::select! {
                    _ = tick.tick() => true,
                    _ = stopped.changed() => false,
                } {
                    engine.hand_over_saved_profile().await;
                }
            }
        });
        let mut runner = Runner {
            swarm: self,
            run,
            owner: format!("{}-{:08x}", std::process::id(), fastrand::u32(..)),
            engine: engine.clone(),
            fetch: Arc::new(fetch),
            workers: usize::try_from(workers).unwrap_or(1).clamp(1, MAX_WORKERS),
            tabs,
            attempts: u32::try_from(attempts).unwrap_or(1).clamp(1, MAX_ATTEMPTS),
            sites: HashMap::new(),
            turns: VecDeque::new(),
            for_a_tab: VecDeque::new(),
            tasks: JoinSet::new(),
            under_way: HashMap::new(),
            in_browser: 0,
        };
        let outcome = runner.go().await;
        runner.tasks.shutdown().await;
        drop(stop);
        let _ = handover.await;
        engine.shutdown().await;
        outcome?;
        self.finish(run).await
    }
}

/// A job in the hands of the runner.
#[derive(Debug, Clone)]
struct Job {
    idx: i64,
    url: String,
    site: String,
    /// Tries so far, the one under way included.
    attempts: u32,
    /// Its site refused it before the run was resumed.
    refused: bool,
}

/// One site's jobs that have not begun.
struct Site {
    queue: VecDeque<Job>,
    /// Jobs of the site in the HTTP lane.
    under_way: usize,
    /// Pages of the site that wait for a tab.
    for_a_tab: usize,
    /// The lowest request rate among the hosts of the site's jobs. They
    /// take turns with each other, so the slowest sets the pace.
    rps: f64,
    /// The site asked some scrapr process to slow down: until when.
    until: Option<Instant>,
    asked_at: Option<Instant>,
}

/// What a task of the runner brings back.
enum Step {
    First(FirstStep),
    Rest(Box<FetchResult>),
    TimedOut,
}

struct Runner<'a> {
    swarm: &'a Swarm,
    run: &'a str,
    owner: String,
    engine: Arc<Scrapr>,
    fetch: Arc<FetchOptions>,
    workers: usize,
    tabs: usize,
    attempts: u32,
    sites: HashMap<String, Site>,
    /// The sites with jobs to begin, in the order of their turns.
    turns: VecDeque<String>,
    /// Pages that need a browser and wait for a tab.
    for_a_tab: VecDeque<(Job, Box<HeavyFetch>)>,
    tasks: JoinSet<Step>,
    /// The job of each task, and whether it is in the browser lane.
    under_way: HashMap<tokio::task::Id, (Job, bool)>,
    in_browser: usize,
}

/// Why a site is to be left alone after this result, if it is: it answered
/// 403 or 429, or it wants a login. What an adapter says about a single
/// item (a private video or community, protected posts) is not about the site.
fn refusal(result: &FetchResult) -> Option<String> {
    if result.refused.is_some() {
        return result.refused.clone();
    }
    // The X adapter has two sources and says itself when x.com refused.
    if result.is_ok() || result.adapter == AdapterKind::X {
        return None;
    }
    // Unavailable for legal reasons: this page, not the site.
    if result.http_status == Some(451) {
        return None;
    }
    let error = result.error.as_deref().unwrap_or("");
    if result.adapter == AdapterKind::Reddit && reddit::is_about_the_content(error) {
        return None;
    }
    let refused = matches!(result.http_status, Some(403 | 429))
        || match result.adapter {
            AdapterKind::Youtube => result.status == Status::Blocked && youtube::is_refusal(error),
            _ => matches!(result.status, Status::Blocked | Status::LoginRequired),
        };
    refused.then(|| refusal_text(result))
}

/// Which site gave a refusal: the one the request ended up at, which need
/// not be the job's (a link by way of doi.org, say). A login page elsewhere
/// that is told to lead back to the job's site speaks for that site.
fn refusing_site(result: &FetchResult, reason: &str, job_site: &str) -> String {
    if result.adapter != AdapterKind::Generic {
        return job_site.to_string();
    }
    let at = result.refused_at.as_ref().unwrap_or(&result.final_url);
    let Ok(at) = Url::parse(at) else {
        return job_site.to_string();
    };
    let leads_back = is_login(reason)
        && at
            .query_pairs()
            .filter_map(|(_, value)| Url::parse(&value).ok())
            .any(|back| back.has_host() && site_of(&back) == job_site);
    if leads_back {
        job_site.to_string()
    } else {
        site_of(&at)
    }
}

/// Is a refusal (see [`refusal_text`]) one that asks for a login?
fn is_login(reason: &str) -> bool {
    reason.starts_with(Status::LoginRequired.as_str())
}

/// Could the same request work a moment later?
fn is_passing(result: &FetchResult) -> bool {
    match result.status {
        _ if result.try_again => true,
        Status::Timeout => true,
        Status::Error => result.http_status.is_none_or(is_passing_status),
        _ => false,
    }
}

impl Runner<'_> {
    async fn go(&mut self) -> Result<()> {
        let waiting: Vec<(i64, String, String, i64, bool)> = sqlx::query_as(
            "SELECT idx, url, site, attempts,
                    coalesce(result_status IN ('blocked', 'login_required'), 0) FROM jobs
             WHERE run_id = ? AND state = 'queued' ORDER BY result IS NOT NULL, idx",
        )
        .bind(self.run)
        .fetch_all(&self.swarm.pool)
        .await
        .map_err(db)?;
        for (idx, url, site, attempts, refused) in waiting {
            self.line_up(Job {
                idx,
                url,
                site,
                attempts: u32::try_from(attempts).unwrap_or(0),
                refused,
            });
        }

        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        while !self.is_cancelled().await? {
            // The flag is looked at once per tick, the lanes are refilled
            // after every job.
            loop {
                self.fill_lanes().await?;
                if self.tasks.is_empty() && self.turns.is_empty() && self.for_a_tab.is_empty() {
                    return Ok(());
                }
                tokio::select! {
                    _ = tick.tick() => break,
                    Some(ended) = self.tasks.join_next_with_id() => {
                        let (id, step) = match ended {
                            Ok((id, step)) => (id, Ok(step)),
                            Err(e) => (e.id(), Err(e.to_string())),
                        };
                        self.step_ended(id, step).await?;
                    }
                }
            }
        }
        Ok(())
    }

    async fn is_cancelled(&self) -> Result<bool> {
        let (cancel,): (i64,) = sqlx::query_as("SELECT cancel FROM runs WHERE id = ?")
            .bind(self.run)
            .fetch_one(&self.swarm.pool)
            .await
            .map_err(db)?;
        Ok(cancel != 0)
    }

    fn line_up(&mut self, job: Job) {
        let name = job.site.clone();
        let host = Url::parse(&job.url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string));
        let rps = self
            .engine
            .limiter()
            .rps_for(host.as_deref().unwrap_or(&name));
        let site = self.sites.entry(name.clone()).or_insert_with(|| Site {
            queue: VecDeque::new(),
            under_way: 0,
            for_a_tab: 0,
            rps,
            until: None,
            asked_at: None,
        });
        site.rps = site.rps.min(rps);
        if site.queue.is_empty() {
            self.turns.push_back(name);
        }
        site.queue.push_back(job);
    }

    /// The next job, from the site whose turn it is.
    async fn next_job(&mut self) -> Option<Job> {
        for _ in 0..self.turns.len() {
            let name = self.turns.pop_front()?;
            let Some(site) = self.sites.get_mut(&name) else {
                continue;
            };
            let now = Instant::now();
            let mut job = None;
            // Workers beyond this would only wait for their turn, and every
            // other process that wants the site would wait behind them.
            let most = ((site.rps * 5.0).ceil() as usize).clamp(1, self.workers);
            if site.under_way < most
                && site.for_a_tab < self.tabs * BACKLOG_PER_TAB
                && site.until.is_none_or(|t| t <= now)
            {
                if site
                    .asked_at
                    .is_none_or(|t| now - t >= Duration::from_secs(1))
                {
                    site.asked_at = Some(now);
                    site.until = self
                        .engine
                        .limiter()
                        .paused_for(&name)
                        .await
                        .map(|left| now + left);
                }
                if site.until.is_none_or(|t| t <= now) {
                    job = site.queue.pop_front();
                }
            }
            if !site.queue.is_empty() {
                self.turns.push_back(name);
            }
            if job.is_some() {
                return job;
            }
        }
        None
    }

    async fn fill_lanes(&mut self) -> Result<()> {
        while self.in_browser < self.tabs
            && let Some((job, heavy)) = self.for_a_tab.pop_front()
        {
            if let Some(site) = self.sites.get_mut(&job.site) {
                site.for_a_tab = site.for_a_tab.saturating_sub(1);
            }
            if self.is_pointless(&job, true) {
                self.set_aside(&job, None).await?;
                continue;
            }
            let (engine, opts) = (self.engine.clone(), self.options_for(&job));
            let limit = self.step_limit(&job);
            let task = self.tasks.spawn(async move {
                match tokio::time::timeout(limit, engine.fetch_rest(*heavy, &opts)).await {
                    Ok(result) => Step::Rest(Box::new(result)),
                    Err(_) => Step::TimedOut,
                }
            });
            self.in_browser += 1;
            self.under_way.insert(task.id(), (job, true));
        }
        while self.under_way.len() - self.in_browser < self.workers
            && self.for_a_tab.len() < MOST_BACKLOG
        {
            let Some(mut job) = self.next_job().await else {
                break;
            };
            if !self.lease(&job).await? {
                continue;
            }
            let opts = self.options_for(&job);
            let by_browser = self.engine.begins_in_browser(&job.site, &opts);
            if self.is_pointless(&job, by_browser) {
                self.set_aside(&job, None).await?;
                continue;
            }
            job.attempts += 1;
            let engine = self.engine.clone();
            let limit = self.step_limit(&job);
            let url = job.url.clone();
            let task = self.tasks.spawn(async move {
                match tokio::time::timeout(limit, engine.fetch_first(&url, &opts)).await {
                    Ok(step) => Step::First(step),
                    Err(_) => Step::TimedOut,
                }
            });
            if let Some(site) = self.sites.get_mut(&job.site) {
                site.under_way += 1;
            }
            self.under_way.insert(task.id(), (job, false));
        }
        Ok(())
    }

    /// A page that was refused is asked for with the saved login, if there is
    /// one, when the user resumes the run. As a visitor it would only be
    /// refused again.
    fn options_for(&self, job: &Job) -> Arc<FetchOptions> {
        let with_login = job.refused
            && self.fetch.mode == Mode::Auto
            && self.engine.has_saved_session(&job.site)
            && (!self.fetch.adapters || Url::parse(&job.url).is_ok_and(|url| is_ordinary(&url)));
        if !with_login {
            return self.fetch.clone();
        }
        Arc::new(FetchOptions {
            mode: Mode::Browser,
            ..FetchOptions::clone(&self.fetch)
        })
    }

    /// A step may have to wait for its turn at a slow site a few times.
    fn step_limit(&self, job: &Job) -> Duration {
        let rps = self.sites.get(&job.site).map_or(1.0, |site| site.rps);
        let turn = 1.0 / rps.max(0.000_1);
        STEP_LIMIT + Duration::from_secs_f64(turn * 6.0)
    }

    async fn step_ended(
        &mut self,
        id: tokio::task::Id,
        step: std::result::Result<Step, String>,
    ) -> Result<()> {
        let Some((job, in_browser)) = self.under_way.remove(&id) else {
            return Ok(());
        };
        if in_browser {
            self.in_browser -= 1;
        } else if let Some(site) = self.sites.get_mut(&job.site) {
            site.under_way = site.under_way.saturating_sub(1);
        }
        let failed = |status: Status, why: String| {
            let method = if in_browser {
                Method::Browser
            } else {
                Method::Static
            };
            let mut r = FetchResult::failure(&job.url, method, AdapterKind::Generic, status, why);
            r.finalize();
            r
        };
        let result = match step {
            Ok(Step::First(FirstStep::Heavy(heavy))) => {
                if self.is_stopped(&job.site) {
                    return self.set_aside(&job, None).await;
                }
                if let Some(site) = self.sites.get_mut(&job.site) {
                    site.for_a_tab += 1;
                }
                self.for_a_tab.push_back((job, heavy));
                return Ok(());
            }
            Ok(Step::First(FirstStep::Done(result)) | Step::Rest(result)) => *result,
            Ok(Step::TimedOut) => failed(
                Status::Timeout,
                "the job took too long and was given up on".into(),
            ),
            Err(e) => failed(Status::Error, format!("the job crashed: {e}")),
        };
        self.job_ended(job, result).await
    }

    fn is_stopped(&self, site: &str) -> bool {
        self.engine.limiter().is_stopped(site)
    }

    /// Is a page of `site` that no adapter takes asked for as a visitor,
    /// while an adapter has its own way to the others?
    fn has_adapter_only_way(&self, site: &str, by_browser: bool) -> bool {
        self.fetch.adapters && has_adapter(site) && !self.engine.carries_login(site, by_browser)
    }

    /// Would the job get the answer that another visitor of its site got?
    fn is_pointless(&self, job: &Job, by_browser: bool) -> bool {
        self.engine.limiter().is_closed_to_links(&job.site)
            && self.has_adapter_only_way(&job.site, by_browser)
            && Url::parse(&job.url).is_ok_and(|url| is_ordinary(&url))
    }

    /// Ask `site` for nothing more in this run where that would be done as
    /// a visitor: by way of links from other sites, and pages of a site with
    /// an adapter that the adapter does not take.
    async fn close_to_visitors(&mut self, site: &str, reason: &str) -> Result<()> {
        let limiter = self.engine.limiter();
        if limiter.is_stopped(site) || limiter.is_closed_to_links(site) {
            return Ok(());
        }
        limiter.close_to_links(site);
        if site == X_VISITORS && self.engine.config().x.use_embed {
            // The pages of posts that wait for their turn too.
            limiter.close_way(X_VISITORS);
        }
        let reason = format!("{reason}; only links and pages asked for as a visitor");
        self.note_paused(site, &reason).await
    }

    async fn note_paused(&self, site: &str, reason: &str) -> Result<()> {
        sqlx::query("INSERT OR REPLACE INTO paused_sites (run_id, site, reason) VALUES (?, ?, ?)")
            .bind(self.run)
            .bind(site)
            .bind(reason)
            .execute(&self.swarm.pool)
            .await
            .map_err(db)?;
        Ok(())
    }

    async fn job_ended(&mut self, job: Job, result: FetchResult) -> Result<()> {
        let may_be_tried = job.attempts < self.attempts
            && result.refused.is_none()
            && !self.is_stopped(&job.site)
            && !result.was_held_back();
        if may_be_tried && is_passing(&result) {
            tracing::debug!(url = %job.url, "trying again later");
            let still_ours = sqlx::query(
                "UPDATE jobs SET state = 'queued', lease_owner = NULL
                 WHERE run_id = ? AND idx = ? AND state = 'leased' AND lease_owner = ?",
            )
            .bind(self.run)
            .bind(job.idx)
            .bind(&self.owner)
            .execute(&self.swarm.pool)
            .await
            .map_err(db)?
            .rows_affected();
            if still_ours == 1 {
                if let Some(site) = self.sites.get_mut(&job.site) {
                    // It may have said when to come back.
                    site.asked_at = None;
                }
                self.line_up(job);
            }
            return Ok(());
        }
        if let Some(reason) = refusal(&result) {
            let site = refusing_site(&result, &reason, &job.site);
            self.set_aside(&job, Some(&result)).await?;
            // What a site says to a visitor is no reason to give up on the
            // jobs that get at it in another way. A request to slow down is.
            let has_login = self.fetch.mode != Mode::Static && self.engine.has_saved_session(&site);
            let by_browser = result.method == Method::Browser || result.refused_at.is_some();
            let asked_as_visitor = result.adapter == AdapterKind::Generic
                && if site == job.site {
                    self.has_adapter_only_way(&site, by_browser)
                        || (has_login && !self.engine.carries_login(&site, by_browser))
                } else {
                    // The cookie file goes along with a link. The saved login
                    // does if the link itself was read with one, and plain
                    // HTTP never has it.
                    let with_saved = by_browser && self.engine.has_saved_session(&job.site);
                    !self.engine.carries_login(&site, with_saved)
                        && (has_login || (self.fetch.adapters && has_adapter(&site)))
                };
            if asked_as_visitor && !reason.contains("429") {
                return self.close_to_visitors(&site, &reason).await;
            }
            return self.leave_alone(&site, &reason).await;
        }
        if let Some(reason) = &result.visitors_refused {
            self.close_to_visitors(&job.site, reason).await?;
        }
        // Not asked for, because its site refused another job meanwhile.
        // That may have cost an `ok` result a part of its content.
        if result.was_held_back() || (!result.is_ok() && self.is_stopped(&job.site)) {
            return self.set_aside(&job, None).await;
        }
        self.end(&job, "done", Some(&result)).await
    }

    /// Lease a job to this process.
    async fn lease(&self, job: &Job) -> Result<bool> {
        let done = sqlx::query(
            "UPDATE jobs SET state = 'leased', lease_owner = ?, attempts = attempts + 1
             WHERE run_id = ? AND idx = ? AND state = 'queued'",
        )
        .bind(&self.owner)
        .bind(self.run)
        .bind(job.idx)
        .execute(&self.swarm.pool)
        .await
        .map_err(db)?;
        Ok(done.rows_affected() == 1)
    }

    /// Record the end of a job that is leased to this process.
    async fn end(&self, job: &Job, state: &str, result: Option<&FetchResult>) -> Result<()> {
        let text = result
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| ScraprError::Other(format!("cannot store a result: {e}")))?;
        sqlx::query(concat!(
            "UPDATE jobs SET state = ?1, lease_owner = NULL,
                    attempts = attempts - (?3 IS NULL),
                    result_status = coalesce(?2, result_status), result = coalesce(?3, result),
                    seq = 1 + ",
            last_seq!("?4"),
            " WHERE run_id = ?4 AND idx = ?5 AND state = 'leased' AND lease_owner = ?6"
        ))
        .bind(state)
        .bind(result.map(|r| r.status.as_str()))
        .bind(text)
        .bind(self.run)
        .bind(job.idx)
        .bind(&self.owner)
        .execute(&self.swarm.pool)
        .await
        .map_err(db)?;
        Ok(())
    }

    /// The job's site is left alone. Without a result, the job was not
    /// really tried.
    async fn set_aside(&self, job: &Job, result: Option<&FetchResult>) -> Result<()> {
        self.end(job, "paused", result).await
    }

    /// Ask `site` for nothing more in this run.
    async fn leave_alone(&mut self, site: &str, reason: &str) -> Result<()> {
        if !self.is_stopped(site) {
            tracing::info!(
                site,
                reason,
                "leaving the site alone for the rest of the run"
            );
            self.note_paused(site, reason).await?;
        }
        self.engine.limiter().stop(site);
        sqlx::query(concat!(
            "UPDATE jobs SET state = 'paused', seq = idx + 1 + ",
            last_seq!("?1"),
            " WHERE run_id = ?1 AND site = ?2 AND state = 'queued'"
        ))
        .bind(self.run)
        .bind(site)
        .execute(&self.swarm.pool)
        .await
        .map_err(db)?;
        if let Some(s) = self.sites.get_mut(site) {
            s.queue.clear();
            s.for_a_tab = 0;
        }
        self.turns.retain(|name| name != site);
        let (off, on): (VecDeque<_>, VecDeque<_>) = std::mem::take(&mut self.for_a_tab)
            .into_iter()
            .partition(|(job, _)| job.site == site);
        self.for_a_tab = on;
        for (job, _) in off {
            self.set_aside(&job, None).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_is_held_against_the_site_that_gave_it() {
        let because = |reason: &str, job: &str, ended_at: &str, refused_at: Option<&str>| {
            let why = "no".to_string();
            let status = Status::LoginRequired;
            let generic = AdapterKind::Generic;
            let mut r = FetchResult::failure(job, Method::Static, generic, status, why);
            r.final_url = ended_at.into();
            r.refused_at = refused_at.map(str::to_string);
            refusing_site(&r, reason, &site_of(&Url::parse(job).unwrap()))
        };
        let site = |job: &str, ended_at: &str, refused_at: Option<&str>| {
            because("login_required (HTTP 401)", job, ended_at, refused_at)
        };
        let link = "https://doi.org/10.1/x";
        let login = "https://www.publisher.example/login?return=%2F10.1%2Fx";
        assert_eq!(site(link, login, None), "publisher.example");
        let article = "https://www.publisher.example/10.1/x";
        let check = "https://check.example/";
        assert_eq!(site(link, article, Some(check)), "check.example");
        let own = "https://app.school.example/page";
        assert_eq!(site(own, own, None), "school.example");
        let shared = "https://login.big.example/o?to=https%3A%2F%2Fapp.school.example%2Fcb";
        assert_eq!(site(own, shared, None), "school.example");
        // When it refuses to show even that, it speaks for itself.
        let busy = because("blocked (HTTP 429)", own, shared, None);
        assert_eq!(busy, "big.example");
    }

    #[tokio::test]
    async fn a_run_that_was_cut_off_after_its_last_job_is_settled_on_resume() {
        let home = tempfile::tempdir().unwrap();
        let swarm = Swarm::open(&Paths::with_home(home.path())).await.unwrap();
        let urls = ["https://example.com/".to_string()];
        let run = swarm
            .create(&Config::default(), &urls, &SwarmOptions::default())
            .await
            .unwrap()
            .run_id;
        for cut_off in [
            "UPDATE jobs SET state = 'done', seq = 1",
            "UPDATE runs SET state = 'running'",
        ] {
            sqlx::query(cut_off).execute(&swarm.pool).await.unwrap();
        }
        assert_eq!(swarm.prepare_resume(&run).await.unwrap(), 0);
        let status = swarm.status(&run).await.unwrap();
        assert_eq!(status.state, "done", "{status:?}");
        assert!(status.finished_at.is_some());
        swarm.close().await;
    }
}
