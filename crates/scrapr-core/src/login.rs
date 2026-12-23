//! Logging in to sites, by hand.
//!
//! `scrapr login <site>` opens an ordinary, visible Chrome window on a
//! profile directory that scrapr owns. The user logs in themselves, two
//! factor prompts included, and closes the window; Chrome keeps the session
//! in that profile and later browser fetches reuse it.
//!
//! scrapr never asks for, types, reads or stores a password or a one-time
//! code. The login window is not even driven over the DevTools protocol, so
//! scrapr has no way to observe what is typed into it.

use crate::adapters::has_reddit_session;
use crate::browser::{BrowserError, BrowserSession, PageRequest};
use crate::config::find_chrome;
use crate::engine::{FetchOptions, Scrapr, parse_target_url};
use crate::error::{Result, ScraprError};
use crate::procguard;
use crate::profile::{self, ProfileLock};
use crate::result::{Status, now_unix};
use serde::Serialize;
use serde_json::Value;
use std::path::PathBuf;
use std::time::Duration;
use url::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LoginState {
    LoggedIn,
    LoggedOut,
    /// The site could not be asked (blocked, offline, browser missing...).
    Unknown,
}

impl LoginState {
    pub fn as_str(self) -> &'static str {
        match self {
            LoginState::LoggedIn => "logged_in",
            LoginState::LoggedOut => "logged_out",
            LoginState::Unknown => "unknown",
        }
    }

    /// CLI exit code: 0 logged in, 5 not logged in, 1 could not tell.
    pub fn exit_code(self) -> i32 {
        match self {
            LoginState::LoggedIn => 0,
            LoginState::LoggedOut => Status::LoginRequired.exit_code(),
            LoginState::Unknown => 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Probe {
    /// Reddit's own "who am I" endpoint.
    Reddit,
    /// X sends logged-out visitors of /home to its login flow.
    X,
    /// No reliable probe: go by the session cookies alone.
    CookiesOnly,
    /// Load a page and see whether it shows a login wall.
    Page(Url),
    /// Load a page only members can open. Unlike `Page`, being sent
    /// anywhere else counts as logged out: some sites (TikTok, Pinterest)
    /// quietly show visitors their home page instead of a login form.
    Members(Url),
}

/// Sites scrapr knows by name, next to the ones with an adapter: name,
/// login page, a page only members can open, the sites the login covers,
/// and session cookie names where they are well known.
///
/// Every members page here was opened logged out in headless Chrome on
/// 2026-12-20 and gave a clear answer. Sites that refuse headless Chrome
/// outright (Quora, Medium, Glassdoor) are left out on purpose: a saved
/// login would not help there.
type MemberSite = (
    &'static str,
    &'static str,
    &'static str,
    &'static [&'static str],
    &'static [&'static str],
);
const MEMBER_SITES: &[MemberSite] = &[
    (
        "instagram",
        "https://www.instagram.com/accounts/login/",
        "https://www.instagram.com/accounts/edit/",
        &["instagram.com"],
        &["sessionid"],
    ),
    (
        "facebook",
        "https://www.facebook.com/login/",
        "https://www.facebook.com/settings",
        &["facebook.com"],
        &["c_user"],
    ),
    (
        "threads",
        "https://www.threads.com/login",
        "https://www.threads.com/settings/account",
        &["threads.com", "threads.net"],
        &["sessionid"],
    ),
    (
        "linkedin",
        "https://www.linkedin.com/login",
        "https://www.linkedin.com/feed/",
        &["linkedin.com"],
        &["li_at"],
    ),
    (
        "tiktok",
        "https://www.tiktok.com/login",
        "https://www.tiktok.com/setting",
        &["tiktok.com"],
        &["sessionid"],
    ),
    (
        "pinterest",
        "https://www.pinterest.com/login/",
        "https://www.pinterest.com/settings/",
        &["pinterest.com"],
        &[],
    ),
    (
        "github",
        "https://github.com/login",
        "https://github.com/settings/profile",
        &["github.com"],
        &["user_session"],
    ),
    (
        "stackoverflow",
        "https://stackoverflow.com/users/login",
        "https://stackoverflow.com/users/preferences/current",
        &["stackoverflow.com"],
        &[],
    ),
    (
        "substack",
        "https://substack.com/sign-in",
        "https://substack.com/settings",
        &["substack.com"],
        &[],
    ),
    (
        "nytimes",
        "https://myaccount.nytimes.com/auth/login",
        "https://myaccount.nytimes.com/seg/",
        &["nytimes.com"],
        &[],
    ),
    (
        "discord",
        "https://discord.com/login",
        "https://discord.com/channels/@me",
        &["discord.com"],
        &[],
    ),
    (
        "twitch",
        "https://www.twitch.tv/login",
        "https://www.twitch.tv/settings/profile",
        &["twitch.tv"],
        &[],
    ),
    (
        "patreon",
        "https://www.patreon.com/login",
        "https://www.patreon.com/settings",
        &["patreon.com"],
        &[],
    ),
];

/// The names `scrapr login` accepts, in the order they are documented.
pub fn known_site_names() -> Vec<&'static str> {
    let mut names = vec!["reddit", "x", "youtube", "amazon"];
    names.extend(MEMBER_SITES.iter().map(|s| s.0));
    names
}

/// Amazon keeps one login per country, so `amazon.ca` is not `amazon`.
fn amazon_site(host: &str) -> Option<Site> {
    let domain = if host == "amazon" { "amazon.com" } else { host };
    let domain = domain.strip_prefix("www.").unwrap_or(domain);
    let country = domain.strip_prefix("amazon.")?;
    if !matches!(
        country,
        "com" | "ca" | "co.uk" | "de" | "fr" | "it" | "es" | "nl" | "com.au" | "in" | "co.jp"
    ) {
        return None;
    }
    // Amazon has no login address that works on its own: opening the
    // orders page logged out leads to it.
    let orders = format!("https://www.amazon.{country}/gp/css/order-history");
    let probe = Probe::Members(Url::parse(&orders).ok()?);
    let key = if country == "com" { "amazon" } else { domain };
    Some(known(key, &orders, &[domain], &[], probe))
}

/// A site scrapr knows by name but has no adapter for.
fn member_site(input: &str) -> Option<Site> {
    if let Some(amazon) = amazon_site(input) {
        return Some(amazon);
    }
    let bare = input.strip_prefix("www.").unwrap_or(input);
    let &(key, login, members, domains, cookies) = MEMBER_SITES
        .iter()
        .find(|(key, _, _, domains, _)| *key == bare || domains.contains(&bare))?;
    let probe = Probe::Members(Url::parse(members).expect("built-in URL is valid"));
    Some(known(key, login, domains, cookies, probe))
}

/// Is `host` on a site whose visitors get so much less than its members
/// that a saved login should be used from the start?
pub(crate) fn is_member_site(host: &str) -> bool {
    member_site(&profile::site_key(host)).is_some()
}

/// The session cookie names scrapr knows for the site `domain`.
pub(crate) fn session_cookie_names(domain: &str) -> Vec<String> {
    resolve_site(domain)
        .map(|s| s.session_cookies)
        .unwrap_or_default()
}

/// What opening a members-only page says about the session.
fn members_verdict(asked: &Url, final_url: &Url, status: Status) -> LoginState {
    let path = |u: &Url| u.path().trim_end_matches('/').to_ascii_lowercase();
    match status {
        Status::LoginRequired => LoginState::LoggedOut,
        Status::Ok if path(final_url).starts_with(&path(asked)) => LoginState::LoggedIn,
        Status::Ok => LoginState::LoggedOut,
        _ => LoginState::Unknown,
    }
}

/// A site that can be logged in to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Site {
    /// Short name (`reddit`) or the host for sites scrapr has no entry for.
    pub key: String,
    pub login_url: Url,
    /// Sites (registrable domains) the login covers.
    pub domains: Vec<String>,
    /// Cookie names that only exist while logged in.
    pub session_cookies: Vec<String>,
    probe: Probe,
}

fn known(key: &str, login_url: &str, domains: &[&str], cookies: &[&str], probe: Probe) -> Site {
    Site {
        key: key.to_string(),
        login_url: Url::parse(login_url).expect("built-in URL is valid"),
        domains: domains.iter().map(|d| d.to_string()).collect(),
        session_cookies: cookies.iter().map(|c| c.to_string()).collect(),
        probe,
    }
}

/// Turn a site's name (see [`known_site_names`]), a domain or a URL into a
/// [`Site`].
pub fn resolve_site(input: &str) -> Result<Site> {
    let trimmed = input.trim();
    let lowered = trimmed.to_ascii_lowercase();
    let alias = match lowered.as_str() {
        "reddit" | "reddit.com" | "www.reddit.com" | "old.reddit.com" => Some("reddit"),
        "x" | "twitter" | "x.com" | "twitter.com" => Some("x"),
        "youtube" | "google" | "youtube.com" | "www.youtube.com" | "google.com" => Some("youtube"),
        _ => None,
    };
    match alias {
        Some("reddit") => Ok(known(
            "reddit",
            "https://www.reddit.com/login/",
            &["reddit.com"],
            &["reddit_session"],
            Probe::Reddit,
        )),
        Some("x") => Ok(known(
            "x",
            "https://x.com/i/flow/login",
            &["x.com", "twitter.com"],
            &["auth_token"],
            Probe::X,
        )),
        Some(_) => Ok(known(
            "youtube",
            "https://accounts.google.com/ServiceLogin?service=youtube&continue=https%3A%2F%2Fwww.youtube.com%2F",
            &["youtube.com", "google.com"],
            &["SID", "__Secure-1PSID", "__Secure-3PSID", "LOGIN_INFO"],
            Probe::CookiesOnly,
        )),
        None => {
            if let Some(site) = member_site(&lowered) {
                return Ok(site);
            }
            let url = parse_target_url(trimmed)
                .map_err(|e| ScraprError::InvalidUrl(trimmed.to_string(), e))?;
            let host = url.host_str().unwrap_or("").to_string();
            Ok(Site {
                key: host.clone(),
                domains: vec![profile::site_key(&host)],
                session_cookies: Vec::new(),
                probe: Probe::Page(url.clone()),
                login_url: url,
            })
        }
    }
}

/// What `check-login` found out.
#[derive(Debug, Clone, Serialize)]
pub struct LoginCheck {
    pub site: String,
    pub profile: String,
    pub profile_dir: PathBuf,
    pub profile_exists: bool,
    pub state: LoginState,
    /// The account name the site reported, when it reports one.
    pub account: Option<String>,
    /// Names of the session cookies found. Never their values.
    pub session_cookies: Vec<String>,
    /// How the verdict was reached, in a sentence.
    pub detail: String,
}

/// What reddit's `/api/me.json` said: the account name when logged in,
/// `Some(None)` for a logged-out visitor, `None` when it gave no answer
/// (refused, challenged, offline).
fn reddit_identity(http_status: u16, final_url: &Url, body: &str) -> Option<Option<String>> {
    // Sent to the login page: the session is not (or no longer) valid.
    if final_url.path().to_ascii_lowercase().starts_with("/login") {
        return Some(None);
    }
    if !(200..300).contains(&http_status) {
        return None;
    }
    let value: Value = serde_json::from_str(body).ok()?;
    if !value.is_object() {
        return None;
    }
    Some(
        value
            .pointer("/data/name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_string),
    )
}

/// What opening x.com's home timeline says about the session: the state,
/// and how it was arrived at.
///
/// A refusal (x.com answers some automated browsers with a bare HTTP 403)
/// shows nothing either way, so with a session cookie saved the answer is
/// "could not tell", never "logged in".
fn x_verdict(
    http_status: Option<u16>,
    final_url: &Url,
    has_cookie: bool,
    headless: bool,
) -> (LoginState, String) {
    let cookie_note = if has_cookie {
        "a session cookie is saved"
    } else {
        "no session cookie is saved"
    };
    if let Some(code) = http_status.filter(|code| *code >= 400) {
        let browser = if headless {
            "the headless browser"
        } else {
            "the browser"
        };
        return if has_cookie {
            (
                LoginState::Unknown,
                format!(
                    "x.com refused {browser} (HTTP {code}), so the session could not be \
                     confirmed ({cookie_note})"
                ),
            )
        } else {
            (
                LoginState::LoggedOut,
                format!("{cookie_note} (and x.com refused {browser} with HTTP {code})"),
            )
        };
    }
    let path = final_url.path().to_ascii_lowercase();
    if crate::adapters::x::is_login_address(final_url) || path.contains("/flow/") {
        (
            LoginState::LoggedOut,
            format!("x.com sent the browser to its login page ({cookie_note})"),
        )
    } else if !has_cookie {
        (
            LoginState::LoggedOut,
            format!("{cookie_note} (x.com showed {})", final_url.path()),
        )
    } else if path.starts_with("/home") {
        (
            LoginState::LoggedIn,
            "x.com opened the home timeline".to_string(),
        )
    } else {
        (
            LoginState::Unknown,
            format!(
                "x.com showed an unexpected page ({}) ({cookie_note})",
                final_url.path()
            ),
        )
    }
}

/// Ask the login window to close the way a user would, so Chrome can write
/// its cookies to disk. Only ever aimed at the process scrapr started.
async fn request_close(pid: u32) {
    let mut cmd = if cfg!(windows) {
        let mut c = tokio::process::Command::new("taskkill");
        c.args(["/PID", &pid.to_string()]);
        c
    } else {
        let mut c = tokio::process::Command::new("kill");
        c.args(["-TERM", &pid.to_string()]);
        c
    };
    let _ = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await;
}

impl Scrapr {
    /// Open a visible Chrome window on the saved profile so the user can
    /// log in to `site` by hand, and wait until they close it.
    ///
    /// With `timeout`, the window is closed after that long (used to check
    /// that the flow works without anyone at the keyboard). Returns the
    /// profile directory that was used.
    pub async fn open_login_window(
        &self,
        site: &Site,
        timeout: Option<Duration>,
    ) -> std::result::Result<PathBuf, BrowserError> {
        let config = self.config();
        let name = config.browser.profile.clone();
        // The same rule as for fetching: no private addresses unless allowed.
        self.guard()
            .check_url(&site.login_url)
            .await
            .map_err(BrowserError::Blocked)?;
        let chrome = find_chrome(&config.browser).ok_or(BrowserError::ChromeNotFound)?;
        let launch_err = |e: ScraprError| BrowserError::Launch(e.to_string());
        let dir = self.paths().profile_dir(&name).map_err(launch_err)?;
        let lock_path = self.paths().profile_lock(&name).map_err(launch_err)?;
        let sites_path = self.paths().profile_sites(&name).map_err(launch_err)?;

        // Our own automated browser must not hold the profile.
        self.close_browsers().await;
        let lock_timeout = Duration::from_secs(config.browser.lock_timeout_secs);
        let _lock = match ProfileLock::acquire(&lock_path, lock_timeout).await {
            Ok(Some(lock)) => lock,
            Ok(None) => return Err(BrowserError::ProfileBusy),
            Err(e) => {
                return Err(BrowserError::Launch(format!(
                    "cannot lock the browser profile: {e}"
                )));
            }
        };
        std::fs::create_dir_all(&dir).map_err(|e| {
            BrowserError::Launch(format!("cannot create the profile directory: {e}"))
        })?;
        if profile::chrome_is_using(&dir) {
            return Err(BrowserError::ProfileBusy);
        }
        // From now on this profile is the one to use for the site.
        profile::add_sites(&sites_path, &site.domains).map_err(|e| {
            BrowserError::Launch(format!("cannot record the site for the profile: {e}"))
        })?;

        // A plain Chrome: no remote debugging, no automation flags. The two
        // key-store flags only keep cookie storage identical to what the
        // automated browser expects on Linux and macOS.
        let mut child = tokio::process::Command::new(&chrome)
            .arg(format!("--user-data-dir={}", dir.display()))
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-background-mode")
            .arg("--password-store=basic")
            .arg("--use-mock-keychain")
            .arg("--new-window")
            .arg(site.login_url.as_str())
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| BrowserError::Launch(format!("Chrome could not be started: {e}")))?;
        procguard::tie_child(&child);

        let exited = match timeout {
            Some(limit) => tokio::time::timeout(limit, child.wait()).await.is_ok(),
            None => {
                let _ = child.wait().await;
                true
            }
        };
        if !exited {
            if let Some(pid) = child.id() {
                request_close(pid).await;
            }
            if tokio::time::timeout(Duration::from_secs(10), child.wait())
                .await
                .is_err()
            {
                let _ = child.kill().await;
            }
        }
        // Chrome may hand the window over to another of its processes; the
        // profile is free only when that one is gone too.
        let patience = match timeout {
            Some(_) => Duration::from_secs(20),
            None => Duration::from_secs(24 * 3600),
        };
        if !profile::wait_until_free(&dir, patience).await {
            return Err(BrowserError::ProfileBusy);
        }
        // Whatever was read from the profile before may be out of date now.
        self.forget_session_cookies().await;
        Ok(dir)
    }

    /// Is the site's session cookie in this browser? `None` when scrapr
    /// does not know what that cookie is called.
    pub(crate) async fn session_cookie_alive(
        &self,
        session: &BrowserSession,
        host: &str,
    ) -> Option<bool> {
        let domain = profile::site_key(host);
        let names = session_cookie_names(&domain);
        if names.is_empty() {
            return None;
        }
        let now = now_unix();
        let cookies = session.cookie_summaries(&domain).await.ok()?;
        Some(
            cookies
                .iter()
                .any(|c| c.expires.is_none_or(|e| e > now) && names.contains(&c.name)),
        )
    }

    /// Is the saved profile logged in to `site`?
    pub async fn check_login(&self, site: &Site) -> LoginCheck {
        let name = self.config().browser.profile.clone();
        let dir = self
            .paths()
            .profile_dir(&name)
            .unwrap_or_else(|_| self.paths().profiles_dir().join(&name));
        let mut check = LoginCheck {
            site: site.key.clone(),
            profile: name,
            profile_exists: dir.is_dir(),
            profile_dir: dir,
            state: LoginState::Unknown,
            account: None,
            session_cookies: Vec::new(),
            detail: String::new(),
        };
        if !check.profile_exists {
            check.state = LoginState::LoggedOut;
            check.detail = format!(
                "no saved profile yet; run `scrapr login {}` and log in",
                site.key
            );
            return check;
        }
        let session = match self.browser(true).await {
            Ok(s) => s,
            Err(e) => {
                check.detail = e.to_string();
                return check;
            }
        };

        let now = now_unix();
        let domains = match site.probe {
            // Where the adapters look for the session too.
            Probe::Reddit => vec![self.reddit_site()],
            Probe::X => vec![self.x_site()],
            _ => site.domains.clone(),
        };
        for domain in &domains {
            if let Ok(cookies) = session.cookie_summaries(domain).await {
                for c in cookies {
                    let live = c.expires.is_none_or(|e| e > now);
                    if live && site.session_cookies.contains(&c.name) {
                        check.session_cookies.push(c.name);
                    }
                }
            }
        }
        check.session_cookies.sort();
        check.session_cookies.dedup();
        let has_cookie = !check.session_cookies.is_empty();
        let cookie_note = if has_cookie {
            "a session cookie is saved"
        } else {
            "no session cookie is saved"
        };

        match &site.probe {
            Probe::CookiesOnly => {
                if has_cookie {
                    check.state = LoginState::LoggedIn;
                    check.detail =
                        "session cookies are saved (not verified against the site)".into();
                } else {
                    check.state = LoginState::LoggedOut;
                    check.detail = "no session cookies are saved".into();
                }
            }
            Probe::Reddit => {
                let base = self.config().reddit.session_base.trim_end_matches('/');
                let Ok(url) = Url::parse(&format!("{base}/api/me.json")) else {
                    check.detail = "reddit.session_base is not a valid URL".into();
                    return check;
                };
                // Ask over plain HTTP with the profile's session cookies
                // first: reddit turns many automated browsers away at the
                // door, whoever is logged in.
                let mut identity: Option<Option<String>> = None;
                let mut asked_how = "over HTTP with the saved session cookies";
                let mut trouble: Vec<String> = Vec::new();
                let exported = session
                    .export_cookies(&self.reddit_site())
                    .await
                    .unwrap_or_default();
                if has_reddit_session(&exported) {
                    match self.reddit_get(&url, &exported).await {
                        Ok(resp) => {
                            identity = reddit_identity(resp.status, &resp.final_url, &resp.text());
                            if identity.is_none() {
                                trouble.push(format!("HTTP {} over plain HTTP", resp.status));
                            }
                        }
                        Err(refusal) => trouble.push(refusal.reason),
                    }
                }
                if identity.is_none() {
                    asked_how = "in the browser";
                    match session.fetch_page(&url, &PageRequest::default()).await {
                        Ok(page) => {
                            let status = page.http_status.unwrap_or(0);
                            let body = page.text_body.or(page.html).unwrap_or_default();
                            identity = reddit_identity(status, &page.final_url, &body);
                            if identity.is_none() {
                                trouble.push(format!("HTTP {status} in the browser"));
                            }
                        }
                        Err(e) => trouble.push(e.to_string()),
                    }
                }
                match identity {
                    Some(Some(user)) => {
                        check.state = LoginState::LoggedIn;
                        check.account = Some(format!("u/{user}"));
                        check.detail = format!("reddit confirmed the session ({asked_how})");
                    }
                    Some(None) => {
                        check.state = LoginState::LoggedOut;
                        check.detail =
                            format!("reddit answered as a logged-out visitor ({cookie_note})");
                    }
                    None => {
                        check.detail = format!(
                            "reddit did not answer the session check ({}); it may be refusing \
                             automated requests from this network ({cookie_note})",
                            trouble.join("; ")
                        );
                    }
                }
            }
            Probe::X => {
                let Some(url) = self.x_home_url() else {
                    check.detail = "x.base_url is not a valid URL".into();
                    return check;
                };
                match session.fetch_page(&url, &PageRequest::default()).await {
                    Ok(page) => {
                        let (state, detail) = x_verdict(
                            page.http_status,
                            &page.final_url,
                            has_cookie,
                            self.config().browser.headless,
                        );
                        check.state = state;
                        check.detail = detail;
                    }
                    Err(e) => check.detail = format!("{e} ({cookie_note})"),
                }
            }
            Probe::Members(url) => {
                let result = self
                    .render(&session, url, &FetchOptions::default())
                    .await
                    .result;
                let landed = Url::parse(&result.final_url).unwrap_or_else(|_| url.clone());
                check.state = members_verdict(url, &landed, result.status);
                check.detail = match check.state {
                    LoginState::LoggedIn => format!("{url} opened"),
                    LoginState::LoggedOut => {
                        format!("{url} is for members only and led to {}", landed.path())
                    }
                    LoginState::Unknown => format!(
                        "{url} could not be checked ({}: {})",
                        result.status.as_str(),
                        result.error.as_deref().unwrap_or("no details")
                    ),
                };
            }
            Probe::Page(url) => {
                let analysis = self.render(&session, url, &FetchOptions::default()).await;
                match analysis.result.status {
                    Status::Ok => {
                        check.state = LoginState::LoggedIn;
                        check.detail = format!("{url} loads without a login wall");
                    }
                    Status::LoginRequired => {
                        check.state = LoginState::LoggedOut;
                        check.detail = format!(
                            "{url} shows a login wall: {}",
                            analysis.result.error.as_deref().unwrap_or("no details")
                        );
                    }
                    other => {
                        check.detail = format!(
                            "{url} could not be checked ({}: {})",
                            other.as_str(),
                            analysis.result.error.as_deref().unwrap_or("no details")
                        );
                    }
                }
            }
        }
        check
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_sites_resolve_by_name_or_domain() {
        for input in [
            "reddit",
            "Reddit",
            "reddit.com",
            "old.reddit.com",
            " reddit ",
        ] {
            let s = resolve_site(input).unwrap();
            assert_eq!(s.key, "reddit", "{input}");
            assert_eq!(s.login_url.as_str(), "https://www.reddit.com/login/");
            assert_eq!(s.domains, ["reddit.com"]);
            assert_eq!(s.session_cookies, ["reddit_session"]);
        }
        for input in ["x", "twitter", "x.com", "twitter.com"] {
            let s = resolve_site(input).unwrap();
            assert_eq!(s.key, "x", "{input}");
            assert_eq!(s.domains, ["x.com", "twitter.com"]);
        }
        for input in ["youtube", "google", "youtube.com"] {
            let s = resolve_site(input).unwrap();
            assert_eq!(s.key, "youtube", "{input}");
            assert!(s.login_url.host_str().unwrap().ends_with("google.com"));
            assert!(s.domains.contains(&"youtube.com".to_string()));
        }
    }

    #[test]
    fn other_sites_resolve_from_a_url_or_domain() {
        let s = resolve_site("https://forum.example.org/login?next=/").unwrap();
        assert_eq!(s.key, "forum.example.org");
        assert_eq!(
            s.login_url.as_str(),
            "https://forum.example.org/login?next=/"
        );
        assert_eq!(s.domains, ["example.org"]);
        assert!(s.session_cookies.is_empty());

        let s = resolve_site("news.example.com").unwrap();
        assert_eq!(s.login_url.as_str(), "https://news.example.com/");
        assert_eq!(s.domains, ["example.com"]);

        let s = resolve_site("http://127.0.0.1:8080/login").unwrap();
        assert_eq!(s.domains, ["127.0.0.1"]);

        assert!(resolve_site("").is_err());
        assert!(resolve_site("ftp://example.com/").is_err());
    }

    #[test]
    fn member_sites_resolve_by_name_or_domain() {
        for name in known_site_names() {
            assert_eq!(resolve_site(name).unwrap().key, name);
        }
        for input in ["linkedin", "LinkedIn.com", "www.linkedin.com"] {
            let s = resolve_site(input).unwrap();
            assert_eq!(s.key, "linkedin", "{input}");
            assert_eq!(s.domains, ["linkedin.com"]);
            assert_eq!(s.session_cookies, ["li_at"]);
        }
        let ca = resolve_site("amazon.ca").unwrap();
        assert_eq!(
            (ca.key.as_str(), &ca.domains[..]),
            ("amazon.ca", &["amazon.ca".to_string()][..])
        );
        assert_eq!(ca.login_url.host_str(), Some("www.amazon.ca"));
        assert_eq!(resolve_site("amazon").unwrap().domains, ["amazon.com"]);
        // An address on a known site is still taken as given.
        let url = "https://github.com/login?return_to=/x";
        assert_eq!(resolve_site(url).unwrap().login_url.as_str(), url);

        assert!(is_member_site("www.instagram.com"));
        assert!(is_member_site("www.amazon.ca"));
        assert!(!is_member_site("www.reddit.com"));
        assert!(!is_member_site("amazon.example.com"));
        assert!(!is_member_site("notgithub.com"));
    }

    #[test]
    fn a_members_page_that_leads_elsewhere_is_not_a_login() {
        let u = |s: &str| Url::parse(s).unwrap();
        let asked = u("https://www.tiktok.com/setting");
        let verdict = |to: &str, status| members_verdict(&asked, &u(to), status);
        let same = "https://www.tiktok.com/setting?lang=en";
        let home = "https://www.tiktok.com/foryou?lang=en";
        assert_eq!(verdict(same, Status::Ok), LoginState::LoggedIn);
        assert_eq!(verdict(home, Status::Ok), LoginState::LoggedOut);
        assert_eq!(verdict(same, Status::LoginRequired), LoginState::LoggedOut);
        // A refusal says nothing about the session.
        assert_eq!(verdict(same, Status::Blocked), LoginState::Unknown);
        assert_eq!(verdict(same, Status::Timeout), LoginState::Unknown);
    }

    #[test]
    fn reddit_identity_is_read_from_its_answer() {
        let me = Url::parse("https://old.reddit.com/api/me.json").unwrap();
        let login = Url::parse("https://www.reddit.com/login/?dest=x").unwrap();
        let logged_in = r#"{"kind": "t2", "data": {"name": "someone", "id": "abc"}}"#;
        assert_eq!(
            reddit_identity(200, &me, logged_in),
            Some(Some("someone".to_string()))
        );
        // A logged-out visitor gets an empty object, or the login page.
        assert_eq!(reddit_identity(200, &me, "{}"), Some(None));
        assert_eq!(
            reddit_identity(200, &login, "<html>Welcome</html>"),
            Some(None)
        );
        // A refusal says nothing about the session.
        assert_eq!(
            reddit_identity(403, &me, "blocked by network security"),
            None
        );
        assert_eq!(reddit_identity(200, &me, "<html>challenge</html>"), None);
        assert_eq!(reddit_identity(429, &me, "{}"), None);
        assert_eq!(reddit_identity(200, &me, "[]"), None);
    }

    #[test]
    fn the_x_session_check_never_takes_a_refusal_for_a_login() {
        let home = Url::parse("https://x.com/home").unwrap();
        let login = Url::parse("https://x.com/i/flow/login?redirect_after_login=%2Fhome").unwrap();
        let onboarding = Url::parse("https://x.com/i/jf/onboarding/web?mode=login").unwrap();
        let elsewhere = Url::parse("https://x.com/explore").unwrap();

        // The home timeline opened, and the session cookie is there.
        let (state, detail) = x_verdict(Some(200), &home, true, true);
        assert_eq!(state, LoginState::LoggedIn, "{detail}");

        // Refused at the door: the cookie is all that is known.
        let (state, detail) = x_verdict(Some(403), &home, true, true);
        assert_eq!(state, LoginState::Unknown, "{detail}");
        assert!(
            detail.contains("refused the headless browser (HTTP 403)"),
            "{detail}"
        );
        let (state, detail) = x_verdict(Some(403), &home, true, false);
        assert_eq!(state, LoginState::Unknown, "{detail}");
        assert!(
            detail.contains("refused the browser (HTTP 403)"),
            "{detail}"
        );
        let (state, detail) = x_verdict(Some(403), &home, false, true);
        assert_eq!(state, LoginState::LoggedOut, "{detail}");
        assert!(detail.contains("no session cookie is saved"), "{detail}");

        // Sent to a login page, old address or new.
        for url in [&login, &onboarding] {
            for has_cookie in [true, false] {
                let (state, detail) = x_verdict(Some(200), url, has_cookie, true);
                assert_eq!(state, LoginState::LoggedOut, "{url} {has_cookie}: {detail}");
            }
        }
        // No cookie, no session, whatever the page.
        let (state, _) = x_verdict(Some(200), &home, false, true);
        assert_eq!(state, LoginState::LoggedOut);
        // A cookie, but some other page: not enough to say.
        let (state, detail) = x_verdict(Some(200), &elsewhere, true, true);
        assert_eq!(state, LoginState::Unknown, "{detail}");
        let (state, _) = x_verdict(None, &home, true, true);
        assert_eq!(state, LoginState::LoggedIn);
    }

    #[test]
    fn login_states_map_to_exit_codes() {
        assert_eq!(LoginState::LoggedIn.exit_code(), 0);
        assert_eq!(LoginState::LoggedOut.exit_code(), 5);
        assert_eq!(LoginState::Unknown.exit_code(), 1);
        assert_eq!(LoginState::LoggedIn.as_str(), "logged_in");
    }
}
