//! Browser fetcher: render a page in a real Chrome over the DevTools
//! protocol.
//!
//! What this deliberately does not do: hide the automation, spoof a
//! fingerprint, or solve challenges. Chrome runs with its normal automation
//! flags and, unless the user opts in to something else, its own
//! `HeadlessChrome` User-Agent. A site that refuses that gets reported as
//! `blocked`.
//!
//! Every request the page makes is checked by the SSRF guard, so a page
//! cannot use the browser to reach localhost or the local network (unless
//! private addresses were allowed). When a page is led on to another one, that
//! request waits for its turn under the rate limit.

use crate::cookies::{ImportedCookie, SameSite};
use crate::guard::{SsrfBlocked, SsrfGuard};
use crate::http::{
    ContentKind, MAX_RETRY_AFTER, WAY_CLOSED, content_kind, is_retryable_status, parse_retry_after,
};
use crate::procguard;
use crate::profile::{self, ProfileLock};
use crate::rate::{RateLimiter, SITE_STOPPED, TooFar};
use base64::Engine;
use chromiumoxide::Page;
use chromiumoxide::browser::{Browser, BrowserConfig};
use chromiumoxide::cdp::browser_protocol::fetch::{
    ContinueRequestParams, EnableParams as FetchEnableParams, EventRequestPaused,
    FailRequestParams, RequestId, RequestPattern, RequestStage,
};
use chromiumoxide::cdp::browser_protocol::network::{
    CookieParam, CookieSameSite, ErrorReason, EventLoadingFailed, EventLoadingFinished,
    EventRequestWillBeSent, EventResponseReceived, GetResponseBodyParams, ResourceType,
    TimeSinceEpoch,
};
use chromiumoxide::error::CdpError;
use chromiumoxide::handler::viewport::Viewport;
use chromiumoxide::listeners::EventStream;
use futures::StreamExt;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use url::Url;

const POLL: Duration = Duration::from_millis(250);
/// Consecutive unchanged polls before a page counts as settled.
const STABLE_POLLS: u32 = 2;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BrowserError {
    #[error(
        "Chrome was not found (set `browser.chrome_path` in the config or the SCRAPR_CHROME \
         environment variable)"
    )]
    ChromeNotFound,
    #[error(
        "the browser profile is in use (another scrapr run, or a `scrapr login` window that is \
         still open)"
    )]
    ProfileBusy,
    #[error("could not start Chrome: {0}")]
    Launch(String),
    #[error("{0}")]
    Blocked(SsrfBlocked),
    #[error("the browser timed out loading the page")]
    Timeout,
    #[error("the browser could not load the page: {0}")]
    Navigation(String),
    #[error("browser error: {0}")]
    Other(String),
    #[error("{SITE_STOPPED}")]
    SiteStopped,
    #[error("{WAY_CLOSED}")]
    WayClosed,
    /// Swarm runs: the page would have to wait for longer than the saved
    /// profile may be held, for its turn at the site (`for_turn`) or for a
    /// tab. To be asked for again, after waiting without the profile.
    #[error("the saved profile is needed elsewhere before the page's turn comes")]
    HoldOver { for_turn: bool },
}

/// How late a page may be for a turn that was taken in advance.
const TURN_LASTS: Duration = Duration::from_millis(300);

fn other(e: impl std::fmt::Display) -> BrowserError {
    BrowserError::Other(e.to_string())
}

/// How to start a browser.
#[derive(Debug, Clone)]
pub struct BrowserSettings {
    pub chrome: PathBuf,
    pub user_data_dir: PathBuf,
    /// Delete `user_data_dir` when the session closes.
    pub ephemeral: bool,
    /// Lock to hold while the browser is open (saved profiles).
    pub lock_file: Option<PathBuf>,
    pub lock_timeout: Duration,
    pub headless: bool,
    /// Opt-in User-Agent override. `None` keeps Chrome's own.
    pub user_agent: Option<String>,
    pub proxy: Option<String>,
    pub nav_timeout: Duration,
    /// Longest time to wait for a loaded page to stop changing.
    pub settle: Duration,
    pub max_html_bytes: usize,
    /// Cookies to load into the browser at start.
    pub cookies: Vec<ImportedCookie>,
    pub max_tabs: usize,
    /// The longest the session may be in use, counted from the moment it got
    /// the profile's lock. A page still loading then is given up on, so the
    /// profile can be handed over on time. `None`: no limit.
    pub max_hold: Option<Duration>,
    /// Swarm runs: the tabs all browsers of the run may have open together.
    pub tab_budget: Option<Arc<tokio::sync::Semaphore>>,
}

/// Per-page options.
#[derive(Debug, Clone, Default)]
pub struct PageRequest {
    /// Wait for an element matching this CSS selector before reading.
    pub wait_for: Option<String>,
    /// The longest to wait for it. The navigation timeout when not set,
    /// and never longer than that.
    pub wait_limit: Option<Duration>,
    /// Keep the answers the page gets to certain requests of its own.
    pub capture: Option<Capture>,
    /// The turn at the site that was taken for this page already (see
    /// [`RateLimiter::take_turn`]).
    pub turn: Option<Instant>,
    /// As in [`crate::http::RequestOptions::visitor`].
    pub visitor: bool,
    /// As in [`crate::http::RequestOptions::way_in`].
    pub way_in: Option<String>,
}

/// Which of a page's own requests to keep the answers to, and how long to
/// scroll down so that the page asks for more. Nothing is requested on the
/// page's behalf.
#[derive(Debug, Clone)]
pub struct Capture {
    /// What the path of such a request ends with. Only requests to the
    /// page's own site count.
    pub path_end: &'static str,
    /// How many items the answers so far hold together that belong to
    /// `about`.
    pub count: fn(&[String], &str) -> usize,
    pub about: String,
    /// Enough items; scrolling stops here.
    pub want: usize,
    /// Scrolling stops after this long.
    pub limit: Duration,
}

/// One answer kept by a [`Capture`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Captured {
    pub status: u16,
    /// Empty when the answer was an error or could not be read.
    pub body: String,
}

/// What the browser ended up showing.
#[derive(Debug, Clone)]
pub struct RenderedPage {
    pub final_url: Url,
    pub http_status: Option<u16>,
    pub mime: Option<String>,
    /// The serialized DOM, for HTML documents.
    pub html: Option<String>,
    /// The raw response text, for JSON, XML and plain-text documents.
    pub text_body: Option<String>,
    /// The media type, when the document is something scrapr does not read.
    pub unsupported: Option<String>,
    pub truncated: bool,
    pub redirects: Vec<String>,
    pub warnings: Vec<String>,
    /// The answers a [`Capture`] asked for, in the order they came.
    pub captured: Vec<Captured>,
}

impl RenderedPage {
    /// The answer of a server that sent an error status and no page.
    fn without_a_body(
        doc: DocResponse,
        asked_for: &Url,
        redirects: Vec<String>,
        warnings: Vec<String>,
    ) -> Self {
        Self {
            final_url: Url::parse(&doc.url).unwrap_or_else(|_| asked_for.clone()),
            http_status: Some(doc.status),
            mime: Some(doc.mime).filter(|m| !m.is_empty()),
            html: Some(String::new()),
            text_body: None,
            unsupported: None,
            truncated: false,
            redirects,
            warnings,
            captured: Vec::new(),
        }
    }
}

/// A cookie without its value: enough to tell whether a session exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CookieSummary {
    pub name: String,
    pub domain: String,
    /// Expiry as unix seconds; `None` for a session cookie.
    pub expires: Option<i64>,
}

#[derive(Debug, Clone)]
struct DocResponse {
    frame: Option<String>,
    request_id: String,
    url: String,
    status: u16,
    mime: String,
    /// How long the server asked to be left alone (`Retry-After`).
    retry_after: Option<Duration>,
}

#[derive(Debug, Default)]
struct NavState {
    documents: Vec<DocResponse>,
    /// Requests that matter for "has the page finished loading".
    inflight: HashSet<String>,
    redirects: Vec<String>,
    blocked_main: Option<SsrfBlocked>,
    blocked_other: usize,
    /// How often the page was led on.
    led: u32,
    /// The last of these requests waits for its turn.
    in_line: bool,
    /// When the last of these turns came.
    turn_came: Option<Instant>,
    /// Its turn was too far away to wait for.
    turn_missed: Option<String>,
}

impl NavState {
    /// Why the page the tab was led to was not asked for, if it was not.
    fn stopped(&self) -> Option<BrowserError> {
        let missed = || self.turn_missed.clone().map(BrowserError::Navigation);
        self.blocked_main
            .clone()
            .map(BrowserError::Blocked)
            .or_else(missed)
    }
}

fn lock_state(state: &Mutex<NavState>) -> std::sync::MutexGuard<'_, NavState> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

/// A tab, closed when this goes away: also when whoever waited for the page
/// stopped waiting.
struct Tab {
    page: Page,
    /// Follows the page's events.
    pump: Option<tokio::task::JoinHandle<()>>,
    closed: bool,
}

impl Tab {
    async fn close(mut self) {
        self.closed = true;
        if let Some(task) = self.pump.take() {
            task.abort();
        }
        let _ = tokio::time::timeout(Duration::from_secs(5), self.page.clone().close()).await;
    }
}

impl Drop for Tab {
    fn drop(&mut self) {
        if let Some(task) = self.pump.take() {
            task.abort();
        }
        if !self.closed
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let page = self.page.clone();
            runtime.spawn(async move {
                let _ = tokio::time::timeout(Duration::from_secs(5), page.close()).await;
            });
        }
    }
}

/// `None`: it took longer than until `by`.
async fn until<T>(by: Option<Instant>, what: impl Future<Output = T>) -> Option<T> {
    match by {
        Some(by) => tokio::time::timeout_at(by.into(), what).await.ok(),
        None => Some(what.await),
    }
}

/// One running Chrome. Pages are fetched in tabs; several can be open at
/// once.
pub struct BrowserSession {
    browser: tokio::sync::Mutex<Option<Browser>>,
    handler: tokio::task::JoinHandle<()>,
    settings: BrowserSettings,
    guard: Arc<SsrfGuard>,
    limiter: Arc<RateLimiter>,
    tabs: tokio::sync::Semaphore,
    closed: AtomicBool,
    /// When the profile's lock was taken.
    opened: Instant,
    _lock: Option<ProfileLock>,
}

impl std::fmt::Debug for BrowserSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserSession")
            .field("ephemeral", &self.settings.ephemeral)
            .field("headless", &self.settings.headless)
            .finish_non_exhaustive()
    }
}

/// Chrome wants `--proxy-server` without credentials.
fn proxy_arg(proxy: &str) -> Option<String> {
    let url = Url::parse(proxy).ok()?;
    let host = url.host_str()?;
    let port = url.port_or_known_default()?;
    Some(format!("{}://{host}:{port}", url.scheme()))
}

fn describe_launch_error(e: &CdpError) -> String {
    match e {
        CdpError::LaunchExit(status, _) => format!(
            "Chrome exited during startup ({status}); the profile may be open in another \
             Chrome window"
        ),
        CdpError::LaunchTimeout(_) => "Chrome did not start within 30 s".into(),
        CdpError::LaunchIo(io, _) => format!("Chrome could not be started: {io}"),
        CdpError::Io(io) => format!("Chrome could not be started: {io}"),
        other => other.to_string(),
    }
}

/// Close a browser that an earlier scrapr run left behind on this profile.
///
/// Chrome writes the DevTools endpoint it listens on into the profile, so a
/// leftover automated browser can be asked to quit. Only a browser that was
/// started with remote debugging on this very directory can be reached this
/// way; the endpoint path contains a random id.
async fn recover_orphan(user_data_dir: &Path) {
    let port_file = user_data_dir.join("DevToolsActivePort");
    let Ok(text) = std::fs::read_to_string(&port_file) else {
        return;
    };
    let mut lines = text.lines();
    let port = lines.next().and_then(|l| l.trim().parse::<u16>().ok());
    let path = lines.next().map(str::trim).filter(|p| p.starts_with('/'));
    if let (Some(port), Some(path)) = (port, path) {
        let ws = format!("ws://127.0.0.1:{port}{path}");
        if let Ok(Ok((mut browser, mut handler))) =
            tokio::time::timeout(Duration::from_secs(3), Browser::connect(ws)).await
        {
            let pump = tokio::spawn(async move { while handler.next().await.is_some() {} });
            let _ = tokio::time::timeout(Duration::from_secs(5), browser.close()).await;
            pump.abort();
            tracing::info!("closed a browser left behind by an earlier scrapr run");
            profile::wait_until_free(user_data_dir, Duration::from_secs(5)).await;
        }
    }
    let _ = std::fs::remove_file(&port_file);
}

/// Remove throwaway profiles that an earlier run could not delete.
pub fn sweep_stale_profiles(tmp_dir: &Path, older_than: Duration) {
    let Ok(entries) = std::fs::read_dir(tmp_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_ours = entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.starts_with("chrome-"));
        if !is_ours || !path.is_dir() {
            continue;
        }
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > older_than);
        if old && !profile::chrome_is_using(&path) {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

fn to_cookie_param(c: &ImportedCookie) -> Option<CookieParam> {
    let mut p = CookieParam::new(c.name.clone(), c.value.clone());
    if c.include_subdomains {
        p.domain = Some(format!(".{}", c.domain));
    } else {
        // A URL and no domain makes a host-only cookie.
        p.url = Some(c.origin_url()?.to_string());
    }
    p.path = Some(c.path.clone());
    p.secure = Some(c.secure);
    p.http_only = Some(c.http_only);
    p.same_site = c.same_site.map(|s| match s {
        SameSite::Strict => CookieSameSite::Strict,
        SameSite::Lax => CookieSameSite::Lax,
        SameSite::None => CookieSameSite::None,
    });
    p.expires = c.expires.map(|e| TimeSinceEpoch::new(e as f64));
    Some(p)
}

/// The `Retry-After` among the headers of a response, as Chrome gives them.
fn retry_after(headers: &serde_json::Value) -> Option<Duration> {
    let (_, value) = headers
        .as_object()?
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("retry-after"))?;
    parse_retry_after(value.as_str()?, chrono::Utc::now())
}

fn counts_for_loading(kind: Option<&ResourceType>) -> bool {
    matches!(
        kind,
        Some(
            ResourceType::Document
                | ResourceType::Script
                | ResourceType::Xhr
                | ResourceType::Fetch
                | ResourceType::Stylesheet
        )
    )
}

/// How often a page may be led on after it loaded, with time for each.
const MOST_LED: u32 = 5;

/// How long a page that is led on to `host` waits for its turn there: at
/// least as long as a few other tabs need for theirs.
fn redirect_patience(limiter: &RateLimiter, host: &str) -> Duration {
    let turns = 5.0 / limiter.rps_for(host).max(0.000_1);
    Duration::from_secs_f64(turns).max(Duration::from_secs(30))
}

/// Streams of the page events the fetcher watches.
struct PageEvents {
    responses: EventStream<EventResponseReceived>,
    will_send: EventStream<EventRequestWillBeSent>,
    finished: EventStream<EventLoadingFinished>,
    failed: EventStream<EventLoadingFailed>,
    paused: EventStream<EventRequestPaused>,
}

/// Follow the page's network activity and enforce the SSRF guard on every
/// request it makes. Runs until aborted.
async fn pump_events(
    page: Page,
    guard: Arc<SsrfGuard>,
    limiter: Arc<RateLimiter>,
    asked_for: Url,
    main_frame: Option<String>,
    state: Arc<Mutex<NavState>>,
    mut ev: PageEvents,
) {
    let mut verdicts: HashMap<String, Result<(), SsrfBlocked>> = HashMap::new();
    // The page's first document had its turn before the tab was opened.
    let mut begun = false;
    let mut in_line = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            Some(e) = ev.responses.next() => {
                if e.r#type == ResourceType::Document {
                    lock_state(&state).documents.push(DocResponse {
                        frame: e.frame_id.as_ref().map(|f| f.inner().clone()),
                        request_id: e.request_id.inner().clone(),
                        url: e.response.url.clone(),
                        status: u16::try_from(e.response.status).unwrap_or(0),
                        mime: e.response.mime_type.to_ascii_lowercase(),
                        retry_after: retry_after(e.response.headers.inner()),
                    });
                }
            }
            Some(e) = ev.will_send.next() => {
                let mut st = lock_state(&state);
                if counts_for_loading(e.r#type.as_ref()) {
                    st.inflight.insert(e.request_id.inner().clone());
                }
                let is_main_doc = e.r#type == Some(ResourceType::Document)
                    && (main_frame.is_none()
                        || e.frame_id.as_ref().map(|f| f.inner()) == main_frame.as_ref());
                if is_main_doc && let Some(redirect) = &e.redirect_response {
                    st.redirects.push(redirect.url.clone());
                }
            }
            Some(e) = ev.finished.next() => {
                lock_state(&state).inflight.remove(e.request_id.inner());
            }
            Some(e) = ev.failed.next() => {
                lock_state(&state).inflight.remove(e.request_id.inner());
            }
            Some(e) = ev.paused.next() => {
                let is_main_doc = e.resource_type == ResourceType::Document
                    && (main_frame.is_none()
                        || Some(e.frame_id.inner()) == main_frame.as_ref());
                let verdict = match Url::parse(&e.request.url) {
                    // Led by a redirect to a site that is to be left alone.
                    Ok(u) if is_main_doc
                        && u.host_str().is_some_and(|host| {
                            limiter.is_off_limits(host, asked_for.host_str().unwrap_or(host), false)
                        }) =>
                    {
                        Err(SsrfBlocked(SITE_STOPPED.to_string()))
                    }
                    Ok(u) if matches!(u.scheme(), "http" | "https") => {
                        let key = format!(
                            "{}:{}",
                            u.host_str().unwrap_or(""),
                            u.port_or_known_default().unwrap_or(0)
                        );
                        match verdicts.get(&key) {
                            Some(v) => v.clone(),
                            None => {
                                let v = guard.check_url(&u).await;
                                verdicts.insert(key, v.clone());
                                v
                            }
                        }
                    }
                    Ok(u) if matches!(u.scheme(), "file" | "ftp") => Err(SsrfBlocked(format!(
                        "a page tried to load a `{}:` URL",
                        u.scheme()
                    ))),
                    // data:, blob:, about: and friends never leave the browser.
                    _ => Ok(()),
                };
                let goes_on = is_main_doc && std::mem::replace(&mut begun, true);
                let next_host = Url::parse(&e.request.url)
                    .ok()
                    .filter(|u| goes_on && matches!(u.scheme(), "http" | "https"))
                    .and_then(|u| u.host_str().map(str::to_string));
                let request = PausedRequest {
                    page: page.clone(),
                    id: e.request_id.clone(),
                    is_main_doc,
                    state: state.clone(),
                };
                match next_host {
                    // A redirect is a request like any other: it waits for
                    // its turn, while the rest of the page goes on.
                    Some(host) if verdict.is_ok() => {
                        let limiter = limiter.clone();
                        let from = asked_for.host_str().unwrap_or(&host).to_string();
                        {
                            let mut st = lock_state(&state);
                            st.led += 1;
                            st.in_line = true;
                        }
                        in_line.spawn(async move {
                            let most = redirect_patience(&limiter, &host);
                            let turn = limiter.acquire_within(&host, Some(most)).await;
                            {
                                let mut st = lock_state(&request.state);
                                st.in_line = false;
                                st.turn_came = Some(Instant::now());
                                if let Err(TooFar(wait)) = turn {
                                    st.turn_missed = Some(format!(
                                        "the page leads to {host}, and the rate limit has no turn \
                                         for that within {} s (the next one is in {} s)",
                                        most.as_secs(),
                                        wait.as_secs()
                                    ));
                                }
                            }
                            if turn.is_err() {
                                request.fail(ErrorReason::TimedOut).await;
                            } else if limiter.is_off_limits(&host, &from, false) {
                                request.answer(Err(SsrfBlocked(SITE_STOPPED.to_string()))).await;
                            } else {
                                request.answer(Ok(())).await;
                            }
                        });
                    }
                    _ => request.answer(verdict).await,
                }
            }
            Some(_) = in_line.join_next() => {}
            else => break,
        }
    }
}

/// A request of a page that waits for permission.
struct PausedRequest {
    page: Page,
    id: RequestId,
    is_main_doc: bool,
    state: Arc<Mutex<NavState>>,
}

impl PausedRequest {
    async fn answer(self, verdict: Result<(), SsrfBlocked>) {
        let Err(blocked) = verdict else {
            let _ = self.page.execute(ContinueRequestParams::new(self.id)).await;
            return;
        };
        {
            let mut st = lock_state(&self.state);
            if self.is_main_doc {
                st.blocked_main.get_or_insert(blocked);
            } else {
                st.blocked_other += 1;
            }
        }
        self.fail(ErrorReason::BlockedByClient).await;
    }

    async fn fail(self, why: ErrorReason) {
        let _ = self
            .page
            .execute(FailRequestParams::new(self.id, why))
            .await;
    }
}

/// Collects the answers a page gets to certain requests of its own.
struct Capturing {
    kept: Arc<Mutex<Vec<Captured>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Capturing {
    /// The most answers to keep; a page that asks more often is not
    /// scrolled that far.
    const MOST: usize = 60;

    async fn start(page: &Page, url: &Url, path_end: &'static str) -> Result<Self, BrowserError> {
        let mut responses = page
            .event_listener::<EventResponseReceived>()
            .await
            .map_err(other)?;
        let kept: Arc<Mutex<Vec<Captured>>> = Arc::default();
        let (page, own_site) = (page.clone(), url.host_str().map(profile::site_key));
        let task = tokio::spawn({
            let kept = kept.clone();
            async move {
                let mut n = 0;
                while let Some(e) = responses.next().await {
                    // A preflight asks for permission; it has no answer.
                    if e.r#type == ResourceType::Preflight || n >= Self::MOST {
                        continue;
                    }
                    let is_wanted = Url::parse(&e.response.url).is_ok_and(|u| {
                        u.path().ends_with(path_end)
                            && u.host_str().map(profile::site_key) == own_site
                    });
                    if !is_wanted {
                        continue;
                    }
                    n += 1;
                    let status = u16::try_from(e.response.status).unwrap_or(0);
                    let body = if status == 200 {
                        whole_body(&page, e.request_id.inner()).await
                    } else {
                        String::new()
                    };
                    kept.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(Captured { status, body });
                }
            }
        });
        Ok(Self { kept, task })
    }

    fn look<T>(&self, at: impl FnOnce(&[Captured]) -> T) -> T {
        at(&self.kept.lock().unwrap_or_else(|e| e.into_inner()))
    }

    fn answers(&self) -> usize {
        self.look(<[Captured]>::len)
    }

    fn bodies(&self) -> Vec<String> {
        self.look(|kept| kept.iter().map(|c| c.body.clone()).collect())
    }

    /// The status of an answer that said no more.
    fn refused(&self) -> Option<u16> {
        self.look(|kept| {
            kept.iter()
                .map(|c| c.status)
                .find(|s| matches!(s, 403 | 429))
        })
    }

    fn take(self) -> Vec<Captured> {
        self.look(<[Captured]>::to_vec)
    }
}

impl Drop for Capturing {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The body of a JSON answer. Chrome announces an answer before it has all
/// of it, and the note that it is complete can come first, so the body is
/// asked for until it is whole.
async fn whole_body(page: &Page, request_id: &str) -> String {
    let mut body = String::new();
    for _ in 0..50 {
        if let Some(read) = read_body(page, request_id).await
            && !read.is_empty()
        {
            body = read;
            if serde_json::from_str::<serde::de::IgnoredAny>(&body).is_ok() {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    body
}

/// The body of a response exactly as it was received.
async fn read_body(page: &Page, request_id: &str) -> Option<String> {
    let resp = page
        .execute(GetResponseBodyParams::new(request_id.to_string()))
        .await
        .ok()?;
    if resp.result.base64_encoded {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(resp.result.body.as_bytes())
            .ok()?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    } else {
        Some(resp.result.body.clone())
    }
}

fn truncate_at_char_boundary(mut s: String, max: usize) -> (String, bool) {
    if s.len() <= max {
        return (s, false);
    }
    let mut cut = max;
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    s.truncate(cut);
    (s, true)
}

fn clean_net_error(msg: &str) -> String {
    match msg.trim() {
        "net::ERR_NAME_NOT_RESOLVED" => "the host name could not be resolved".into(),
        "net::ERR_CONNECTION_REFUSED" => "the connection was refused".into(),
        "net::ERR_CONNECTION_RESET" => "the connection was reset".into(),
        "net::ERR_CONNECTION_TIMED_OUT" | "net::ERR_TIMED_OUT" => "the connection timed out".into(),
        "net::ERR_INTERNET_DISCONNECTED" => "there is no internet connection".into(),
        "net::ERR_TOO_MANY_REDIRECTS" => "too many redirects".into(),
        m if m.starts_with("net::ERR_CERT") || m.starts_with("net::ERR_SSL") => {
            format!("TLS error ({m})")
        }
        m => m.to_string(),
    }
}

impl BrowserSession {
    /// Start Chrome with the given settings.
    pub async fn launch(
        settings: BrowserSettings,
        guard: Arc<SsrfGuard>,
        limiter: Arc<RateLimiter>,
    ) -> Result<Self, BrowserError> {
        if !settings.chrome.is_file() {
            return Err(BrowserError::ChromeNotFound);
        }
        let lock = match &settings.lock_file {
            Some(path) => match ProfileLock::acquire(path, settings.lock_timeout).await {
                Ok(Some(l)) => Some(l),
                Ok(None) => return Err(BrowserError::ProfileBusy),
                Err(e) => {
                    return Err(BrowserError::Launch(format!(
                        "cannot lock the browser profile: {e}"
                    )));
                }
            },
            None => None,
        };
        let opened = Instant::now();
        std::fs::create_dir_all(&settings.user_data_dir).map_err(|e| {
            BrowserError::Launch(format!("cannot create the profile directory: {e}"))
        })?;
        recover_orphan(&settings.user_data_dir).await;
        // The last browser on it may still be on its way out.
        if !profile::wait_until_free(&settings.user_data_dir, Duration::from_secs(5)).await {
            return Err(BrowserError::ProfileBusy);
        }

        let mut builder = BrowserConfig::builder()
            .chrome_executable(&settings.chrome)
            .user_data_dir(&settings.user_data_dir)
            // chromiumoxide ignores certificate errors by default; scrapr does not.
            .respect_https_errors()
            .launch_timeout(Duration::from_secs(30))
            .request_timeout(settings.nav_timeout)
            .viewport(Viewport {
                width: 1366,
                height: 900,
                device_scale_factor: None,
                emulating_mobile: false,
                is_landscape: true,
                has_touch: false,
            })
            .window_size(1366, 900)
            .arg("no-default-browser-check")
            .arg("disable-background-mode");
        builder = if settings.headless {
            builder.new_headless_mode()
        } else {
            builder.with_head()
        };
        if let Some(arg) = settings.proxy.as_deref().and_then(proxy_arg) {
            builder = builder.arg(("proxy-server", arg.as_str()));
        }
        let config = builder.build().map_err(BrowserError::Launch)?;

        let started = Instant::now();
        let (mut browser, mut handler) = Browser::launch(config)
            .await
            .map_err(|e| BrowserError::Launch(describe_launch_error(&e)))?;
        if let Some(child) = browser.get_mut_child() {
            procguard::tie_child(child.as_mut_inner());
        }
        let handler = tokio::spawn(async move {
            while let Some(event) = handler.next().await {
                if let Err(e) = event {
                    tracing::trace!("browser connection: {e}");
                }
            }
        });
        tracing::debug!(
            ms = started.elapsed().as_millis() as u64,
            headless = settings.headless,
            ephemeral = settings.ephemeral,
            "browser started"
        );

        let session = Self {
            browser: tokio::sync::Mutex::new(Some(browser)),
            handler,
            tabs: tokio::sync::Semaphore::new(settings.max_tabs.max(1)),
            settings,
            guard,
            limiter,
            closed: AtomicBool::new(false),
            opened,
            _lock: lock,
        };

        let params: Vec<CookieParam> = session
            .settings
            .cookies
            .iter()
            .filter_map(to_cookie_param)
            .collect();
        if !params.is_empty() {
            let count = params.len();
            let outcome = {
                let slot = session.browser.lock().await;
                match slot.as_ref() {
                    Some(b) => b.set_cookies(params).await.map(|_| ()),
                    None => Ok(()),
                }
            };
            if outcome.is_err() {
                session.close().await;
                // The protocol error could echo cookie data, so it is not shown.
                return Err(BrowserError::Other(
                    "could not load the cookie file into the browser".into(),
                ));
            }
            tracing::debug!(count, "loaded cookies into the browser");
        }
        Ok(session)
    }

    /// False once the browser has gone away (closed or crashed).
    pub fn is_alive(&self) -> bool {
        !self.closed.load(Ordering::SeqCst) && !self.handler.is_finished()
    }

    pub fn settings(&self) -> &BrowserSettings {
        &self.settings
    }

    /// How long this session has held its profile.
    pub fn held_for(&self) -> Duration {
        self.opened.elapsed()
    }

    /// Open `url` in a new tab, wait for it to render, and read it.
    pub async fn fetch_page(
        &self,
        url: &Url,
        req: &PageRequest,
    ) -> Result<RenderedPage, BrowserError> {
        self.guard
            .check_url(url)
            .await
            .map_err(BrowserError::Blocked)?;
        // A profile that is to be handed over is not held for the sake of
        // waiting: what has not begun by half the time does not begin.
        let by = self.settings.max_hold.map(|hold| self.opened + hold / 2);
        let later = BrowserError::HoldOver { for_turn: false };
        let _permit = match until(by, self.tabs.acquire()).await {
            Some(permit) => {
                permit.map_err(|_| BrowserError::Other("the browser was closed".into()))?
            }
            None => return Err(later),
        };
        let _budget = match &self.settings.tab_budget {
            Some(budget) => match until(by, budget.acquire()).await {
                Some(permit) => permit.ok(),
                None => return Err(later),
            },
            None => None,
        };
        // A turn that is over is lost: the next one may be here already.
        let turn = req.turn.filter(|turn| turn.elapsed() < TURN_LASTS);
        let host = url.host_str().unwrap_or_default();
        if turn.is_none() {
            let most = by.map(|by| by.saturating_duration_since(Instant::now()));
            self.limiter
                .acquire_within(host, most)
                .await
                .map_err(|_: TooFar| BrowserError::HoldOver { for_turn: true })?;
        }
        let mut tab = {
            let slot = self.browser.lock().await;
            let browser = slot
                .as_ref()
                .ok_or_else(|| BrowserError::Other("the browser was closed".into()))?;
            Tab {
                page: browser.new_page("about:blank").await.map_err(other)?,
                pump: None,
                closed: false,
            }
        };
        if let Some(turn) = turn {
            tokio::time::sleep_until(turn.into()).await;
        }
        if self.limiter.is_off_limits(host, host, req.visitor) {
            tab.close().await;
            return Err(BrowserError::SiteStopped);
        }
        let way = req.way_in.as_deref();
        if way.is_some_and(|way| self.limiter.is_way_closed(way)) {
            tab.close().await;
            return Err(BrowserError::WayClosed);
        }
        let state = Arc::new(Mutex::new(NavState::default()));
        let driving = self.drive(&tab.page, url, req, &state, &mut tab.pump);
        let result = match self.settings.max_hold {
            Some(limit) => tokio::time::timeout_at((self.opened + limit).into(), driving)
                .await
                .unwrap_or(Err(BrowserError::Timeout)),
            None => driving.await,
        };
        if let Ok(shown) = &result
            && let Some(status) = shown.http_status
            && let Some(host) = shown.final_url.host_str()
        {
            let asked = lock_state(&state)
                .documents
                .iter()
                .rev()
                .find(|d| d.status == status)
                .and_then(|d| d.retry_after);
            if status == 429 {
                self.limiter.pause(host, asked).await;
            } else if self.settings.tab_budget.is_some()
                && is_retryable_status(status)
                && let Some(asked) = asked
            {
                // A swarm run tries again, but not before that.
                let pause = Some(asked.min(MAX_RETRY_AFTER));
                self.limiter.pause(host, pause).await;
            }
        }
        tab.close().await;
        result
    }

    async fn drive(
        &self,
        page: &Page,
        url: &Url,
        req: &PageRequest,
        state: &Arc<Mutex<NavState>>,
        pump: &mut Option<tokio::task::JoinHandle<()>>,
    ) -> Result<RenderedPage, BrowserError> {
        if let Some(ua) = &self.settings.user_agent {
            page.set_user_agent(ua.as_str()).await.map_err(other)?;
        }
        let main_frame = page
            .mainframe()
            .await
            .ok()
            .flatten()
            .map(|f| f.inner().clone());

        let events = PageEvents {
            responses: page.event_listener().await.map_err(other)?,
            will_send: page.event_listener().await.map_err(other)?,
            finished: page.event_listener().await.map_err(other)?,
            failed: page.event_listener().await.map_err(other)?,
            paused: page.event_listener().await.map_err(other)?,
        };
        *pump = Some(tokio::spawn(pump_events(
            page.clone(),
            self.guard.clone(),
            self.limiter.clone(),
            url.clone(),
            main_frame.clone(),
            state.clone(),
            events,
        )));
        let capturing = match &req.capture {
            Some(wanted) => Some(Capturing::start(page, url, wanted.path_end).await?),
            None => None,
        };
        page.execute(
            FetchEnableParams::builder()
                .pattern(
                    RequestPattern::builder()
                        .url_pattern("*")
                        .request_stage(RequestStage::Request)
                        .build(),
                )
                .build(),
        )
        .await
        .map_err(other)?;

        let mut warnings: Vec<String> = Vec::new();
        let nav_timeout = self.settings.nav_timeout;
        let navigation = tokio::time::timeout(
            nav_timeout + Duration::from_secs(2),
            page.goto(url.as_str()),
        )
        .await;
        let mut timed_out = false;
        let mut aborted = false;
        let mut refused = false;
        match navigation {
            Ok(Ok(_)) => {}
            Err(_) | Ok(Err(CdpError::Timeout)) => timed_out = true,
            Ok(Err(CdpError::ChromeMessage(msg))) => {
                if let Some(why) = lock_state(state).stopped() {
                    return Err(why);
                }
                if msg.contains("ERR_ABORTED") {
                    aborted = true;
                } else if msg.contains("ERR_HTTP_RESPONSE_CODE_FAILURE") {
                    refused = true;
                } else {
                    return Err(BrowserError::Navigation(clean_net_error(&msg)));
                }
            }
            Ok(Err(e)) => return Err(other(e)),
        }
        let main_document = |st: &NavState| -> Option<DocResponse> {
            st.documents
                .iter()
                .rev()
                .find(|d| main_frame.is_none() || d.frame == main_frame)
                .or_else(|| st.documents.first())
                .cloned()
        };
        if refused {
            // The server answered with an error status and no page. The
            // status says more than Chrome's error code does, so that is
            // what gets reported. The event that carries it can arrive a
            // moment after the navigation fails.
            let mut answer = None;
            for _ in 0..20 {
                answer = main_document(&lock_state(state)).filter(|d| d.status >= 400);
                if answer.is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            return match answer {
                Some(d) => {
                    let redirects = lock_state(state).redirects.clone();
                    Ok(RenderedPage::without_a_body(d, url, redirects, warnings))
                }
                None => Err(BrowserError::Navigation(
                    "the server answered with an error status and an empty page".into(),
                )),
            };
        }
        if timed_out && self.outlast_the_line(state).await {
            timed_out = false;
        }
        if timed_out {
            if main_document(&lock_state(state)).is_none() {
                return Err(BrowserError::Timeout);
            }
            warnings.push(format!(
                "navigation_timeout: the page was still loading after {} s",
                nav_timeout.as_secs()
            ));
        }
        if aborted {
            // A download or an empty response: there is no page to read.
            let doc = main_document(&lock_state(state));
            return match doc {
                Some(d)
                    if matches!(
                        content_kind(Some(&d.mime), b""),
                        ContentKind::Binary(_) | ContentKind::Pdf
                    ) =>
                {
                    Ok(RenderedPage {
                        final_url: Url::parse(&d.url).unwrap_or_else(|_| url.clone()),
                        http_status: Some(d.status).filter(|s| *s > 0),
                        mime: Some(d.mime.clone()),
                        html: None,
                        text_body: None,
                        unsupported: Some(d.mime),
                        truncated: false,
                        redirects: lock_state(state).redirects.clone(),
                        warnings,
                        captured: Vec::new(),
                    })
                }
                _ => Err(BrowserError::Navigation(
                    "the navigation was aborted (the URL may be a download)".into(),
                )),
            };
        }

        if let Some(selector) = &req.wait_for {
            let limit = req.wait_limit.map_or(nav_timeout, |l| l.min(nav_timeout));
            let found = self.wait_for_selector(page, selector, limit).await;
            if !found {
                warnings.push(format!(
                    "wait_for_timeout: no element matched `{selector}` within {} s",
                    limit.as_secs()
                ));
            }
        }
        if !timed_out {
            self.settle(page, state).await;
        }

        if let Some(why) = lock_state(state).stopped() {
            // The page tried to send the tab somewhere private after loading,
            // say.
            return Err(why);
        }
        let (doc, redirects, blocked_other) = {
            let st = lock_state(state);
            (main_document(&st), st.redirects.clone(), st.blocked_other)
        };
        if blocked_other > 0 {
            warnings.push(format!(
                "ssrf_guard: blocked {blocked_other} request(s) the page made to private or \
                 local addresses"
            ));
        }

        let current = page.url().await.ok().flatten();
        if current
            .as_deref()
            .is_some_and(|u| u.starts_with("chrome-error://"))
        {
            // The page led to one that answered with a status and no more.
            if let Some(d) = doc.filter(|d| d.status >= 400) {
                return Ok(RenderedPage::without_a_body(d, url, redirects, warnings));
            }
            return Err(BrowserError::Navigation("the page failed to load".into()));
        }
        let final_url = current
            .as_deref()
            .and_then(|u| Url::parse(u).ok())
            .filter(|u| matches!(u.scheme(), "http" | "https"))
            .or_else(|| doc.as_ref().and_then(|d| Url::parse(&d.url).ok()))
            .unwrap_or_else(|| url.clone());

        let mime = doc
            .as_ref()
            .map(|d| d.mime.clone())
            .filter(|m| !m.is_empty());
        let http_status = doc.as_ref().map(|d| d.status).filter(|s| *s > 0);
        let cap = self.settings.max_html_bytes;
        let kind = match &mime {
            Some(m) => content_kind(Some(m), b""),
            None => ContentKind::Html,
        };
        let mut page_out = RenderedPage {
            final_url,
            http_status,
            mime,
            html: None,
            text_body: None,
            unsupported: None,
            truncated: false,
            redirects,
            warnings,
            captured: Vec::new(),
        };
        match kind {
            ContentKind::Binary(m) => page_out.unsupported = Some(m),
            ContentKind::Pdf => page_out.unsupported = page_out.mime.clone(),
            ContentKind::Html => {
                let html = page.content().await.map_err(other)?;
                let (html, truncated) = truncate_at_char_boundary(html, cap);
                page_out.html = Some(html);
                page_out.truncated = truncated;
            }
            ContentKind::Json | ContentKind::Xml | ContentKind::Text => {
                let raw = match &doc {
                    Some(d) => read_body(page, &d.request_id).await,
                    None => None,
                };
                let raw = match raw {
                    Some(r) => r,
                    None => page
                        .evaluate("document.body ? document.body.innerText : ''")
                        .await
                        .ok()
                        .and_then(|v| v.into_value::<String>().ok())
                        .unwrap_or_default(),
                };
                let (raw, truncated) = truncate_at_char_boundary(raw, cap);
                page_out.text_body = Some(raw);
                page_out.truncated = truncated;
            }
        }
        // Last, because scrolling takes what was at the top off some pages.
        if let (Some(capturing), Some(wanted)) = (capturing, &req.capture) {
            if page_out.http_status.is_none_or(|s| s < 400) {
                self.scroll_for_more(page, url, wanted, &capturing).await;
            }
            page_out.captured = capturing.take();
        }
        Ok(page_out)
    }

    /// Scroll down until the page has asked for enough, stops asking, is
    /// refused, or the time is up.
    async fn scroll_for_more(
        &self,
        page: &Page,
        url: &Url,
        wanted: &Capture,
        capturing: &Capturing,
    ) {
        /// How long an answer may take after the page was scrolled.
        const PATIENCE: Duration = Duration::from_secs(4);
        /// Scrolls in a row that brought nothing new.
        const MOST_IDLE: u32 = 3;
        let mut deadline = Instant::now() + wanted.limit;
        if let Some(hold) = self.settings.max_hold {
            // Leave time to hand over what there is.
            deadline = deadline.min(self.opened + hold.saturating_sub(Duration::from_secs(5)));
        }
        let mut have = 0;
        let mut answers = 0;
        let mut idle = 0;
        loop {
            let patience = deadline.min(Instant::now() + PATIENCE);
            while capturing.answers() <= answers && Instant::now() < patience {
                tokio::time::sleep(POLL).await;
            }
            let bodies = capturing.bodies();
            answers = capturing.answers();
            let now_have = (wanted.count)(&bodies, &wanted.about);
            idle = if now_have > have { 0 } else { idle + 1 };
            have = now_have;
            // Without a first answer there is nothing to ask for more of.
            if answers == 0
                || have >= wanted.want
                || idle >= MOST_IDLE
                || capturing.refused().is_some()
                || Instant::now() >= deadline
            {
                break;
            }
            // Each scroll makes the page ask its site for something.
            if let Some(host) = url.host_str() {
                let turn = self.limiter.acquire(host);
                if tokio::time::timeout_at(deadline.into(), turn)
                    .await
                    .is_err()
                    || self.limiter.is_stopped(host)
                {
                    break;
                }
            }
            let _ = page
                .evaluate("window.scrollTo(0, document.documentElement.scrollHeight)")
                .await;
        }
        if capturing.refused() == Some(429)
            && let Some(host) = url.host_str()
        {
            self.limiter.pause(host, None).await;
        }
    }

    async fn wait_for_selector(&self, page: &Page, selector: &str, timeout: Duration) -> bool {
        let Ok(quoted) = serde_json::to_string(selector) else {
            return false;
        };
        let script = format!(
            "(() => {{ try {{ return document.querySelector({quoted}) !== null; }} catch (e) {{ return false; }} }})()"
        );
        let deadline = Instant::now() + timeout;
        loop {
            let found = page
                .evaluate(script.as_str())
                .await
                .ok()
                .and_then(|v| v.into_value::<bool>().ok())
                .unwrap_or(false);
            if found {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(POLL).await;
        }
    }

    /// The time a redirect spent in line does not count as loading. Wait for
    /// the page it leads to, if that is what the navigation ran out of time
    /// for, and say whether something came of it.
    async fn outlast_the_line(&self, state: &Arc<Mutex<NavState>>) -> bool {
        if !lock_state(state).documents.is_empty() {
            return false;
        }
        loop {
            {
                let st = lock_state(state);
                if !st.in_line {
                    if !st.documents.is_empty() || st.stopped().is_some() {
                        return true;
                    }
                    if st
                        .turn_came
                        .is_none_or(|at| at.elapsed() >= self.settings.nav_timeout)
                    {
                        return false;
                    }
                }
            }
            tokio::time::sleep(POLL).await;
        }
    }

    /// Wait until the page stops changing: the document is complete, no
    /// script or data request is in flight, and the amount of text and the
    /// number of elements held still for a moment. Bounded by `settle`.
    ///
    /// A page that holds still while it shows a loading indicator, or next
    /// to no text, is probably waiting on a timer: it gets all of `settle`.
    async fn settle(&self, page: &Page, state: &Arc<Mutex<NavState>>) {
        const PROBE: &str = r#"(() => {
            const b = document.body, text = b ? b.innerText.length : 0;
            const shown = e => e.getClientRects().length > 0 && getComputedStyle(e).visibility !== 'hidden';
            const busy = [...document.querySelectorAll('[aria-busy="true"], [role="progressbar"], ' +
                '[class*="spinner" i], [class*="loading" i], [class*="loader" i], img[src*="loader" i]')]
                .slice(0, 50).some(shown);
            const waiting = document.scripts.length > 0 && (busy || text < 300);
            return [document.readyState, text, document.getElementsByTagName('*').length, waiting];
        })()"#;
        let mut deadline = Instant::now() + self.settings.settle;
        let mut last: Option<(u64, u64)> = None;
        let mut stable = 0u32;
        loop {
            tokio::time::sleep(POLL).await;
            let probe = page
                .evaluate(PROBE)
                .await
                .ok()
                .and_then(|v| v.into_value::<(String, u64, u64, bool)>().ok());
            let (inflight, in_line) = {
                let st = lock_state(state);
                (st.inflight.len(), st.in_line && st.led <= MOST_LED)
            };
            if in_line {
                // What is shown is about to be replaced. (A page that keeps
                // loading itself again is not waited for each time.)
                stable = 0;
                deadline = Instant::now() + self.settings.settle;
                continue;
            }
            match probe {
                Some((ready, text, nodes, waiting)) => {
                    let now = (text, nodes);
                    if ready == "complete" && inflight == 0 && !waiting && last == Some(now) {
                        stable += 1;
                    } else {
                        stable = 0;
                    }
                    last = Some(now);
                }
                // The page is navigating; start over.
                None => {
                    stable = 0;
                    last = None;
                }
            }
            if stable >= STABLE_POLLS || Instant::now() >= deadline {
                return;
            }
        }
    }

    /// Cookies stored in the browser for `site` (a registrable domain),
    /// without their values.
    pub async fn cookie_summaries(&self, site: &str) -> Result<Vec<CookieSummary>, BrowserError> {
        let slot = self.browser.lock().await;
        let browser = slot
            .as_ref()
            .ok_or_else(|| BrowserError::Other("the browser was closed".into()))?;
        let cookies = browser
            .get_cookies()
            .await
            .map_err(|_| BrowserError::Other("could not read the browser's cookie list".into()))?;
        let site = site.to_ascii_lowercase();
        Ok(cookies
            .into_iter()
            .filter(|c| {
                let d = c.domain.trim_start_matches('.').to_ascii_lowercase();
                d == site || d.ends_with(&format!(".{site}"))
            })
            .map(|c| CookieSummary {
                name: c.name,
                domain: c.domain,
                expires: (!c.session && c.expires > 0.0).then_some(c.expires as i64),
            })
            .collect())
    }

    /// The cookies stored in the browser for `site` (a registrable
    /// domain), values included. For handing the user's own session to
    /// another fetcher; callers must never log or store them.
    pub(crate) async fn export_cookies(
        &self,
        site: &str,
    ) -> Result<Vec<ImportedCookie>, BrowserError> {
        let slot = self.browser.lock().await;
        let browser = slot
            .as_ref()
            .ok_or_else(|| BrowserError::Other("the browser was closed".into()))?;
        let cookies = browser
            .get_cookies()
            .await
            .map_err(|_| BrowserError::Other("could not read the browser's cookie list".into()))?;
        let site = site.to_ascii_lowercase();
        Ok(cookies
            .into_iter()
            .filter_map(|c| {
                let include_subdomains = c.domain.starts_with('.');
                let domain = c.domain.trim_start_matches('.').to_ascii_lowercase();
                if domain != site && !domain.ends_with(&format!(".{site}")) {
                    return None;
                }
                Some(ImportedCookie {
                    name: c.name,
                    value: c.value,
                    domain,
                    include_subdomains,
                    path: if c.path.is_empty() {
                        "/".to_string()
                    } else {
                        c.path
                    },
                    secure: c.secure,
                    http_only: c.http_only,
                    expires: (!c.session && c.expires > 0.0).then_some(c.expires as i64),
                    same_site: None,
                })
            })
            .collect())
    }

    /// Close the browser and wait for it to exit.
    pub async fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.tabs.close();
        let taken = self.browser.lock().await.take();
        if let Some(mut browser) = taken {
            let _ = tokio::time::timeout(Duration::from_secs(5), browser.close()).await;
            if tokio::time::timeout(Duration::from_secs(8), browser.wait())
                .await
                .is_err()
            {
                let _ = browser.kill().await;
            }
        }
        self.handler.abort();
        if self.settings.ephemeral {
            let dir = self.settings.user_data_dir.clone();
            // Chrome's helper processes can hold files for a moment.
            for attempt in 0..10u32 {
                if std::fs::remove_dir_all(&dir).is_ok() || !dir.exists() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100 * u64::from(attempt + 1))).await;
            }
        }
    }
}

impl Drop for BrowserSession {
    fn drop(&mut self) {
        // Dropping `Browser` kills Chrome (kill_on_drop); this only stops
        // the connection task. A throwaway profile that could not be
        // removed here is swept up by a later run.
        self.handler.abort();
        if self.settings.ephemeral && !self.closed.load(Ordering::SeqCst) {
            let _ = std::fs::remove_dir_all(&self.settings.user_data_dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_credentials_are_not_passed_to_chrome() {
        assert_eq!(
            proxy_arg("http://user:secret@proxy.example:8080").as_deref(),
            Some("http://proxy.example:8080")
        );
        assert_eq!(
            proxy_arg("socks5://127.0.0.1:1080").as_deref(),
            Some("socks5://127.0.0.1:1080")
        );
        assert_eq!(proxy_arg("not a url"), None);
    }

    #[test]
    fn cookies_convert_to_browser_cookies() {
        let host_only = ImportedCookie {
            name: "session".into(),
            value: "v".into(),
            domain: "example.com".into(),
            include_subdomains: false,
            path: "/".into(),
            secure: true,
            http_only: true,
            expires: Some(4_102_444_800),
            same_site: Some(SameSite::Lax),
        };
        let p = to_cookie_param(&host_only).unwrap();
        assert_eq!(p.url.as_deref(), Some("https://example.com/"));
        assert_eq!(p.domain, None);
        assert_eq!(p.secure, Some(true));
        assert_eq!(p.http_only, Some(true));
        assert_eq!(p.same_site, Some(CookieSameSite::Lax));
        assert_eq!(*p.expires.unwrap().inner(), 4_102_444_800.0);

        let wide = ImportedCookie {
            include_subdomains: true,
            expires: None,
            ..host_only
        };
        let p = to_cookie_param(&wide).unwrap();
        assert_eq!(p.domain.as_deref(), Some(".example.com"));
        assert_eq!(p.url, None);
        assert!(p.expires.is_none());
    }

    #[test]
    fn long_documents_are_cut_on_a_character_boundary() {
        let (s, cut) = truncate_at_char_boundary("héllo".to_string(), 2);
        assert_eq!(s, "h");
        assert!(cut);
        let (s, cut) = truncate_at_char_boundary("abc".to_string(), 10);
        assert_eq!(s, "abc");
        assert!(!cut);
    }

    #[test]
    fn network_errors_read_like_sentences() {
        assert_eq!(
            clean_net_error("net::ERR_NAME_NOT_RESOLVED"),
            "the host name could not be resolved"
        );
        assert!(clean_net_error("net::ERR_CERT_AUTHORITY_INVALID").starts_with("TLS error"));
        assert_eq!(
            clean_net_error("net::ERR_SOMETHING_NEW"),
            "net::ERR_SOMETHING_NEW"
        );
    }

    #[test]
    fn stale_throwaway_profiles_are_swept() {
        let dir = tempfile::tempdir().unwrap();
        let stale = dir.path().join("chrome-old");
        let unrelated = dir.path().join("keep-me");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::create_dir_all(&unrelated).unwrap();
        // "older than zero" makes both directories old enough
        std::thread::sleep(Duration::from_millis(20));
        sweep_stale_profiles(dir.path(), Duration::ZERO);
        assert!(!stale.exists());
        assert!(unrelated.exists());
    }
}
