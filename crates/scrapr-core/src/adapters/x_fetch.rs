//! Fetching a post from X.
//!
//! Two ways, tried in this order:
//!
//! 1. The post's page in the browser. With a login, the post and its
//!    replies are read from the answers x.com gives the page itself while
//!    it is scrolled down (scrapr sends no such requests of its own);
//!    without one, or when those answers are not understood, the post and
//!    the replies shown under it are read from the page. The browser runs on
//!    the saved profile when the user has logged in to x.com with
//!    `scrapr login x`, and on a throwaway profile (carrying the cookies of
//!    a cookie file, if one was given) otherwise.
//! 2. X's public embed service (oEmbed), over plain HTTP and without any
//!    session: the post's text, author and date and nothing else. Asked
//!    when the page could not be read.
//!
//! `--browser` means the page and nothing else; `--static` means the embed
//! service and nothing else. With `use_embed = false` in the config the
//! page is all there is.
//!
//! Nothing here logs in, and nothing disguises the browser. When x.com
//! turns it away, the result says so.

use super::XRefusal;
use super::x::{self, PostRef};
use super::x_replies;
use crate::browser::{BrowserError, Capture, PageRequest};
use crate::engine::{FetchOptions, Mode, Scrapr, apply_http_error, refusal_text};
use crate::http::{HttpError, RequestOptions, is_passing_status};
use crate::profile;
use crate::result::{AdapterKind, FetchResult, Method, Status, ViewedAs, now_unix};
use std::time::Duration;
use url::Url;

/// The ways into x.com, for [`PageRequest::way_in`].
pub(crate) const X_VISITORS: &str = "x.com";
const X_MEMBERS: &str = "x.com with a login";

/// The cookie x.com sets for a logged-in account.
const X_SESSION_COOKIE: &str = "auth_token";

/// How long to wait for a post, a login form or an error message to show
/// up on the page before reading whatever is there.
const X_WAIT: Duration = Duration::from_secs(12);

/// Replies to go for when the caller does not say.
const X_REPLIES: usize = 40;
/// How long to go on scrolling for more replies.
const X_REPLIES_TIME: Duration = Duration::from_secs(45);

/// `replies_error` when the post's page was not read.
const PAGE_UNREAD: &str = "page_unread";

/// Which session, if any, a fetch went out with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Session {
    None,
    /// The saved browser profile, logged in with `scrapr login x`.
    Saved,
    /// x.com's session cookie from a cookie file.
    CookieFile,
}

impl Session {
    fn way_in(self) -> &'static str {
        match self {
            Session::None => X_VISITORS,
            Session::Saved | Session::CookieFile => X_MEMBERS,
        }
    }

    /// What to tell someone the login wall stopped.
    fn login_hint(self) -> &'static str {
        match self {
            Session::None => {
                "; log in once with `scrapr login x` (or pass a cookie file) and try again"
            }
            Session::Saved => {
                "; the saved x.com session did not get through, check it with `scrapr \
                 check-login x`"
            }
            Session::CookieFile => {
                "; the x.com session in the cookie file did not get through (it has probably \
                 expired)"
            }
        }
    }
}

/// Why the embed service did not hand over a post.
enum EmbedFailure {
    /// HTTP 404: it has no such post.
    Missing,
    /// HTTP 401 or 403: it has the post and keeps it.
    Withheld(u16),
    /// The request itself failed.
    Http(HttpError),
    Other(String),
}

impl EmbedFailure {
    /// What to add to the reason the page was not read.
    fn as_afterthought(&self) -> String {
        match self {
            EmbedFailure::Missing => "X's embed service has no such post either (HTTP 404): it \
                                      may not exist, may have been deleted or may not be public"
                .to_string(),
            EmbedFailure::Withheld(code) => {
                format!("X's embed service does not give the post out either (HTTP {code})")
            }
            EmbedFailure::Http(e) => format!("X's embed service could not be asked either ({e})"),
            EmbedFailure::Other(why) => format!("X's embed service did not help either ({why})"),
        }
    }
}

impl Scrapr {
    /// The site (registrable domain) x.com sessions belong to: `x.com`,
    /// unless the config points the adapter elsewhere.
    pub(crate) fn x_site(&self) -> String {
        Url::parse(&self.config().x.base_url)
            .ok()
            .and_then(|u| u.host_str().map(profile::site_key))
            .unwrap_or_else(|| "x.com".to_string())
    }

    /// The address of x.com's home timeline, which only a logged-in
    /// account gets to see.
    pub(crate) fn x_home_url(&self) -> Option<Url> {
        let base = self.config().x.base_url.trim_end_matches('/');
        Url::parse(&format!("{base}/home")).ok()
    }

    /// The session x.com is read with: a saved login, or a cookie file
    /// that holds x.com's session cookie.
    fn x_session(&self, site: &str) -> Session {
        if self.has_saved_session(site) {
            return Session::Saved;
        }
        let now = now_unix();
        let suffix = format!(".{site}");
        let in_file = self.cookies().iter().any(|c| {
            c.name == X_SESSION_COOKIE
                && !c.value.is_empty()
                && !c.is_expired(now)
                && (c.domain == site || c.domain.ends_with(&suffix))
        });
        if in_file {
            Session::CookieFile
        } else {
            Session::None
        }
    }

    /// What this run was told about another page of x.com, asked for as a
    /// visitor, goes for the pages of posts as well.
    fn x_closed_to_visitors(&self, session: Session) -> Option<XRefusal> {
        let closed = session == Session::None
            && self.config().x.use_embed
            && self.limiter().is_closed_to_links("x.com");
        closed.then(|| XRefusal {
            saved: false,
            status: Status::Blocked,
            http_status: None,
            reason: "x.com refused another page of this run".to_string(),
        })
    }

    /// The result of a page that is not asked for, because x.com turned this
    /// browser away before.
    fn x_refusal_remembered(&self, target: &Url, refusal: XRefusal) -> FetchResult {
        let mut remembered = FetchResult::failure(
            target.as_str(),
            Method::Browser,
            AdapterKind::X,
            refusal.status,
            refusal.reason,
        );
        remembered.http_status = refusal.http_status;
        remembered.refused = Some(refusal_text(&remembered));
        remembered.warn(if self.is_swarm() {
            "x_refusal_remembered: x.com turned this browser away earlier in this run, so the \
             page was not asked for"
        } else {
            "x_refusal_remembered: x.com turned this browser away less than ten minutes ago, so \
             the page was not asked for again"
        });
        remembered
    }

    /// Remember that x.com turned this browser away. In a run, that goes for
    /// the pages that wait for their turn as well.
    fn note_x_refusal(&self, session: Session, refusal: XRefusal) {
        self.memo.remember_x_refusal(refusal);
        if self.is_swarm() {
            self.limiter().close_way(session.way_in());
        }
    }

    /// Fetch a post on X through the adapter.
    pub(crate) async fn fetch_x(
        &self,
        target: &Url,
        post: &PostRef,
        opts: &FetchOptions,
    ) -> FetchResult {
        let session = self.x_session(&self.x_site());
        let saved = session == Session::Saved;
        let use_embed = self.config().x.use_embed;

        // The page first, unless plain HTTP was asked for or x.com turned
        // this browser away a moment ago.
        let mut page = match opts.mode {
            Mode::Static if use_embed => None,
            // Without the embed service the page is all there is.
            Mode::Static | Mode::Browser => {
                Some(self.fetch_x_page(target, post, opts, session).await)
            }
            Mode::Auto => match self
                .memo
                .x_refusal(saved, self.is_swarm())
                .or_else(|| self.x_closed_to_visitors(session))
            {
                Some(refusal) => Some(self.x_refusal_remembered(target, refusal)),
                None => Some(self.fetch_x_page(target, post, opts, session).await),
            },
        };

        // Whether this is about x.com and not about this one post. A visitor
        // whom x.com does not show its pages still gets posts from the embed
        // service, so for a visitor that is no reason to stop.
        let asked_to_slow_down = page.as_ref().is_some_and(|p| {
            p.http_status == Some(429)
                || p.error.as_deref().is_some_and(|e| e.contains("slow down"))
        });
        let embed_goes_on = session == Session::None && use_embed && opts.mode == Mode::Auto;
        let mut refused = page.as_mut().and_then(|p| p.refused.take());
        let visitors_refused = if embed_goes_on && !asked_to_slow_down {
            refused.take()
        } else {
            None
        };
        // The page with its replies may come the next time.
        let try_again = session != Session::None
            && page
                .as_ref()
                .is_some_and(|p| matches!(p.status, Status::Error | Status::Timeout));
        let mut result = match page {
            // Read, or known to be gone, or the page was all that was
            // asked for.
            Some(page)
                if page.is_ok()
                    || page.status == Status::NotFound
                    || opts.mode == Mode::Browser
                    || !use_embed =>
            {
                page
            }
            unread => {
                self.fetch_x_embed(target, post, unread, session != Session::None)
                    .await
            }
        };
        result.refused = refused.or(result.refused);
        result.visitors_refused = visitors_refused;
        result.try_again |= try_again;
        if opts.mode == Mode::Static && !use_embed {
            result.warn(
                "mode_ignored: X's embed service is switched off (`use_embed = false`), so the \
                 post's page was read in the browser",
            );
        }
        if !opts.selectors.is_empty() {
            result.warn(
                "selectors_ignored: CSS selectors do not apply to the X adapter (use no-adapter \
                 mode to fetch the page itself)",
            );
        }
        result
    }

    /// Ask X's embed service for the post. `unread` is what reading the
    /// page came to, when that was tried first, with a session or without.
    async fn fetch_x_embed(
        &self,
        target: &Url,
        post: &PostRef,
        unread: Option<FetchResult>,
        with_session: bool,
    ) -> FetchResult {
        let mut slow_down = false;
        // A failure that may be over in a moment.
        let mut passing = false;
        let answer = match x::embed_request_url(&self.config().x.embed_url, post) {
            None => Err(EmbedFailure::Other(
                "x.embed_url is not a valid address".to_string(),
            )),
            Some(url) => {
                // Asked as a visitor: the user's x.com session has no
                // business at the embed service.
                let request = RequestOptions {
                    anonymous: true,
                    ..RequestOptions::default()
                };
                match self.http().get(&url, &request).await {
                    Ok(resp) if resp.status == 200 => {
                        let (body, wanted) = (resp.text(), post.clone());
                        tokio::task::spawn_blocking(move || x::parse_embed(&body, &wanted))
                            .await
                            .ok()
                            .flatten()
                            .ok_or_else(|| {
                                EmbedFailure::Other(
                                    "its answer was not a post in the form scrapr knows"
                                        .to_string(),
                                )
                            })
                    }
                    Ok(resp) if resp.status == 404 => Err(EmbedFailure::Missing),
                    Ok(resp) if matches!(resp.status, 401 | 403) => {
                        Err(EmbedFailure::Withheld(resp.status))
                    }
                    Ok(resp) => {
                        slow_down = resp.status == 429;
                        passing = is_passing_status(resp.status);
                        Err(EmbedFailure::Other(format!("HTTP {}", resp.status)))
                    }
                    Err(e) => {
                        passing = e.is_retryable();
                        Err(EmbedFailure::Http(e))
                    }
                }
            }
        };

        let mut result = match (answer, unread) {
            (Ok(mut parsed), unread) => {
                let mut result = FetchResult::new(target.as_str(), Method::Static, AdapterKind::X);
                result.http_status = Some(200);
                if let Some(page) = unread {
                    parsed.replies_error = Some(match page.status {
                        _ if !with_session => x::LOGIN_REQUIRED,
                        Status::LoginRequired => x::LOGIN_REQUIRED,
                        Status::Blocked => x::BLOCKED,
                        // The warning says why.
                        _ => PAGE_UNREAD,
                    });
                    for warning in page.warnings {
                        result.warn(warning);
                    }
                    result.warn(format!(
                        "x_page_unread: {}",
                        page.error
                            .unwrap_or_else(|| page.status.as_str().to_string())
                    ));
                    // With a login, a later fetch may get the page itself.
                    result.stand_in = true;
                } else {
                    // The page was not asked for.
                    parsed.replies_error = Some(PAGE_UNREAD);
                }
                x::render(&parsed).apply(&mut result);
                result.status = Status::Ok;
                result
            }
            // The page said why it could not be read; that stays the answer.
            (Err(failure), Some(mut page)) => {
                let afterthought = failure.as_afterthought();
                page.error = Some(match page.error.take() {
                    Some(reason) => format!("{reason}; {afterthought}"),
                    None => afterthought,
                });
                page
            }
            // The embed service was all that was asked.
            (Err(failure), None) => {
                let mut result = FetchResult::new(target.as_str(), Method::Static, AdapterKind::X);
                match failure {
                    EmbedFailure::Missing => {
                        result.status = Status::NotFound;
                        result.http_status = Some(404);
                        result.error = Some(
                            "X's embed service has no such post (HTTP 404): it does not exist, \
                             was deleted or is not public"
                                .to_string(),
                        );
                    }
                    EmbedFailure::Withheld(code) => {
                        result.status = Status::Blocked;
                        result.http_status = Some(code);
                        result.error = Some(format!(
                            "X's embed service does not give this post out (HTTP {code}); its \
                             page may still be readable in the browser, with a login"
                        ));
                    }
                    EmbedFailure::Http(e) => apply_http_error(&mut result, &e),
                    EmbedFailure::Other(why) => {
                        result.error = Some(format!("X's embed service did not help: {why}"));
                    }
                }
                result
            }
        };
        if slow_down {
            result.refused = Some("blocked (HTTP 429)".to_string());
        }
        result.try_again = passing;
        result
    }

    /// Read the post's page in the browser.
    async fn fetch_x_page(
        &self,
        target: &Url,
        post: &PostRef,
        opts: &FetchOptions,
        session_kind: Session,
    ) -> FetchResult {
        let mut result = FetchResult::new(target.as_str(), Method::Browser, AdapterKind::X);
        let Some(page_url) = post.page_url(&self.config().x.base_url) else {
            result.error = Some("could not build the address of the post".into());
            return result;
        };

        let saved = session_kind == Session::Saved;
        // Only a logged-in account gets the replies in full.
        let has_token = session_kind != Session::None
            && match self.browser(saved).await {
                Ok(session) => session
                    .cookie_summaries(&self.x_site())
                    .await
                    .is_ok_and(|all| all.iter().any(|c| c.name == X_SESSION_COOKIE)),
                Err(e) => {
                    result.error = Some(e.to_string());
                    return result;
                }
            };
        let request = PageRequest {
            wait_for: Some(x::WAIT_FOR.to_string()),
            wait_limit: Some(X_WAIT),
            capture: has_token.then(|| Capture {
                path_end: "/TweetDetail",
                count: x_replies::count_replies,
                about: post.id.clone(),
                want: opts.limit.map_or(X_REPLIES, |n| n as usize),
                limit: X_REPLIES_TIME,
            }),
            turn: None,
            visitor: false,
            way_in: Some(session_kind.way_in().to_string()),
        };
        let mut page = match self.open_page(saved, &page_url, &request).await {
            Ok((page, _)) => page,
            Err(e) => {
                if matches!(e, BrowserError::WayClosed)
                    && let Some(refusal) = self
                        .memo
                        .x_refusal(saved, true)
                        .or_else(|| self.x_closed_to_visitors(session_kind))
                {
                    return self.x_refusal_remembered(target, refusal);
                }
                if matches!(e, BrowserError::Timeout) {
                    result.status = Status::Timeout;
                }
                result.error = Some(e.to_string());
                return result;
            }
        };
        // What was waited for is this adapter's business, not the caller's.
        page.warnings.retain(|w| !w.starts_with("wait_for_timeout"));
        result.final_url = page.final_url.to_string();
        result.http_status = page.http_status;

        // Turned away at the door.
        let refusal = match page.http_status {
            Some(code @ 403) if self.config().browser.headless => Some((
                Status::Blocked,
                code,
                "x.com refused the headless browser (HTTP 403) before showing anything; scrapr \
                 does not disguise its browser (see \"X\" in the README)"
                    .to_string(),
            )),
            Some(code @ 403) => Some((
                Status::Blocked,
                code,
                "x.com refused the request (HTTP 403)".to_string(),
            )),
            Some(code @ 429) => Some((
                Status::Blocked,
                code,
                "x.com says to slow down (HTTP 429); wait a few minutes".to_string(),
            )),
            Some(code @ (404 | 410)) => Some((
                Status::NotFound,
                code,
                format!("x.com answered HTTP {code}"),
            )),
            _ => None,
        };
        // The page came, but not what it wanted to show.
        let answers = std::mem::take(&mut page.captured);
        let refused_later = answers
            .iter()
            .map(|a| a.status)
            .find(|s| matches!(s, 403 | 429));
        let conversation = {
            let bodies: Vec<String> = answers.into_iter().map(|a| a.body).collect();
            let (wanted, html) = (post.id.clone(), page.html.clone().unwrap_or_default());
            tokio::task::spawn_blocking(move || {
                // A session that is not honoured gets a visitor's share.
                x_replies::parse_tweet_detail(&bodies, &wanted)
                    .filter(|_| !x::is_visitor_page(&html))
            })
            .await
            .ok()
            .flatten()
        };
        let refusal = refusal.or_else(|| {
            let code = refused_later.filter(|_| conversation.is_none())?;
            Some((
                Status::Blocked,
                code,
                format!("x.com refused to give the page its posts (HTTP {code})"),
            ))
        });
        if let Some((status, code, reason)) = refusal {
            if status == Status::Blocked {
                self.note_x_refusal(
                    session_kind,
                    XRefusal {
                        saved,
                        status,
                        http_status: Some(code),
                        reason: reason.clone(),
                    },
                );
            }
            result.http_status = Some(code);
            result.status = status;
            result.error = Some(reason);
            if status == Status::Blocked {
                result.refused = Some(refusal_text(&result));
            }
            return result;
        }

        // With a login: the post and its replies from the page's own data.
        if let Some(mut parsed) = conversation {
            if let Some(limit) = opts.limit {
                parsed.cap_replies(limit as usize);
            }
            if refused_later.is_some() {
                parsed.replies_error = Some(x::BLOCKED);
            }
            x::render(&parsed).apply(&mut result);
            if let Some(code) = refused_later {
                let reason = format!("x.com refused to give more replies (HTTP {code})");
                result.warn(format!(
                    "x_replies_refused: {reason}; wait a while before asking again"
                ));
                result.refused = Some(format!("blocked (HTTP {code})"));
                self.note_x_refusal(
                    session_kind,
                    XRefusal {
                        saved,
                        status: Status::Blocked,
                        http_status: Some(code),
                        reason,
                    },
                );
            }
            result.status = Status::Ok;
            result.viewed_as = ViewedAs::LoggedIn;
            for warning in page.warnings {
                result.warn(warning);
            }
            return result;
        }
        let replies_error = match request.capture {
            Some(_) => x::LAYOUT_CHANGED,
            None => x::LOGIN_REQUIRED,
        };

        // The post, in a layout the parser knows.
        let html = page.html.clone().unwrap_or_default();
        // Not honouring the session is about the session, not about the post.
        let is_wall =
            x::is_login_address(&page.final_url) || (has_token && x::is_visitor_page(&html));
        let (for_parse, wanted) = (html.clone(), post.clone());
        let parsed = tokio::task::spawn_blocking(move || x::parse_page(&for_parse, &wanted))
            .await
            .ok()
            .flatten();
        if let Some(mut parsed) = parsed {
            if let Some(limit) = opts.limit {
                parsed.cap_replies(limit as usize);
            }
            parsed.replies_error = Some(if parsed.logged_out {
                x::LOGIN_REQUIRED
            } else {
                replies_error
            });
            x::render(&parsed).apply(&mut result);
            result.status = Status::Ok;
            if session_kind != Session::None && !parsed.logged_out {
                result.viewed_as = ViewedAs::LoggedIn;
            }
            if parsed.logged_out && session_kind != Session::None {
                result.warn(
                    "x_session_unused: there is an x.com session, but the page was served as \
                     to a visitor; check it with `scrapr check-login x`",
                );
            }
            for warning in page.warnings {
                result.warn(warning);
            }
            return result;
        }

        // No post. A page that says why (a login page, "this post is
        // unavailable") is reported as that.
        let final_url = page.final_url.clone();
        let verdict = tokio::task::spawn_blocking(move || x::classify_page(&html, &final_url))
            .await
            .ok()
            .flatten();
        if let Some((status, reason)) = verdict {
            if self.is_swarm() && x::is_login_address(&page.final_url) {
                // The same page would come for every post of the run.
                self.note_x_refusal(
                    session_kind,
                    XRefusal {
                        saved,
                        status,
                        http_status: None,
                        reason: reason.clone(),
                    },
                );
            }
            result.status = status;
            if (status == Status::LoginRequired && is_wall)
                || (status == Status::Blocked && reason.contains("slow down"))
            {
                result.refused = Some(refusal_text(&result));
            }
            result.error = Some(if status == Status::LoginRequired {
                format!("{reason}{}", session_kind.login_hint())
            } else {
                reason
            });
            return result;
        }

        // Anything else is read like an ordinary page: x.com has probably
        // changed its markup, and the words are still worth having.
        let mut generic = self.analyze_rendered(target, page, opts).await.result;
        generic.adapter = AdapterKind::X;
        if session_kind != Session::None && generic.status != Status::LoginRequired {
            generic.viewed_as = ViewedAs::Unknown;
        }
        if generic.is_ok() {
            generic.set_data("replies", serde_json::Value::Null);
            generic.set_data("replies_error", replies_error.into());
            generic.warn(
                "x_unparsed: the page did not match a post layout scrapr knows, so it was read \
                 like any other page; x.com has probably changed its markup",
            );
        } else if matches!(generic.status, Status::LoginRequired | Status::Blocked)
            && generic.http_status != Some(451)
        {
            // A login page or a bot check: every post would lead there.
            generic.refused = Some(refusal_text(&generic));
            if self.is_swarm() {
                self.note_x_refusal(
                    session_kind,
                    XRefusal {
                        saved,
                        status: generic.status,
                        http_status: generic.http_status,
                        reason: generic.error.clone().unwrap_or_default(),
                    },
                );
            }
            if generic.status == Status::LoginRequired
                && let Some(reason) = generic.error.take()
            {
                generic.error = Some(format!("{reason}{}", session_kind.login_hint()));
            }
        }
        generic
    }
}
