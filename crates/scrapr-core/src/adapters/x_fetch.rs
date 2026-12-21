//! Fetching a post from X.
//!
//! Two ways, tried in this order:
//!
//! 1. The post's page, rendered in the browser: the post with its counts
//!    and the replies shown under it. The browser runs on the saved profile
//!    when the user has logged in to x.com with `scrapr login x`, and on a
//!    throwaway profile (carrying the cookies of a cookie file, if one was
//!    given) otherwise.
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
use crate::browser::{BrowserError, PageRequest};
use crate::engine::{FetchOptions, Mode, Scrapr, apply_http_error};
use crate::http::{HttpError, RequestOptions};
use crate::profile;
use crate::result::{AdapterKind, FetchResult, Method, Status, ViewedAs, now_unix};
use std::time::Duration;
use url::Url;

/// The cookie x.com sets for a logged-in account.
const X_SESSION_COOKIE: &str = "auth_token";

/// How long to wait for a post, a login form or an error message to show
/// up on the page before reading whatever is there.
const X_WAIT: Duration = Duration::from_secs(12);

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
        let page = match opts.mode {
            Mode::Static if use_embed => None,
            // Without the embed service the page is all there is.
            Mode::Static | Mode::Browser => {
                Some(self.fetch_x_page(target, post, opts, session).await)
            }
            Mode::Auto => match self.memo.x_refusal(saved) {
                Some(refusal) => {
                    let mut remembered = FetchResult::failure(
                        target.as_str(),
                        Method::Browser,
                        AdapterKind::X,
                        Status::Blocked,
                        refusal.reason,
                    );
                    remembered.http_status = Some(refusal.http_status);
                    remembered.warn(
                        "x_refusal_remembered: x.com turned this browser away less than ten \
                         minutes ago, so the page was not asked for again",
                    );
                    Some(remembered)
                }
                None => Some(self.fetch_x_page(target, post, opts, session).await),
            },
        };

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
            unread => self.fetch_x_embed(target, post, unread).await,
        };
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
    /// page came to, when that was tried first.
    async fn fetch_x_embed(
        &self,
        target: &Url,
        post: &PostRef,
        unread: Option<FetchResult>,
    ) -> FetchResult {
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
                    Ok(resp) => Err(EmbedFailure::Other(format!("HTTP {}", resp.status))),
                    Err(e) => Err(EmbedFailure::Http(e)),
                }
            }
        };

        match (answer, unread) {
            (Ok(parsed), unread) => {
                let mut result = FetchResult::new(target.as_str(), Method::Static, AdapterKind::X);
                result.http_status = Some(200);
                if let Some(page) = unread {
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
        }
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

        let request = PageRequest {
            wait_for: Some(x::WAIT_FOR.to_string()),
            wait_limit: Some(X_WAIT),
        };
        let saved = session_kind == Session::Saved;
        let mut attempt = 0;
        let mut page = loop {
            attempt += 1;
            let session = match self.browser(saved).await {
                Ok(session) => session,
                Err(e) => {
                    result.error = Some(e.to_string());
                    return result;
                }
            };
            match session.fetch_page(&page_url, &request).await {
                Ok(page) => break page,
                Err(BrowserError::Timeout) => {
                    result.status = Status::Timeout;
                    result.error = Some(BrowserError::Timeout.to_string());
                    return result;
                }
                // The browser died under us: start a new one, once.
                Err(_) if attempt == 1 && !session.is_alive() => continue,
                Err(e) => {
                    result.error = Some(e.to_string());
                    return result;
                }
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
        if let Some((status, code, reason)) = refusal {
            if status == Status::Blocked {
                self.memo.remember_x_refusal(XRefusal {
                    saved,
                    http_status: code,
                    reason: reason.clone(),
                });
            }
            result.status = status;
            result.error = Some(reason);
            return result;
        }

        // The post, in a layout the parser knows.
        let html = page.html.clone().unwrap_or_default();
        let (for_parse, wanted) = (html.clone(), post.clone());
        let parsed = tokio::task::spawn_blocking(move || x::parse_page(&for_parse, &wanted))
            .await
            .ok()
            .flatten();
        if let Some(mut parsed) = parsed {
            if let Some(limit) = opts.limit {
                parsed.replies.truncate(limit as usize);
            }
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
            result.status = status;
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
            generic.warn(
                "x_unparsed: the page did not match a post layout scrapr knows, so it was read \
                 like any other page; x.com has probably changed its markup",
            );
        } else if generic.status == Status::LoginRequired
            && let Some(reason) = generic.error.take()
        {
            generic.error = Some(format!("{reason}{}", session_kind.login_hint()));
        }
        generic
    }
}
