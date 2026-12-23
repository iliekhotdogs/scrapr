//! Site adapters: structured data from sites where a generic page fetch is
//! the wrong tool.
//!
//! - Reddit: the JSON view (public first, then the user's own session).
//! - YouTube: yt-dlp for metadata and captions.
//! - X: a post's page in the browser (best effort): with a login, the post
//!   and its replies from the data the page loads for itself, otherwise what
//!   is shown; or the post alone from X's public embed service when the page
//!   cannot be read.

pub mod captions;
pub mod reddit;
mod reddit_fetch;
pub mod reddit_html;
pub mod x;
mod x_fetch;
pub mod x_replies;
pub mod youtube;
mod youtube_fetch;

use crate::result::{FetchResult, Link, Status};
pub(crate) use reddit_fetch::has_reddit_session;
use regex::Regex;
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use url::Url;
pub(crate) use x_fetch::X_VISITORS;

/// The most links one result lists.
const MAX_LINKS: usize = 500;

/// The parts of a fetch result an adapter fills in.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Rendered {
    pub title: Option<String>,
    pub text: String,
    pub markdown: String,
    pub links: Vec<Link>,
    pub data: Map<String, Value>,
    pub warnings: Vec<String>,
    /// The address to cite.
    pub canonical_url: Option<String>,
}

impl Rendered {
    /// Put the rendered content into a result. The status is left alone.
    pub(crate) fn apply(self, result: &mut FetchResult) {
        if let Some(url) = self.canonical_url {
            result.final_url = url;
        }
        result.title = self.title.filter(|t| !t.trim().is_empty());
        result.text = self.text;
        result.markdown = self.markdown;
        result.links = self.links;
        for (key, value) in self.data {
            result.set_data(&key, value);
        }
        for warning in self.warnings {
            result.warn(warning);
        }
    }
}

fn markdown_link_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"\[([^\]\n]{1,300})\]\((https?://[^\s<>()"'`]+)\)"#).expect("valid regex")
    })
}

fn url_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"https?://[^\s<>\[\]()"'`]+"#).expect("valid regex"))
}

/// The links of a result: in order of appearance, each address once.
pub(crate) struct LinkSet {
    links: Vec<Link>,
    seen: HashSet<String>,
}

impl LinkSet {
    pub(crate) fn new() -> Self {
        Self {
            links: Vec::new(),
            seen: HashSet::new(),
        }
    }

    pub(crate) fn add(&mut self, url: &str, text: &str) {
        let url = url.trim_end_matches(['.', ',', ';', ':', '!', '?']);
        if self.links.len() >= MAX_LINKS || !url.starts_with("http") {
            return;
        }
        if self.seen.insert(url.to_string()) {
            self.links.push(Link {
                url: url.to_string(),
                text: text.to_string(),
            });
        }
    }

    /// Add the links in a piece of Markdown or plain text: `[text](url)`
    /// with its text, bare addresses without.
    pub(crate) fn add_from_markdown(&mut self, body: &str) {
        // Both kinds in the order they appear; a `[text](url)` link wins
        // over the bare address inside it.
        let mut found: Vec<(usize, &str, &str)> = markdown_link_regex()
            .captures_iter(body)
            .filter_map(|c| {
                let url = c.get(2)?;
                Some((url.start(), url.as_str(), c.get(1)?.as_str()))
            })
            .collect();
        for m in url_regex().find_iter(body) {
            if !found.iter().any(|(at, _, _)| *at == m.start()) {
                found.push((m.start(), m.as_str(), ""));
            }
        }
        found.sort_by_key(|(at, _, _)| *at);
        for (_, url, text) in found {
            self.add(url, text.trim());
        }
    }

    pub(crate) fn into_links(self) -> Vec<Link> {
        self.links
    }
}

/// Which fetcher handles a URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    Generic,
    Reddit,
    /// A YouTube video, with its id.
    Youtube(String),
    /// A post on X.
    X(x::PostRef),
}

pub fn route(url: &Url) -> Route {
    let host = url.host_str().unwrap_or("");
    if reddit::is_reddit_host(host) {
        return Route::Reddit;
    }
    if let Some(id) = youtube::video_id(url) {
        return Route::Youtube(id);
    }
    if let Some(post) = x::post_ref(url) {
        return Route::X(post);
    }
    Route::Generic
}

/// How long a refusal of logged-out Reddit requests is remembered.
const REDDIT_REFUSAL_MEMORY: Duration = Duration::from_secs(600);

/// How long x.com's refusal of the browser is remembered.
pub(crate) const X_REFUSAL_MEMORY: Duration = Duration::from_secs(600);

/// x.com turning the browser away: how, and what was said about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct XRefusal {
    /// The browser ran on the saved profile.
    pub saved: bool,
    pub status: Status,
    pub http_status: Option<u16>,
    pub reason: String,
}

/// Things adapters remember between fetches of one engine.
#[derive(Debug, Default)]
pub struct AdapterMemo {
    reddit_public_refused: Mutex<Option<(Instant, reddit::Refusal)>>,
    x_page_refused: Mutex<Option<(Instant, XRefusal)>>,
}

impl AdapterMemo {
    /// Reddit's recent refusal of logged-out requests, if there was one. A
    /// swarm run takes one refusal for all of its length (`for_good`).
    pub(crate) fn reddit_refusal(&self, for_good: bool) -> Option<reddit::Refusal> {
        let slot = self
            .reddit_public_refused
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        slot.as_ref()
            .filter(|(at, _)| for_good || at.elapsed() < REDDIT_REFUSAL_MEMORY)
            .map(|(_, r)| r.clone())
    }

    pub(crate) fn remember_reddit_refusal(&self, refusal: &reddit::Refusal) {
        *self
            .reddit_public_refused
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), refusal.clone()));
    }

    /// x.com's recent refusal of the browser, if there was one for the same
    /// kind of profile. A login made since then changes the profile used,
    /// and with it the answer. A swarm run takes one refusal for all of its
    /// length (`for_good`).
    pub(crate) fn x_refusal(&self, saved: bool, for_good: bool) -> Option<XRefusal> {
        let slot = self
            .x_page_refused
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        slot.as_ref()
            .filter(|(at, r)| (for_good || at.elapsed() < X_REFUSAL_MEMORY) && r.saved == saved)
            .map(|(_, r)| r.clone())
    }

    pub(crate) fn remember_x_refusal(&self, refusal: XRefusal) {
        *self
            .x_page_refused
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some((Instant::now(), refusal));
    }
}

/// Is there an adapter for some of the pages of `site`, a registrable domain?
pub(crate) fn has_adapter(site: &str) -> bool {
    ["reddit.com", "youtube.com", "x.com"].contains(&site)
}

/// Is `url` fetched like any other page although adapters are on? Reddit's
/// takes only some of the pages there.
pub(crate) fn is_ordinary(url: &Url) -> bool {
    match route(url) {
        Route::Generic => true,
        Route::Reddit => reddit::plan(url, 1, 1).is_none(),
        Route::Youtube(_) | Route::X(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(s: &str) -> Route {
        route(&Url::parse(s).unwrap())
    }

    #[test]
    fn urls_are_routed_to_their_adapter() {
        assert_eq!(r("https://www.reddit.com/r/rust/"), Route::Reddit);
        assert_eq!(
            r("https://old.reddit.com/r/rust/comments/abc/x/"),
            Route::Reddit
        );
        assert_eq!(r("https://redd.it/abc123"), Route::Reddit);
        assert_eq!(
            r("https://www.youtube.com/watch?v=jNQXAC9IVRw"),
            Route::Youtube("jNQXAC9IVRw".into())
        );
        assert_eq!(
            r("https://youtu.be/jNQXAC9IVRw"),
            Route::Youtube("jNQXAC9IVRw".into())
        );
        assert_eq!(
            r("https://twitter.com/some_user/status/20?s=20"),
            Route::X(x::PostRef {
                handle: Some("some_user".into()),
                id: "20".into()
            })
        );
        // Not video pages, not Reddit pages, not posts: ordinary fetches.
        assert_eq!(r("https://x.com/some_user"), Route::Generic);
        assert_eq!(r("https://www.youtube.com/@jawed"), Route::Generic);
        assert_eq!(r("https://i.redd.it/picture.jpg"), Route::Generic);
        assert_eq!(r("https://example.com/"), Route::Generic);
    }

    #[test]
    fn links_are_collected_in_order_with_their_text() {
        let mut links = LinkSet::new();
        links.add_from_markdown(
            "See https://a.example/one, then [the book](https://b.example/book) (or \
             https://a.example/one again). Not a link: [x](ftp://c.example/).",
        );
        links.add("https://d.example/post", "A post");
        links.add("not-a-url", "ignored");
        let got: Vec<(String, String)> = links
            .into_links()
            .into_iter()
            .map(|l| (l.url, l.text))
            .collect();
        assert_eq!(
            got,
            [
                ("https://a.example/one".to_string(), String::new()),
                ("https://b.example/book".to_string(), "the book".to_string()),
                ("https://d.example/post".to_string(), "A post".to_string()),
            ]
        );
    }

    #[test]
    fn an_x_refusal_is_remembered_for_the_profile_it_was_given_to() {
        let memo = AdapterMemo::default();
        assert!(memo.x_refusal(false, false).is_none());
        let refusal = XRefusal {
            saved: false,
            status: Status::Blocked,
            http_status: Some(403),
            reason: "refused".into(),
        };
        memo.remember_x_refusal(refusal.clone());
        assert_eq!(memo.x_refusal(false, false), Some(refusal));
        // After a login the browser runs on the saved profile: ask again.
        assert!(memo.x_refusal(true, true).is_none());
    }

    #[test]
    fn a_reddit_refusal_is_remembered() {
        let memo = AdapterMemo::default();
        assert!(memo.reddit_refusal(true).is_none());
        let refusal = reddit::Refusal::new(crate::result::Status::Blocked, Some(403), "refused");
        memo.remember_reddit_refusal(&refusal);
        assert_eq!(memo.reddit_refusal(false), Some(refusal));
    }
}
