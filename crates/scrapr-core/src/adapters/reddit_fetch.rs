//! Fetching Reddit: the public JSON view first, then the user's own
//! logged-in session.
//!
//! The order is deliberate. Public content is asked for without any
//! account. Only when Reddit refuses that (it now does from many networks),
//! or the content really is private or age-gated, is the saved session
//! used: first its cookies over plain HTTP against old.reddit.com's JSON
//! view, then the browser on the saved profile.
//!
//! Nothing here logs in, solves a challenge, or disguises the client.

use super::reddit::{self, Parsed, Plan, PlanKind, Refusal};
use super::reddit_html;
use crate::browser::{BrowserError, PageRequest};
use crate::cookies::{ImportedCookie, cookie_header};
use crate::engine::{FetchOptions, Mode, Scrapr};
use crate::http::{HttpError, HttpResponse, RequestOptions};
use crate::profile;
use crate::result::{AdapterKind, FetchResult, Method, Status, ViewedAs, now_unix};
use serde_json::Value;
use url::Url;

/// The cookie that only exists while logged in to Reddit.
pub(crate) const REDDIT_SESSION_COOKIE: &str = "reddit_session";

/// Does this cookie set hold a logged-in Reddit session?
pub(crate) fn has_reddit_session(cookies: &[ImportedCookie]) -> bool {
    cookies
        .iter()
        .any(|c| c.name == REDDIT_SESSION_COOKIE && !c.value.is_empty())
}

/// How a failed chain of attempts ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ending {
    /// The last attempt was over plain HTTP.
    Http,
    /// The browser was tried last, after plain HTTP.
    Browser,
    /// Browser mode: only the browser was tried.
    BrowserOnly,
}

fn http_refusal(e: &HttpError) -> Refusal {
    let status = match e {
        HttpError::Timeout => Status::Timeout,
        HttpError::WayClosed => Status::Blocked,
        _ => Status::Error,
    };
    Refusal::new(status, None, e.to_string())
}

fn browser_refusal(e: &BrowserError) -> Refusal {
    let status = match e {
        BrowserError::Timeout => Status::Timeout,
        BrowserError::WayClosed => Status::Blocked,
        _ => Status::Error,
    };
    Refusal::new(status, None, e.to_string())
}

/// The way into Reddit that a request to this server takes, with the user's
/// login or without it, for [`RequestOptions::way_in`].
fn way_in(url: &Url, with_login: bool) -> String {
    let (host, port) = (url.host_str().unwrap_or(""), url.port_or_known_default());
    let who = if with_login { " with a login" } else { "" };
    format!("{host}:{}{who}", port.unwrap_or(0))
}

/// Would trying again with the user's session make sense after this? Not
/// after "not found", a network failure, or a request to slow down.
fn session_could_help(r: &Refusal) -> bool {
    r.login_could_help()
}

impl Scrapr {
    /// The User-Agent for Reddit: descriptive, as Reddit asks.
    fn reddit_user_agent(&self) -> String {
        self.config().reddit.user_agent.clone().unwrap_or_else(|| {
            format!(
                "{}:scrapr:{} (personal research tool)",
                std::env::consts::OS,
                env!("CARGO_PKG_VERSION")
            )
        })
    }

    /// The site (registrable domain) Reddit sessions belong to:
    /// `reddit.com`, unless the config points the adapter elsewhere.
    pub(crate) fn reddit_site(&self) -> String {
        Url::parse(&self.config().reddit.session_base)
            .ok()
            .and_then(|u| u.host_str().map(profile::site_key))
            .unwrap_or_else(|| "reddit.com".to_string())
    }

    /// One GET against Reddit: with exactly the cookies given, or as a
    /// visitor without any when there are none. Cookies loaded for other
    /// purposes are never added.
    pub(crate) async fn reddit_get(
        &self,
        url: &Url,
        cookies: &[ImportedCookie],
    ) -> Result<HttpResponse, Refusal> {
        let mut headers = vec![("accept".to_string(), "application/json".to_string())];
        if let Some(cookie) = cookie_header(cookies, url, now_unix()) {
            headers.push(("cookie".to_string(), cookie));
        }
        let request = RequestOptions {
            headers,
            user_agent: Some(self.reddit_user_agent()),
            anonymous: true,
            // The chain has its own fallbacks: at most one retry, and none
            // in a run, which counts its tries itself.
            retries: Some(self.http().settings().retries.min(1)),
            way_in: Some(way_in(url, !cookies.is_empty())),
            ..RequestOptions::default()
        };
        self.http()
            .get(url, &request)
            .await
            .map_err(|e| http_refusal(&e))
    }

    /// In a run, one request that `base` turns away at the door goes for all
    /// that would be asked like it, those that wait for their turn included.
    /// Says whether this was such a refusal.
    fn note_reddit_refusal(&self, base: &str, refusal: &Refusal, with_login: bool) -> bool {
        let at_the_door = self.is_swarm()
            && refusal.login_could_help()
            && !reddit::is_about_the_content(&refusal.reason);
        if at_the_door && let Ok(base) = Url::parse(base) {
            self.limiter().close_way(&way_in(&base, with_login));
        }
        at_the_door
    }

    /// Ask for the JSON view of `plan` under `base` over plain HTTP.
    async fn reddit_json_via_http(
        &self,
        plan: &Plan,
        base: &str,
        cookies: &[ImportedCookie],
    ) -> Result<Parsed, Refusal> {
        let url = plan
            .json_url(base)
            .ok_or_else(|| Refusal::new(Status::Error, None, "could not build the reddit URL"))?;
        let resp = self.reddit_get(&url, cookies).await?;
        let body = resp.text();
        if (200..300).contains(&resp.status)
            && let Ok(value) = serde_json::from_str::<Value>(&body)
        {
            return reddit::parse(&value).ok_or_else(|| {
                Refusal::new(
                    Status::Error,
                    Some(resp.status),
                    "reddit's JSON was not a thread, listing or wiki page",
                )
            });
        }
        Err(reddit::classify_refusal(
            resp.status,
            &resp.final_url,
            &body,
        ))
    }

    /// Follow a share link (`/r/x/s/token`) to the thread it points at.
    async fn reddit_resolve_share(
        &self,
        plan: &Plan,
        base: &str,
        cookies: &[ImportedCookie],
    ) -> Result<Url, Refusal> {
        let url = Url::parse(&format!("{}{}", base.trim_end_matches('/'), plan.path))
            .map_err(|_| Refusal::new(Status::Error, None, "could not build the reddit URL"))?;
        let resp = self.reddit_get(&url, cookies).await?;
        let landed = resp.final_url.clone();
        // Reddit's redirect has to end on Reddit, at a thread.
        let on_reddit = landed.host_str() == url.host_str()
            || landed.host_str().is_some_and(reddit::is_reddit_host);
        let is_thread = on_reddit
            && reddit::plan_for_landing(&landed, 1, 1).is_some_and(|p| p.kind == PlanKind::Thread);
        if is_thread {
            Ok(landed)
        } else {
            Err(reddit::classify_refusal(resp.status, &landed, &resp.text()))
        }
    }

    /// Read `plan` in the browser: the JSON view, then the page itself.
    async fn reddit_via_browser(&self, plan: &Plan, base: &str) -> Result<Parsed, Refusal> {
        let saved = self.has_saved_session(&self.reddit_site());
        let way = format!("reddit in the browser, saved login: {saved}");
        let request = PageRequest {
            way_in: Some(way.clone()),
            ..PageRequest::default()
        };

        let mut refusal: Option<Refusal> = None;
        if let Some(json_url) = plan.json_url(base) {
            match self.open_page(saved, &json_url, &request).await {
                Ok((page, _)) => {
                    let status = page.http_status.unwrap_or(0);
                    let body = page.text_body.or(page.html).unwrap_or_default();
                    if (200..300).contains(&status)
                        && let Ok(value) = serde_json::from_str::<Value>(&body)
                        && let Some(parsed) = reddit::parse(&value)
                    {
                        return Ok(parsed);
                    }
                    let r = reddit::classify_refusal(status, &page.final_url, &body);
                    if r.status == Status::NotFound || r.is_rate_limit() {
                        return Err(r);
                    }
                    refusal = Some(r);
                }
                Err(e) => refusal = Some(browser_refusal(&e)),
            }
        }

        let page_url = plan
            .page_url(base)
            .ok_or_else(|| Refusal::new(Status::Error, None, "could not build the reddit URL"))?;
        match self.open_page(saved, &page_url, &request).await {
            Ok((page, _)) => {
                let status = page.http_status.unwrap_or(0);
                let html = page.html.unwrap_or_default();
                if (200..300).contains(&status) {
                    let for_parse = html.clone();
                    let parsed =
                        tokio::task::spawn_blocking(move || reddit_html::parse_page(&for_parse))
                            .await
                            .ok()
                            .flatten();
                    if let Some(parsed) = parsed {
                        return Ok(parsed);
                    }
                }
                let r = reddit::classify_refusal(status, &page.final_url, &html);
                if self.is_swarm()
                    && r.login_could_help()
                    && !reddit::is_about_the_content(&r.reason)
                    && !refusal
                        .as_ref()
                        .is_some_and(|told| reddit::is_about_the_content(&told.reason))
                {
                    self.limiter().close_way(&way);
                }
                if r.status == Status::Blocked
                    && !r.is_rate_limit()
                    && let Some(told) =
                        refusal.take_if(|told| reddit::is_about_the_content(&told.reason))
                {
                    return Err(told);
                }
                // "Not the JSON view" makes no sense for a page; say what
                // was actually wrong.
                Err(
                    if r.status == Status::Error && (200..300).contains(&status) {
                        Refusal::new(
                            Status::Error,
                            Some(status),
                            "no posts were found on the reddit page",
                        )
                    } else {
                        r
                    },
                )
            }
            Err(e) => Err(refusal.unwrap_or_else(|| browser_refusal(&e))),
        }
    }

    /// Fetch a Reddit URL through the adapter. `None` when the URL is not
    /// one the adapter handles (it is then fetched like any other page).
    pub(crate) async fn fetch_reddit(
        &self,
        target: &Url,
        opts: &FetchOptions,
    ) -> Option<FetchResult> {
        let cfg = self.config().reddit.clone();
        let mut plan = reddit::plan(target, cfg.comment_limit, cfg.listing_limit)?;
        if let Some(n) = opts.limit {
            plan.set_limit(n);
        }
        let mut result = FetchResult::new(target.as_str(), Method::RedditJson, AdapterKind::Reddit);
        if !opts.selectors.is_empty() {
            result.warn(
                "selectors_ignored: CSS selectors do not apply to reddit's JSON (use no-adapter \
                 mode to fetch the page itself)",
            );
        }
        let public = cfg.public_base.as_str();
        let with_session = cfg.session_base.as_str();
        let site = self.reddit_site();
        let mut notes: Vec<String> = Vec::new();
        let mut refusals: Vec<Refusal> = Vec::new();
        let mut cookies: Option<Vec<ImportedCookie>> = None;

        // A share link has to be followed to its thread first.
        if plan.kind == PlanKind::Share {
            let mut landed = match self.memo.reddit_refusal(self.is_swarm()) {
                Some(memo) if opts.mode != Mode::Browser => Err(memo),
                _ => self.reddit_resolve_share(&plan, public, &[]).await,
            };
            if let Err(r) = &landed
                && r.status == Status::Blocked
            {
                self.note_reddit_refusal(public, r, false);
            }
            if let Err(r) = &landed
                && session_could_help(r)
                && opts.mode != Mode::Browser
            {
                let session = self.session_cookies(&site).await;
                if has_reddit_session(&session) {
                    landed = self
                        .reddit_resolve_share(&plan, with_session, &session)
                        .await;
                    if let Err(r) = &landed {
                        self.note_reddit_refusal(with_session, r, true);
                    }
                    cookies = Some(session);
                }
            }
            match landed {
                Ok(url) => {
                    plan = reddit::plan_for_landing(&url, cfg.comment_limit, cfg.listing_limit)?;
                    if let Some(n) = opts.limit {
                        plan.set_limit(n);
                    }
                }
                Err(r) => {
                    return Some(self.reddit_failure(
                        result,
                        vec![format!("reddit_share_link: {}", r.reason)],
                        vec![r],
                        cookies.is_some(),
                    ));
                }
            }
        }

        // 1. The public JSON view, without any account.
        if opts.mode != Mode::Browser {
            if let Some(memo) = self.memo.reddit_refusal(self.is_swarm()) {
                notes.push(format!(
                    "reddit_public_json: skipped, reddit refused logged-out requests a moment ago \
                     ({})",
                    memo.reason
                ));
                refusals.push(memo);
            } else {
                match self.reddit_json_via_http(&plan, public, &[]).await {
                    Ok(parsed) => {
                        return Some(self.reddit_ok(
                            result,
                            &parsed,
                            &plan,
                            Method::RedditJson,
                            notes,
                        ));
                    }
                    Err(first) => {
                        notes.push(format!("reddit_public_json: {}", first.reason));
                        // old.reddit.com answers logged-out requests on its
                        // own terms (and says when a login is what it wants).
                        let ask_old = first.login_could_help() && public != with_session;
                        // Refused at the door, whatever was asked for (as
                        // opposed to "this community is private").
                        let turned_away = first.status == Status::Blocked;
                        if turned_away {
                            self.note_reddit_refusal(public, &first, false);
                        }
                        refusals.push(first);
                        if ask_old {
                            match self.reddit_json_via_http(&plan, with_session, &[]).await {
                                Ok(parsed) => {
                                    return Some(self.reddit_ok(
                                        result,
                                        &parsed,
                                        &plan,
                                        Method::RedditJson,
                                        notes,
                                    ));
                                }
                                Err(second) => {
                                    notes.push(format!(
                                        "reddit_public_json (old.reddit.com): {}",
                                        second.reason
                                    ));
                                    if turned_away
                                        && second.login_could_help()
                                        && !reddit::is_about_the_content(&second.reason)
                                    {
                                        self.memo.remember_reddit_refusal(&second);
                                        self.note_reddit_refusal(with_session, &second, false);
                                    }
                                    refusals.push(second);
                                }
                            }
                        }
                    }
                }
            }
            // "Not found", network failures and rate limits are final.
            if refusals.iter().any(|r| !session_could_help(r)) {
                return Some(self.reddit_failure(result, notes, refusals, false));
            }

            // 2. The user's own session, over plain HTTP.
            let session = match cookies.take() {
                Some(c) => c,
                None => self.session_cookies(&site).await,
            };
            if has_reddit_session(&session) {
                match self
                    .reddit_json_via_http(&plan, with_session, &session)
                    .await
                {
                    Ok(parsed) => {
                        // Refused as a visitor, answered with the session.
                        result.viewed_as = ViewedAs::LoggedIn;
                        notes.push(
                            "reddit_session: reddit refused the logged-out request, so your saved \
                             reddit session was used"
                                .to_string(),
                        );
                        return Some(self.reddit_ok(
                            result,
                            &parsed,
                            &plan,
                            Method::RedditJson,
                            notes,
                        ));
                    }
                    Err(r) => {
                        notes.push(format!("reddit_session_json: {}", r.reason));
                        // A run does not bring a refused login to the
                        // browser, but leaves the site alone.
                        let last = !session_could_help(&r)
                            || self.note_reddit_refusal(with_session, &r, true);
                        refusals.push(r);
                        if last {
                            return Some(self.reddit_failure(result, notes, refusals, true));
                        }
                    }
                }
                cookies = Some(session);
            }
        }

        // 3. The browser: on the saved profile, or because it was asked for.
        let have_profile = self.has_saved_session(&site);
        let mut ending = Ending::Http;
        if opts.mode == Mode::Browser || (opts.mode == Mode::Auto && have_profile) {
            match self.reddit_via_browser(&plan, with_session).await {
                Ok(parsed) => {
                    if have_profile {
                        result.viewed_as = ViewedAs::Unknown;
                    }
                    return Some(self.reddit_ok(result, &parsed, &plan, Method::Browser, notes));
                }
                // The session was told more over plain HTTP: that the content
                // is private, say. That stays the answer.
                Err(r)
                    if r.status == Status::Blocked
                        && !r.is_rate_limit()
                        && cookies.is_some()
                        && refusals
                            .last()
                            .is_some_and(|told| reddit::is_about_the_content(&told.reason)) =>
                {
                    notes.push(format!("reddit_browser: {}", r.reason));
                }
                Err(r) => {
                    notes.push(format!("reddit_browser: {}", r.reason));
                    refusals.push(r);
                    ending = if opts.mode == Mode::Browser {
                        Ending::BrowserOnly
                    } else {
                        Ending::Browser
                    };
                }
            }
        }

        let had_session = cookies.is_some() || have_profile;
        Some(self.reddit_failure_after(result, notes, refusals, had_session, ending))
    }

    fn reddit_ok(
        &self,
        mut result: FetchResult,
        parsed: &Parsed,
        plan: &Plan,
        method: Method,
        notes: Vec<String>,
    ) -> FetchResult {
        reddit::render(parsed, plan).apply(&mut result);
        result.method = method;
        result.status = Status::Ok;
        result.http_status = Some(200);
        for note in notes {
            result.warn(note);
        }
        result
    }

    fn reddit_failure(
        &self,
        result: FetchResult,
        notes: Vec<String>,
        refusals: Vec<Refusal>,
        had_session: bool,
    ) -> FetchResult {
        self.reddit_failure_after(result, notes, refusals, had_session, Ending::Http)
    }

    /// `ending`: whether the last refusal in `refusals` was the browser's.
    fn reddit_failure_after(
        &self,
        mut result: FetchResult,
        notes: Vec<String>,
        refusals: Vec<Refusal>,
        had_session: bool,
        ending: Ending,
    ) -> FetchResult {
        // The most telling refusal: "not found" is definite and a request
        // to slow down is what stopped the attempts; otherwise what was said
        // last (to the most privileged attempt), preferring a request to log
        // in over a bare refusal.
        let index = refusals
            .iter()
            .position(|r| r.status == Status::NotFound)
            .or_else(|| refusals.iter().position(Refusal::is_rate_limit))
            .or_else(|| {
                if had_session {
                    refusals.len().checked_sub(1)
                } else {
                    refusals
                        .iter()
                        .rposition(|r| r.status == Status::LoginRequired)
                        // What a login would not have changed is what ended it.
                        .or_else(|| refusals.iter().rposition(|r| !r.login_could_help()))
                        .or(if refusals.is_empty() { None } else { Some(0) })
                }
            });
        let chosen = index
            .map(|i| refusals[i].clone())
            .unwrap_or_else(|| Refusal::new(Status::Error, None, "nothing was tried"));
        // Was the refusal being reported the browser's?
        let from_browser = ending != Ending::Http && index.is_some_and(|i| i + 1 == refusals.len());
        if from_browser {
            result.method = Method::Browser;
        }

        let hint = if chosen.is_rate_limit() {
            "; wait a few minutes before asking reddit again"
        } else if !chosen.login_could_help() {
            ""
        } else if from_browser
            && ending == Ending::BrowserOnly
            && had_session
            && chosen.status == Status::Blocked
        {
            // Seen live: reddit turns the headless browser away with a
            // logged-in profile too, while it answers the same session over
            // plain HTTP. Sending the user to `check-login` would mislead.
            "; reddit turned the headless browser away, which says nothing about your login: \
             outside browser mode scrapr sends the saved session over plain HTTP instead"
        } else if had_session {
            "; the saved reddit session did not get through, check it with `scrapr check-login \
             reddit`"
        } else {
            "; log in once with `scrapr login reddit` (or pass a cookie file) and try again"
        };
        result.status = chosen.status;
        result.http_status = chosen.http_status;
        result.error = Some(format!("{}{hint}", chosen.reason));
        for n in notes {
            result.warn(n);
        }
        result
    }
}
