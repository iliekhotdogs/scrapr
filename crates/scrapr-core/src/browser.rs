//! Browser fetcher: render a page in a real Chrome over the DevTools
//! protocol.
//!
//! What this deliberately does not do: hide the automation, spoof a
//! fingerprint, or solve challenges. Chrome runs with its normal automation
//! flags and, unless the user opts in to something else, its own
//! `HeadlessChrome` User-Agent. A site that refuses that gets reported as
//! `blocked`.
//!
//! Every request the page makes is checked by the SSRF guard (unless
//! private addresses were allowed), so a page cannot use the browser to
//! reach localhost or the local network.

use crate::cookies::{ImportedCookie, SameSite};
use crate::guard::{SsrfBlocked, SsrfGuard};
use crate::http::{ContentKind, content_kind};
use crate::procguard;
use crate::profile::{self, ProfileLock};
use crate::rate::RateLimiter;
use base64::Engine;
use chromiumoxide::Page;
use chromiumoxide::browser::{Browser, BrowserConfig};
use chromiumoxide::cdp::browser_protocol::fetch::{
    ContinueRequestParams, EnableParams as FetchEnableParams, EventRequestPaused,
    FailRequestParams, RequestPattern, RequestStage,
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
}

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
}

/// Per-page options.
#[derive(Debug, Clone, Default)]
pub struct PageRequest {
    /// Wait for an element matching this CSS selector before reading.
    pub wait_for: Option<String>,
    /// The longest to wait for it. The navigation timeout when not set,
    /// and never longer than that.
    pub wait_limit: Option<Duration>,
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
}

#[derive(Debug, Default)]
struct NavState {
    documents: Vec<DocResponse>,
    /// Requests that matter for "has the page finished loading".
    inflight: HashSet<String>,
    redirects: Vec<String>,
    blocked_main: Option<SsrfBlocked>,
    blocked_other: usize,
}

fn lock_state(state: &Mutex<NavState>) -> std::sync::MutexGuard<'_, NavState> {
    state.lock().unwrap_or_else(|e| e.into_inner())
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

async fn next_opt<S>(stream: &mut Option<S>) -> Option<S::Item>
where
    S: futures::Stream + Unpin,
{
    match stream {
        Some(s) => s.next().await,
        None => std::future::pending().await,
    }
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

/// Streams of the page events the fetcher watches.
struct PageEvents {
    responses: EventStream<EventResponseReceived>,
    will_send: EventStream<EventRequestWillBeSent>,
    finished: EventStream<EventLoadingFinished>,
    failed: EventStream<EventLoadingFailed>,
    paused: Option<EventStream<EventRequestPaused>>,
}

/// Follow the page's network activity and enforce the SSRF guard on every
/// request it makes. Runs until aborted.
async fn pump_events(
    page: Page,
    guard: Arc<SsrfGuard>,
    main_frame: Option<String>,
    state: Arc<Mutex<NavState>>,
    mut ev: PageEvents,
) {
    let mut verdicts: HashMap<String, Result<(), SsrfBlocked>> = HashMap::new();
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
            Some(e) = next_opt(&mut ev.paused) => {
                let verdict = match Url::parse(&e.request.url) {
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
                match verdict {
                    Ok(()) => {
                        let _ = page
                            .execute(ContinueRequestParams::new(e.request_id.clone()))
                            .await;
                    }
                    Err(blocked) => {
                        let is_main_doc = e.resource_type == ResourceType::Document
                            && (main_frame.is_none()
                                || Some(e.frame_id.inner()) == main_frame.as_ref());
                        {
                            let mut st = lock_state(&state);
                            if is_main_doc {
                                st.blocked_main.get_or_insert(blocked);
                            } else {
                                st.blocked_other += 1;
                            }
                        }
                        let _ = page
                            .execute(FailRequestParams::new(
                                e.request_id.clone(),
                                ErrorReason::BlockedByClient,
                            ))
                            .await;
                    }
                }
            }
            else => break,
        }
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
        std::fs::create_dir_all(&settings.user_data_dir).map_err(|e| {
            BrowserError::Launch(format!("cannot create the profile directory: {e}"))
        })?;
        recover_orphan(&settings.user_data_dir).await;
        if profile::chrome_is_using(&settings.user_data_dir) {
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
        let _permit = self
            .tabs
            .acquire()
            .await
            .map_err(|_| BrowserError::Other("the browser was closed".into()))?;
        if let Some(host) = url.host_str() {
            self.limiter.acquire(host).await;
        }
        let page = {
            let slot = self.browser.lock().await;
            let browser = slot
                .as_ref()
                .ok_or_else(|| BrowserError::Other("the browser was closed".into()))?;
            browser.new_page("about:blank").await.map_err(other)?
        };
        let state = Arc::new(Mutex::new(NavState::default()));
        let mut pump: Option<tokio::task::JoinHandle<()>> = None;
        let result = self.drive(&page, url, req, &state, &mut pump).await;
        if let Some(task) = pump {
            task.abort();
        }
        let _ = tokio::time::timeout(Duration::from_secs(5), page.close()).await;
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

        let intercept = !self.guard.allows_private();
        let events = PageEvents {
            responses: page.event_listener().await.map_err(other)?,
            will_send: page.event_listener().await.map_err(other)?,
            finished: page.event_listener().await.map_err(other)?,
            failed: page.event_listener().await.map_err(other)?,
            paused: if intercept {
                Some(page.event_listener().await.map_err(other)?)
            } else {
                None
            },
        };
        *pump = Some(tokio::spawn(pump_events(
            page.clone(),
            self.guard.clone(),
            main_frame.clone(),
            state.clone(),
            events,
        )));
        if intercept {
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
        }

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
                if let Some(blocked) = lock_state(state).blocked_main.clone() {
                    return Err(BrowserError::Blocked(blocked));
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
                Some(d) => Ok(RenderedPage {
                    final_url: Url::parse(&d.url).unwrap_or_else(|_| url.clone()),
                    http_status: Some(d.status),
                    mime: Some(d.mime).filter(|m| !m.is_empty()),
                    html: Some(String::new()),
                    text_body: None,
                    unsupported: None,
                    truncated: false,
                    redirects: lock_state(state).redirects.clone(),
                    warnings,
                }),
                None => Err(BrowserError::Navigation(
                    "the server answered with an error status and an empty page".into(),
                )),
            };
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

        if let Some(blocked) = lock_state(state).blocked_main.clone() {
            // The page tried to send the tab somewhere private after loading.
            return Err(BrowserError::Blocked(blocked));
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
                    Some(d) => self.response_body(page, &d.request_id).await,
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
        Ok(page_out)
    }

    /// The body of a response exactly as it was received.
    async fn response_body(&self, page: &Page, request_id: &str) -> Option<String> {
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
        let deadline = Instant::now() + self.settings.settle;
        let mut last: Option<(u64, u64)> = None;
        let mut stable = 0u32;
        loop {
            tokio::time::sleep(POLL).await;
            let probe = page
                .evaluate(PROBE)
                .await
                .ok()
                .and_then(|v| v.into_value::<(String, u64, u64, bool)>().ok());
            let inflight = lock_state(state).inflight.len();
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
