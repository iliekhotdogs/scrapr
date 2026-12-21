//! The fetch pipeline: request -> cache -> fetcher -> extraction -> result.

use crate::adapters::{self, AdapterMemo, Route};
use crate::browser::{BrowserError, BrowserSession, BrowserSettings, PageRequest};
use crate::cache::Cache;
use crate::config::{Config, Paths, find_chrome};
use crate::cookies::{ImportedCookie, build_jar, load_cookie_file};
use crate::detect::viewed_as;
use crate::error::Result;
use crate::extract::{ExtractOptions, SelectorSpec};
use crate::guard::SsrfGuard;
use crate::http::{HttpClient, HttpError, HttpSettings, RequestOptions};
use crate::page::{Analysis, PageBody, PageInput, analyze_page};
use crate::profile;
use crate::rate::RateLimiter;
use crate::result::{AdapterKind, FetchResult, Method, Status, ViewedAs, now_unix, sha256_hex};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use url::Url;

/// How long session cookies read from the browser profile are reused.
const PROFILE_COOKIE_TTL: Duration = Duration::from_secs(600);
type SiteCookies = Arc<Vec<ImportedCookie>>;

/// How to fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// Plain HTTP first; the browser when the page needs it.
    #[default]
    Auto,
    /// Plain HTTP only.
    Static,
    /// Always render in the browser.
    Browser,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Auto => "auto",
            Mode::Static => "static",
            Mode::Browser => "browser",
        }
    }
}

#[derive(Debug, Clone)]
pub struct FetchOptions {
    pub mode: Mode,
    pub selectors: Vec<SelectorSpec>,
    /// Use the whole page instead of the detected article.
    pub full_page: bool,
    /// Include the raw HTML in the result.
    pub include_html: bool,
    /// Read from and write to the cache.
    pub use_cache: bool,
    /// Fetch anew even when a copy is cached, and put the new copy in its
    /// place: the cache is written but not read.
    pub refresh: bool,
    /// Cache lifetime override in seconds.
    pub ttl_secs: Option<u64>,
    /// Browser only: wait for an element matching this CSS selector.
    pub wait_for: Option<String>,
    /// Use the site adapters (Reddit, YouTube, X). Off: every URL is
    /// fetched as an ordinary page.
    pub adapters: bool,
    /// Adapters: how many items to ask for (comments of a thread, posts of
    /// a listing, comments under a video).
    pub limit: Option<u32>,
    /// YouTube: caption languages in order of preference. Empty: the
    /// configured ones.
    pub languages: Vec<String>,
    /// YouTube: also fetch the comments under the video.
    pub comments: bool,
}

impl Default for FetchOptions {
    fn default() -> Self {
        Self {
            mode: Mode::Auto,
            selectors: Vec::new(),
            full_page: false,
            include_html: false,
            use_cache: true,
            refresh: false,
            ttl_secs: None,
            wait_for: None,
            adapters: true,
            limit: None,
            languages: Vec::new(),
            comments: false,
        }
    }
}

/// Parse what the user typed into a fetchable URL. A missing scheme means
/// https.
pub fn parse_target_url(input: &str) -> std::result::Result<Url, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("the URL is empty".into());
    }
    let candidate = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    let url = Url::parse(&candidate).map_err(|e| e.to_string())?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!(
            "unsupported scheme `{}` (only http and https)",
            url.scheme()
        ));
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err("the URL has no host".into());
    }
    Ok(url)
}

/// Map a transport failure onto a result.
pub(crate) fn apply_http_error(result: &mut FetchResult, err: &HttpError) {
    result.status = match err {
        HttpError::Timeout => Status::Timeout,
        _ => Status::Error,
    };
    result.error = Some(err.to_string());
}

/// The browsers an engine has running: one on the saved profile (for
/// sites the user logged in to) and one on a throwaway profile (for
/// everything else).
#[derive(Default)]
struct Browsers {
    saved: Option<Arc<BrowserSession>>,
    throwaway: Option<Arc<BrowserSession>>,
}

pub struct Scrapr {
    config: Config,
    paths: Paths,
    http: HttpClient,
    guard: Arc<SsrfGuard>,
    limiter: Arc<RateLimiter>,
    cache: Option<Cache>,
    cookies: Arc<Vec<ImportedCookie>>,
    browsers: tokio::sync::Mutex<Browsers>,
    /// Session cookies read from the saved browser profile, per site.
    profile_cookies: tokio::sync::Mutex<HashMap<String, (std::time::Instant, SiteCookies)>>,
    /// Per-adapter notes the engine keeps between fetches.
    pub(crate) memo: AdapterMemo,
}

impl std::fmt::Debug for Scrapr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Scrapr")
            .field("home", &self.paths.home)
            .field("cache", &self.cache.is_some())
            .field("cookies", &self.cookies.len())
            .finish_non_exhaustive()
    }
}

impl Scrapr {
    /// Build an engine from a config. Fails on an invalid config or an
    /// unreadable cookie file; a cache that cannot be opened is only a
    /// warning.
    pub async fn new(config: Config, paths: Paths) -> Result<Self> {
        config.validate()?;
        let guard =
            Arc::new(SsrfGuard::new(config.allow_private).with_allowed_hosts(&config.allow_hosts));
        let limiter = Arc::new(RateLimiter::new(
            config.rate_limit.default_rps,
            &config.rate_limit.domains,
        ));

        let cookies: Vec<ImportedCookie> = match &config.cookie_file {
            Some(path) => {
                let all = load_cookie_file(path)?;
                let now = now_unix();
                let live: Vec<ImportedCookie> =
                    all.into_iter().filter(|c| !c.is_expired(now)).collect();
                tracing::info!(count = live.len(), "loaded cookies from the cookie file");
                live
            }
            None => Vec::new(),
        };
        let (jar, _) = build_jar(&cookies, now_unix());

        let http = HttpClient::new(
            HttpSettings {
                user_agent: config.user_agent.clone(),
                headers: config.headers.clone(),
                proxy: config.proxy.clone(),
                timeout: Duration::from_secs(config.timeout_secs),
                max_body_bytes: config.max_body_bytes,
                max_redirects: config.max_redirects,
                retries: config.retries,
                backoff_base: Duration::from_millis(config.retry_backoff_ms),
            },
            guard.clone(),
            limiter.clone(),
            Some(Arc::new(jar)),
        )?;

        let cache = if config.cache.enabled {
            let path = config
                .cache
                .path
                .clone()
                .unwrap_or_else(|| paths.cache_db());
            match Cache::open(&path).await {
                Ok(c) => {
                    if let Err(e) = c.purge_expired(now_unix()).await {
                        tracing::debug!("cache purge failed: {e}");
                    }
                    Some(c)
                }
                Err(e) => {
                    tracing::warn!("cache disabled, cannot open {}: {e}", path.display());
                    None
                }
            }
        } else {
            None
        };

        Ok(Self {
            config,
            paths,
            http,
            guard,
            limiter,
            cache,
            cookies: Arc::new(cookies),
            browsers: tokio::sync::Mutex::new(Browsers::default()),
            profile_cookies: tokio::sync::Mutex::new(HashMap::new()),
            memo: AdapterMemo::default(),
        })
    }

    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn paths(&self) -> &Paths {
        &self.paths
    }

    pub fn http(&self) -> &HttpClient {
        &self.http
    }

    pub fn guard(&self) -> &Arc<SsrfGuard> {
        &self.guard
    }

    pub fn limiter(&self) -> &Arc<RateLimiter> {
        &self.limiter
    }

    /// Cookies loaded from the cookie file (never logged).
    pub fn cookies(&self) -> &Arc<Vec<ImportedCookie>> {
        &self.cookies
    }

    pub fn cache(&self) -> Option<&Cache> {
        self.cache.as_ref()
    }

    /// Close any running browser, then flush and close the cache.
    pub async fn shutdown(&self) {
        self.close_browsers().await;
        if let Some(c) = &self.cache {
            c.close().await;
        }
    }

    /// Close the browsers this engine started and say how many there were.
    /// They are started again on demand.
    pub async fn close_browsers(&self) -> usize {
        let (saved, throwaway) = {
            let mut slots = self.browsers.lock().await;
            (slots.saved.take(), slots.throwaway.take())
        };
        let mut closed = 0;
        for session in [saved, throwaway].into_iter().flatten() {
            session.close().await;
            closed += 1;
        }
        closed
    }

    /// Does the saved browser profile hold a login for `host`?
    pub fn has_saved_session(&self, host: &str) -> bool {
        let name = &self.config.browser.profile;
        let Ok(dir) = self.paths.profile_dir(name) else {
            return false;
        };
        if !dir.is_dir() {
            return false;
        }
        let Ok(sites_file) = self.paths.profile_sites(name) else {
            return false;
        };
        profile::covers(&profile::load_sites(&sites_file), host)
    }

    fn browser_settings(&self, saved: bool) -> std::result::Result<BrowserSettings, BrowserError> {
        let chrome = find_chrome(&self.config.browser).ok_or(BrowserError::ChromeNotFound)?;
        let name = &self.config.browser.profile;
        let (user_data_dir, ephemeral, lock_file) = if saved {
            let dir = self
                .paths
                .profile_dir(name)
                .map_err(|e| BrowserError::Launch(e.to_string()))?;
            let lock = self
                .paths
                .profile_lock(name)
                .map_err(|e| BrowserError::Launch(e.to_string()))?;
            (dir, false, Some(lock))
        } else {
            let tmp = self.paths.tmp_dir();
            crate::browser::sweep_stale_profiles(&tmp, Duration::from_secs(3600));
            let dir = tmp.join(format!(
                "chrome-{}-{:08x}",
                std::process::id(),
                fastrand::u32(..)
            ));
            (dir, true, None)
        };
        Ok(BrowserSettings {
            chrome,
            user_data_dir,
            ephemeral,
            lock_file,
            lock_timeout: Duration::from_secs(self.config.browser.lock_timeout_secs),
            headless: self.config.browser.headless,
            user_agent: self.config.browser.user_agent.clone(),
            proxy: self.config.proxy.clone(),
            nav_timeout: Duration::from_secs(self.config.browser.nav_timeout_secs),
            settle: Duration::from_millis(self.config.browser.settle_ms),
            max_html_bytes: usize::try_from(self.config.max_body_bytes).unwrap_or(usize::MAX),
            cookies: self.cookies.as_ref().clone(),
            max_tabs: 4,
        })
    }

    /// The browser that serves `host`, started on first use: the saved
    /// profile for sites the user logged in to, a throwaway one otherwise.
    pub async fn browser_for(
        &self,
        host: &str,
    ) -> std::result::Result<Arc<BrowserSession>, BrowserError> {
        self.browser(self.has_saved_session(host)).await
    }

    /// The browser on the saved profile (`saved`) or on a throwaway one,
    /// started on first use.
    pub async fn browser(
        &self,
        saved: bool,
    ) -> std::result::Result<Arc<BrowserSession>, BrowserError> {
        let mut slots = self.browsers.lock().await;
        let slot = if saved {
            &mut slots.saved
        } else {
            &mut slots.throwaway
        };
        if let Some(session) = slot.as_ref()
            && session.is_alive()
        {
            return Ok(session.clone());
        }
        if let Some(dead) = slot.take() {
            dead.close().await;
        }
        let settings = self.browser_settings(saved)?;
        let session = Arc::new(
            BrowserSession::launch(settings, self.guard.clone(), self.limiter.clone()).await?,
        );
        *slot = Some(session.clone());
        Ok(session)
    }

    fn cache_key(&self, target: &Url, opts: &FetchOptions) -> String {
        let material = json!({
            "v": 2,
            "url": target.as_str(),
            "mode": opts.mode.as_str(),
            "selectors": opts.selectors,
            "full_page": opts.full_page,
            "html": opts.include_html,
            "wait_for": opts.wait_for,
            "cookies": !self.cookies.is_empty(),
            "adapters": opts.adapters,
            "limit": opts.limit,
            "languages": opts.languages,
            "comments": opts.comments,
            "login": self.reads_with_login(target.host_str().unwrap_or("")),
        });
        sha256_hex(material.to_string().as_bytes())
    }

    /// Fetch one URL. Never fails: problems are reported in the result's
    /// `status` and `error`.
    pub async fn fetch(&self, url: &str, opts: &FetchOptions) -> FetchResult {
        for s in &opts.selectors {
            if let Err(e) = s.validate() {
                return FetchResult::failure(
                    url,
                    Method::Static,
                    AdapterKind::Generic,
                    Status::Error,
                    e.to_string(),
                );
            }
        }
        let target = match parse_target_url(url) {
            Ok(u) => u,
            Err(e) => {
                return FetchResult::failure(
                    url,
                    Method::Static,
                    AdapterKind::Generic,
                    Status::Error,
                    format!("invalid URL: {e}"),
                );
            }
        };

        let key = self.cache_key(&target, opts);
        if opts.use_cache
            && !opts.refresh
            && let Some(cache) = &self.cache
        {
            match cache.get(&key, now_unix()).await {
                Ok(Some(mut hit)) => {
                    hit.cached = true;
                    return hit;
                }
                Ok(None) => {}
                Err(e) => tracing::warn!("cache read failed: {e}"),
            }
        }

        let mut result = self.fetch_uncached(&target, opts).await;
        result.finalize();

        if result.is_ok()
            && !result.stand_in
            && opts.use_cache
            && let Some(cache) = &self.cache
        {
            let ttl = opts.ttl_secs.unwrap_or(self.config.cache.ttl_secs);
            if ttl > 0
                && let Err(e) = cache
                    .put(&key, opts.mode.as_str(), &result, ttl, now_unix())
                    .await
            {
                tracing::warn!("cache write failed: {e}");
            }
        }
        result
    }

    async fn fetch_uncached(&self, target: &Url, opts: &FetchOptions) -> FetchResult {
        if opts.adapters {
            match adapters::route(target) {
                Route::Reddit => {
                    if let Some(result) = self.fetch_reddit(target, opts).await {
                        return result;
                    }
                }
                Route::Youtube(id) => return self.fetch_youtube(target, &id, opts).await,
                Route::X(post) => return self.fetch_x(target, &post, opts).await,
                Route::Generic => {}
            }
        }
        self.fetch_generic(target, opts).await
    }

    /// The user's own session cookies for `site` (a registrable domain such
    /// as `reddit.com`): from the cookie file and, when the saved browser
    /// profile is logged in to the site, from that profile.
    ///
    /// The cookies stay in memory. They are never written out or logged.
    pub(crate) async fn session_cookies(&self, site: &str) -> Vec<ImportedCookie> {
        let now = now_unix();
        let site = site.to_ascii_lowercase();
        let belongs = |c: &ImportedCookie| {
            !c.is_expired(now) && (c.domain == site || c.domain.ends_with(&format!(".{site}")))
        };
        let mut out: Vec<ImportedCookie> = self
            .cookies
            .iter()
            .filter(|c| belongs(c))
            .cloned()
            .collect();
        if !self.has_saved_session(&site) {
            return out;
        }
        let cached = {
            let cache = self.profile_cookies.lock().await;
            cache
                .get(&site)
                .filter(|(at, _)| at.elapsed() < PROFILE_COOKIE_TTL)
                .map(|(_, cookies)| cookies.clone())
        };
        let from_profile = match cached {
            Some(cookies) => cookies,
            None => {
                let exported = match self.browser(true).await {
                    Ok(session) => session.export_cookies(&site).await,
                    Err(e) => Err(e),
                };
                match exported {
                    Ok(cookies) => {
                        let cookies = Arc::new(cookies);
                        self.profile_cookies
                            .lock()
                            .await
                            .insert(site.clone(), (std::time::Instant::now(), cookies.clone()));
                        cookies
                    }
                    Err(e) => {
                        tracing::warn!("cannot read the saved session for {site}: {e}");
                        Arc::new(Vec::new())
                    }
                }
            }
        };
        for c in from_profile.iter().filter(|c| belongs(c)) {
            // The cookie file is the more explicit choice: it wins.
            let duplicate = out
                .iter()
                .any(|o| o.name == c.name && o.domain == c.domain && o.path == c.path);
            if !duplicate {
                out.push(c.clone());
            }
        }
        out
    }

    /// Forget cached session cookies (after a login, or when they stopped
    /// working).
    pub(crate) async fn forget_session_cookies(&self) {
        self.profile_cookies.lock().await.clear();
    }

    /// Should pages on `host` be read with the saved login from the start?
    ///
    /// Only on sites the user logged in to, and of those only the ones that
    /// show visitors a cut-down page without saying so.
    fn reads_with_login(&self, host: &str) -> bool {
        self.has_saved_session(host)
            && (crate::login::is_member_site(host)
                || self
                    .config
                    .browser
                    .login_first
                    .iter()
                    .any(|s| profile::site_key(s) == profile::site_key(host)))
    }

    /// Why a static result should be retried in the browser, if it should.
    ///
    /// Only two things qualify: a page that needs JavaScript, and a login
    /// wall on a site the user has a saved session for. A site that refuses
    /// the request (`blocked`) is reported as such, never retried in the
    /// browser behind the caller's back.
    fn browser_reason(&self, target: &Url, st: &Analysis) -> Option<String> {
        if let Some(reason) = &st.js_shell {
            return Some(format!(
                "the static HTML looks like a JavaScript shell ({reason})"
            ));
        }
        if st.result.status == Status::LoginRequired {
            // A saved login can only be used by the browser.
            let host = target.host_str().unwrap_or("");
            if self.has_saved_session(host) || !self.cookies.is_empty() {
                return Some("login wall, retrying with the saved browser session".to_string());
            }
        }
        None
    }

    /// The generic fetcher: static, browser, or static with a browser
    /// fallback.
    pub(crate) async fn fetch_generic(&self, target: &Url, opts: &FetchOptions) -> FetchResult {
        match opts.mode {
            Mode::Static => {
                let st = self.fetch_static(target, opts).await;
                let mut result = st.result;
                if let Some(reason) = st.js_shell
                    && result.is_ok()
                {
                    result.warn(format!("js_shell_suspected: {reason}"));
                }
                result
            }
            Mode::Browser => self.fetch_browser(target, opts).await.result,
            Mode::Auto => {
                let mut login_note = None;
                if self.reads_with_login(target.host_str().unwrap_or("")) {
                    let mut br = self.fetch_browser(target, opts).await.result;
                    // Only a refusal or a failure is worth a second try as
                    // a visitor; the other answers would not change.
                    if !matches!(br.status, Status::Blocked | Status::Error | Status::Timeout) {
                        if br.is_ok() && br.viewed_as == ViewedAs::Visitor {
                            br.warn(
                                "saved_login_unused: a login is saved for this site, but the page \
                                 was served as to a visitor; check it with `scrapr check-login`",
                            );
                        }
                        return br;
                    }
                    login_note = Some(format!(
                        "saved_login_failed: {}: {}; this is what a visitor gets",
                        br.status.as_str(),
                        br.error.as_deref().unwrap_or("no details")
                    ));
                }
                let mut st = self.fetch_static(target, opts).await;
                if let Some(note) = login_note {
                    // The browser was just tried: do not go there again.
                    if let Some(reason) = st.js_shell {
                        st.result.warn(format!("js_shell_suspected: {reason}"));
                    }
                    st.result.warn(note);
                    return st.result;
                }
                let Some(why) = self.browser_reason(target, &st) else {
                    return st.result;
                };
                tracing::info!(url = %target, "switching to the browser: {why}");
                let br = self.fetch_browser(target, opts).await.result;
                if br.is_ok() {
                    let mut result = br;
                    result.warn(format!("auto_browser: {why}"));
                    return result;
                }
                let browser_note = format!(
                    "browser_fallback_failed: {}: {}",
                    br.status.as_str(),
                    br.error.as_deref().unwrap_or("no details")
                );
                // The browser reached the site and got a definite answer:
                // that answer is the more accurate one.
                let browser_is_definite = br.http_status.is_some()
                    && matches!(
                        br.status,
                        Status::LoginRequired | Status::Blocked | Status::NotFound
                    );
                if st.result.is_ok() || !browser_is_definite {
                    let mut result = st.result;
                    if let Some(reason) = st.js_shell {
                        result.warn(format!("js_shell_suspected: {reason}"));
                    }
                    result.warn(browser_note);
                    result
                } else {
                    let mut result = br;
                    result.warn(format!("auto_browser: {why}"));
                    result
                }
            }
        }
    }

    /// Render `target` in the browser and analyze what it shows.
    pub(crate) async fn fetch_browser(&self, target: &Url, opts: &FetchOptions) -> Analysis {
        let fail = |status: Status, message: String| Analysis {
            result: FetchResult::failure(
                target.as_str(),
                Method::Browser,
                AdapterKind::Generic,
                status,
                message,
            ),
            js_shell: None,
            facts: None,
        };
        let host = target.host_str().unwrap_or("").to_string();
        let request = PageRequest {
            wait_for: opts.wait_for.clone(),
            ..PageRequest::default()
        };
        let mut attempt = 0;
        let (page, session) = loop {
            attempt += 1;
            let session = match self.browser_for(&host).await {
                Ok(s) => s,
                Err(e) => return fail(Status::Error, e.to_string()),
            };
            match session.fetch_page(target, &request).await {
                Ok(page) => break (page, session),
                Err(BrowserError::Timeout) => {
                    return fail(Status::Timeout, BrowserError::Timeout.to_string());
                }
                // The browser died under us: start a new one, once.
                Err(_) if attempt == 1 && !session.is_alive() => continue,
                Err(e) => return fail(Status::Error, e.to_string()),
            }
        };
        let mut analysis = self.analyze_rendered(target, page, opts).await;
        if self.sends_login(&host) {
            let cookie = self.session_cookie_alive(&session, &host).await;
            self.note_viewer(&mut analysis, cookie);
        }
        analysis
    }

    /// Does a browser fetch from `host` carry a login of the user's?
    fn sends_login(&self, host: &str) -> bool {
        self.has_saved_session(host) || self.has_file_cookies(host)
    }

    /// Does the cookie file hold cookies for the site of `host`?
    fn has_file_cookies(&self, host: &str) -> bool {
        let site = profile::site_key(host);
        self.cookies
            .iter()
            .any(|c| profile::site_key(&c.domain) == site)
    }

    /// Record who a page that was asked for with a login was served to.
    fn note_viewer(&self, analysis: &mut Analysis, session_cookie: Option<bool>) {
        analysis.result.viewed_as = match analysis.result.status {
            Status::Ok | Status::NotFound => viewed_as(analysis.facts.as_ref(), session_cookie),
            // The site asked for a login: it did not take the one it got.
            Status::LoginRequired => ViewedAs::Visitor,
            _ => ViewedAs::Unknown,
        };
    }

    /// Render `target` in a specific browser session and analyze it.
    pub(crate) async fn render(
        &self,
        session: &BrowserSession,
        target: &Url,
        opts: &FetchOptions,
    ) -> Analysis {
        let request = PageRequest {
            wait_for: opts.wait_for.clone(),
            ..PageRequest::default()
        };
        match session.fetch_page(target, &request).await {
            Ok(page) => self.analyze_rendered(target, page, opts).await,
            Err(e) => {
                let status = match e {
                    BrowserError::Timeout => Status::Timeout,
                    _ => Status::Error,
                };
                Analysis {
                    result: FetchResult::failure(
                        target.as_str(),
                        Method::Browser,
                        AdapterKind::Generic,
                        status,
                        e.to_string(),
                    ),
                    js_shell: None,
                    facts: None,
                }
            }
        }
    }

    pub(crate) async fn analyze_rendered(
        &self,
        target: &Url,
        page: crate::browser::RenderedPage,
        opts: &FetchOptions,
    ) -> Analysis {
        if let Some(mime) = &page.unsupported {
            let mut result =
                FetchResult::new(target.as_str(), Method::Browser, AdapterKind::Generic);
            result.final_url = page.final_url.to_string();
            result.http_status = page.http_status;
            result.error = Some(format!(
                "unsupported content type `{mime}` (scrapr reads HTML, JSON, XML and text)"
            ));
            return Analysis {
                result,
                js_shell: None,
                facts: None,
            };
        }
        let body = match (page.html, page.text_body) {
            (Some(html), _) => PageBody::Html(html),
            (None, Some(text)) => PageBody::Bytes {
                bytes: text.into_bytes(),
                content_type: page.mime.as_ref().map(|m| format!("{m}; charset=utf-8")),
            },
            (None, None) => PageBody::Html(String::new()),
        };
        let input = PageInput {
            requested: target.clone(),
            final_url: page.final_url,
            http_status: page.http_status,
            method: Method::Browser,
            body,
            truncated: page.truncated,
            redirects: page.redirects,
        };
        let mut analysis = self
            .analyze(input, self.extract_options(opts), opts.include_html)
            .await;
        for w in page.warnings {
            analysis.result.warn(w);
        }
        analysis
    }

    fn extract_options(&self, opts: &FetchOptions) -> ExtractOptions {
        ExtractOptions {
            full_page: opts.full_page,
            selectors: opts.selectors.clone(),
            ..ExtractOptions::default()
        }
    }

    /// Fetch `target` with plain HTTP and analyze the response.
    pub(crate) async fn fetch_static(&self, target: &Url, opts: &FetchOptions) -> Analysis {
        let resp = match self.http.get(target, &RequestOptions::default()).await {
            Ok(r) => r,
            Err(e) => {
                let mut result =
                    FetchResult::new(target.as_str(), Method::Static, AdapterKind::Generic);
                apply_http_error(&mut result, &e);
                return Analysis {
                    result,
                    js_shell: None,
                    facts: None,
                };
            }
        };
        let attempts = resp.attempts;
        let content_type = resp.header("content-type").map(str::to_string);
        let input = PageInput {
            requested: target.clone(),
            final_url: resp.final_url,
            http_status: Some(resp.status),
            method: Method::Static,
            body: PageBody::Bytes {
                bytes: resp.body,
                content_type,
            },
            truncated: resp.truncated,
            redirects: resp.redirects,
        };
        let mut analysis = self
            .analyze(input, self.extract_options(opts), opts.include_html)
            .await;
        if self.has_file_cookies(target.host_str().unwrap_or("")) {
            self.note_viewer(&mut analysis, None);
        }
        if attempts > 1 {
            analysis
                .result
                .warn(format!("retried: took {attempts} attempts"));
        }
        analysis
    }

    /// Run the CPU-bound page analysis off the async runtime. A panic in a
    /// parser becomes an error result instead of taking the process down.
    pub(crate) async fn analyze(
        &self,
        input: PageInput,
        extract: ExtractOptions,
        include_html: bool,
    ) -> Analysis {
        let requested = input.requested.clone();
        let method = input.method;
        let joined = tokio::task::spawn_blocking(move || {
            analyze_page(input, &extract, include_html, AdapterKind::Generic)
        })
        .await;
        match joined {
            Ok(a) => a,
            Err(e) => Analysis {
                result: FetchResult::failure(
                    requested.as_str(),
                    method,
                    AdapterKind::Generic,
                    Status::Error,
                    format!("failed to process the page: {e}"),
                ),
                js_shell: None,
                facts: None,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_urls_default_to_https() {
        assert_eq!(
            parse_target_url("example.com/a?b=1").unwrap().as_str(),
            "https://example.com/a?b=1"
        );
        assert_eq!(
            parse_target_url("  http://example.com  ").unwrap().as_str(),
            "http://example.com/"
        );
        assert_eq!(
            parse_target_url("HTTPS://Example.COM/Path")
                .unwrap()
                .as_str(),
            "https://example.com/Path"
        );
    }

    #[test]
    fn bad_target_urls_are_rejected() {
        for bad in [
            "",
            "   ",
            "ftp://example.com/",
            "file:///etc/passwd",
            "http://",
            "://x",
        ] {
            assert!(parse_target_url(bad).is_err(), "{bad:?}");
        }
    }
}
