//! X (Twitter): a post and the replies shown with it, read from the page as
//! the browser renders it; or, when the page cannot be read, the post alone
//! as X's public embed service (oEmbed) gives it.
//!
//! Best effort. X offers no view of a conversation meant for programs, so
//! the page is read by its markup, which changes without notice. Two
//! layouts are understood:
//!
//! - the one x.com served on 2026-12-20: posts are `article` elements, the
//!   counts are in an `aria-label`, and there are no `data-testid`
//!   attributes or `time` elements;
//! - the older one, with `data-testid` attributes and `time` elements.
//!
//! What both have in common is what the parser relies on: an `article` per
//! post, a link to the post's own address, the text in an element that
//! carries `lang`, and counts spelled out for screen readers. When a page
//! matches neither, [`parse_page`] returns `None` and the caller reads the
//! page like any other.

use super::youtube::count;
use super::{LinkSet, Rendered};
use crate::extract::collapse_ws;
use crate::result::Status;
use regex::Regex;
use scraper::{ElementRef, Html, Node, Selector};
use serde::Serialize;
use serde_json::{Map, json};
use std::sync::OnceLock;
use url::Url;

/// `replies_error`: reading the replies takes a login.
pub const LOGIN_REQUIRED: &str = "login_required";
/// `replies_error`: the page did not load the data scrapr reads replies
/// from, or in a form it does not know.
pub const LAYOUT_CHANGED: &str = "x_layout_changed";
/// `replies_error`: x.com refused.
pub const BLOCKED: &str = "blocked";

/// The address posts are cited under.
pub const CANONICAL_BASE: &str = "https://x.com";

/// What to wait for before reading a post's page: a post, a login form or
/// an error message, whichever shows up.
pub const WAIT_FOR: &str = "article, input[autocomplete=\"username\"], input[name=\"text\"], \
                            [data-testid=\"error-detail\"]";

const TITLE_TEXT_CHARS: usize = 100;

pub fn is_x_host(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    let bare = host
        .strip_prefix("www.")
        .or_else(|| host.strip_prefix("mobile."))
        .unwrap_or(&host);
    matches!(bare, "x.com" | "twitter.com")
}

pub(super) fn is_handle(s: &str) -> bool {
    (1..=15).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

pub(super) fn is_post_id(s: &str) -> bool {
    (1..=20).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
}

/// A post, as its address names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostRef {
    /// The author's handle, when the address has it.
    pub handle: Option<String>,
    pub id: String,
}

impl PostRef {
    /// The path of the post's page.
    pub fn path(&self) -> String {
        match &self.handle {
            Some(handle) => format!("/{handle}/status/{}", self.id),
            None => format!("/i/status/{}", self.id),
        }
    }

    /// The post's page under `base` (x.com, unless the config says
    /// otherwise).
    pub fn page_url(&self, base: &str) -> Option<Url> {
        Url::parse(&format!("{}{}", base.trim_end_matches('/'), self.path())).ok()
    }
}

/// The post a path leads to: `/<handle>/status/<id>` with or without
/// something after it (`/photo/1`), `/i/status/<id>`, `/i/web/status/<id>`.
fn post_in_path(path: &str) -> Option<PostRef> {
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    match segs.as_slice() {
        ["i", "web", "status", id, ..] | ["i", "status", id, ..] if is_post_id(id) => {
            Some(PostRef {
                handle: None,
                id: (*id).to_string(),
            })
        }
        [handle, "status" | "statuses", id, ..]
            if *handle != "i" && is_handle(handle) && is_post_id(id) =>
        {
            Some(PostRef {
                handle: Some((*handle).to_string()),
                id: (*id).to_string(),
            })
        }
        _ => None,
    }
}

/// The post an address on x.com or twitter.com points at, if it is one.
pub fn post_ref(url: &Url) -> Option<PostRef> {
    if !is_x_host(url.host_str()?) {
        return None;
    }
    post_in_path(url.path())
}

/// Is this where x.com sends a visitor who has to log in?
pub(crate) fn is_login_address(url: &Url) -> bool {
    let path = url.path().to_ascii_lowercase();
    path == "/login"
        || path.starts_with("/i/flow/login")
        || path.starts_with("/i/flow/signup")
        || path.starts_with("/i/jf/onboarding")
        || url
            .query_pairs()
            .any(|(k, v)| k == "mode" && v.eq_ignore_ascii_case("login"))
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Metrics {
    pub replies: Option<u64>,
    pub reposts: Option<u64>,
    pub likes: Option<u64>,
    pub bookmarks: Option<u64>,
    pub views: Option<u64>,
}

impl Metrics {
    fn is_empty(&self) -> bool {
        *self == Metrics::default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Media {
    /// `image` or `video`.
    pub kind: String,
    pub url: Option<String>,
    /// The description the author gave it, if any.
    pub alt: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Post {
    pub id: Option<String>,
    /// The post it replies to, when that is known. Part of the JSON of
    /// replies only.
    #[serde(skip)]
    pub parent_id: Option<String>,
    pub url: Option<String>,
    pub author_name: Option<String>,
    pub author_handle: Option<String>,
    /// When it was posted (RFC 3339, UTC): from the page, or from the id.
    pub created_at: Option<String>,
    /// The time as the page words it ("Mar 21, 2024", "2h").
    pub time_text: Option<String>,
    pub text: String,
    /// The text was not where it is expected, which is not the same as a
    /// post without words.
    #[serde(skip)]
    pub text_missing: bool,
    /// The text with its links kept, as Markdown.
    #[serde(skip)]
    pub markdown: String,
    pub lang: Option<String>,
    pub metrics: Metrics,
    pub media: Vec<Media>,
    /// The text of a post quoted inside this one.
    pub quoted_text: Option<String>,
    /// Links in the text that lead off x.com: (address, words).
    #[serde(skip)]
    pub links: Vec<(String, String)>,
}

/// Where a post was read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// Its page on x.com, as the browser rendered it.
    Page,
    /// The data its page on x.com loads for itself (`TweetDetail`).
    TweetDetail,
    /// X's public embed service: the text, the author and the date only.
    Embed,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::Page => "page",
            Source::TweetDetail => "tweet_detail",
            Source::Embed => "embed",
        }
    }
}

/// What was read about a post.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parsed {
    pub source: Source,
    pub post: Post,
    /// Posts shown above it: the ones it replies to.
    pub context: Vec<Post>,
    /// Replies shown below it.
    pub replies: Vec<Post>,
    /// It was read as a visitor: the page offered to log in, or the embed
    /// service was asked (which knows no accounts).
    pub logged_out: bool,
    /// Why the replies are not all that could be had with a login.
    pub replies_error: Option<&'static str>,
    /// There are replies that are not in `replies`: they were cut off, or
    /// the page said that it has more.
    pub more_replies: bool,
}

impl Parsed {
    /// Keep the first `most` replies.
    pub(crate) fn cap_replies(&mut self, most: usize) {
        self.more_replies |= self.replies.len() > most;
        self.replies.truncate(most);
    }

    /// Replies to the post itself, which is what X counts, and answers to
    /// other replies. A reply that does not say what it answers is taken
    /// for one to the post.
    fn direct_and_nested(&self) -> (usize, usize) {
        let nested = self
            .replies
            .iter()
            .filter(|r| r.parent_id.is_some() && r.parent_id != self.post.id)
            .count();
        (self.replies.len() - nested, nested)
    }
}

const SNOWFLAKE_EPOCH_MS: i64 = 1_288_834_974_657;
/// Ids below this are from before ids carried a time (late 2010).
const FIRST_TIMED_ID: u64 = 1 << 40;

/// When a post was made, read off its id. Post ids have carried their
/// creation time since November 2010; older ids do not.
pub fn time_from_id(id: &str) -> Option<String> {
    let n: u64 = id.parse().ok()?;
    if n < FIRST_TIMED_ID {
        return None;
    }
    let ms = i64::try_from(n >> 22).ok()? + SNOWFLAKE_EPOCH_MS;
    let at = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms)?;
    // An id from the future is not an id of this scheme.
    if at > chrono::Utc::now() + chrono::Duration::days(1) {
        return None;
    }
    Some(at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

fn normalize_time(stamp: &str) -> Option<String> {
    chrono::DateTime::parse_from_rfc3339(stamp.trim())
        .ok()
        .map(|d| {
            d.with_timezone(&chrono::Utc)
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        })
}

fn short_time(rfc3339: &str) -> Option<String> {
    chrono::DateTime::parse_from_rfc3339(rfc3339).ok().map(|d| {
        d.with_timezone(&chrono::Utc)
            .format("%Y-%m-%d %H:%M UTC")
            .to_string()
    })
}

fn sel(css: &str) -> Selector {
    Selector::parse(css).expect("built-in selector is valid")
}

struct Selectors {
    posts_and_headings: Selector,
    anchors: Selector,
    text: Selector,
    time: Selector,
    labelled: Selector,
    images: Selector,
    videos: Selector,
}

impl Selectors {
    fn new(within_main: bool) -> Self {
        Self {
            posts_and_headings: sel(if within_main {
                "main article, main h2"
            } else {
                "article, h2"
            }),
            anchors: sel("a[href]"),
            text: sel("div[lang][dir], [data-testid=\"tweetText\"]"),
            time: sel("time[datetime]"),
            labelled: sel(
                "[role=\"group\"][aria-label], button[aria-label], [role=\"button\"][aria-label], \
                 a[aria-label][href$=\"/analytics\"]",
            ),
            images: sel("img[src]"),
            videos: sel("video"),
        }
    }
}

/// The `(handle, id)` of a link that is exactly a post's own address:
/// `/handle/status/123`, nothing after it.
fn status_link(href: &str) -> Option<(String, String)> {
    let path = if let Some(rest) = href
        .strip_prefix("https://")
        .or_else(|| href.strip_prefix("http://"))
    {
        let (host, path) = rest.split_once('/')?;
        if !is_x_host(host) {
            return None;
        }
        path
    } else {
        href.strip_prefix('/')?
    };
    let path = path.split(['?', '#']).next()?;
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    match segs.as_slice() {
        // `/i/...` is x.com's own namespace, not somebody's handle.
        [handle, "status", id] if *handle != "i" && is_handle(handle) && is_post_id(id) => {
            Some(((*handle).to_string(), (*id).to_string()))
        }
        _ => None,
    }
}

/// Is `href` the profile address of `handle`?
fn is_profile_link(href: &str, handle: &str) -> bool {
    let path = href.split(['?', '#']).next().unwrap_or("");
    path.strip_prefix('/')
        .is_some_and(|p| p.trim_end_matches('/').eq_ignore_ascii_case(handle))
}

/// The words in an element, with emoji (which x.com shows as images) read
/// from their `alt`.
fn inline_text(el: ElementRef<'_>) -> String {
    fn walk(el: ElementRef<'_>, out: &mut String) {
        for child in el.children() {
            match child.value() {
                Node::Text(t) => out.push_str(t),
                Node::Element(e) => {
                    let Some(child) = ElementRef::wrap(child) else {
                        continue;
                    };
                    match e.name() {
                        "img" => out.push_str(e.attr("alt").unwrap_or("")),
                        "script" | "style" | "svg" => {}
                        _ => walk(child, out),
                    }
                }
                _ => {}
            }
        }
    }
    let mut out = String::new();
    walk(el, &mut out);
    collapse_ws(&out)
}

/// Where a link in a post leads when it leaves x.com (links to profiles
/// and hashtags stay on it and are left as words).
pub(super) fn external_link(href: &str) -> Option<String> {
    let url = Url::parse(href).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    if url.host_str().is_some_and(is_x_host) {
        return None;
    }
    Some(url.to_string())
}

/// Spaces tidied within lines, line breaks kept, at most one blank line
/// in a row.
pub(super) fn tidy_lines(raw: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    for line in raw.lines() {
        let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.is_empty() && out.last().is_none_or(|l| l.is_empty()) {
            continue;
        }
        out.push(line);
    }
    while out.last().is_some_and(|l| l.is_empty()) {
        out.pop();
    }
    out.join("\n")
}

/// The text of a post as plain text and as Markdown, collecting the links
/// that lead off x.com. x.com keeps a post's line breaks as line breaks in
/// the text itself, so those are kept.
fn post_text(container: ElementRef<'_>, links: &mut Vec<(String, String)>) -> (String, String) {
    fn walk(
        el: ElementRef<'_>,
        plain: &mut String,
        md: &mut String,
        links: &mut Vec<(String, String)>,
    ) {
        for child in el.children() {
            match child.value() {
                Node::Text(t) => {
                    plain.push_str(t);
                    md.push_str(t);
                }
                Node::Element(e) => {
                    let Some(child) = ElementRef::wrap(child) else {
                        continue;
                    };
                    match e.name() {
                        "br" => {
                            plain.push('\n');
                            md.push('\n');
                        }
                        "img" => {
                            let alt = e.attr("alt").unwrap_or("");
                            plain.push_str(alt);
                            md.push_str(alt);
                        }
                        "a" => {
                            let label = inline_text(child);
                            plain.push_str(&label);
                            match e.attr("href").and_then(external_link) {
                                Some(url) if !label.is_empty() => {
                                    md.push_str(&format!("[{label}]({url})"));
                                    links.push((url, label));
                                }
                                _ => md.push_str(&label),
                            }
                        }
                        "script" | "style" | "svg" | "button" => {}
                        _ => walk(child, plain, md, links),
                    }
                }
                _ => {}
            }
        }
    }
    let mut plain = String::new();
    let mut md = String::new();
    walk(container, &mut plain, &mut md, links);
    (tidy_lines(&plain), tidy_lines(&md))
}

fn metrics_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(\d[\d,.]*)\s+(repl(?:y|ies)|reposts?|retweets?|likes?|bookmarks?|views?)\b",
        )
        .expect("valid regex")
    })
}

/// Counts as x.com spells them out for screen readers: "19257 replies,
/// 133288 reposts, 326919 likes, 25485 bookmarks", "469029 views. View post
/// analytics". The first mention of each count wins.
fn read_metrics(label: &str, into: &mut Metrics) {
    for found in metrics_regex().captures_iter(label) {
        let digits: String = found[1].chars().filter(char::is_ascii_digit).collect();
        let Ok(n) = digits.parse::<u64>() else {
            continue;
        };
        let slot = match found[2].to_ascii_lowercase().as_str() {
            "reply" | "replies" => &mut into.replies,
            "repost" | "reposts" | "retweet" | "retweets" => &mut into.reposts,
            "like" | "likes" => &mut into.likes,
            "bookmark" | "bookmarks" => &mut into.bookmarks,
            _ => &mut into.views,
        };
        if slot.is_none() {
            *slot = Some(n);
        }
    }
}

/// The language an element says its text is in. `und` (undetermined) and
/// `zxx` (no words at all) are X's ways of saying it does not know.
fn language(el: ElementRef<'_>) -> Option<String> {
    el.value()
        .attr("lang")
        .map(str::trim)
        .filter(|l| !l.is_empty() && !matches!(*l, "und" | "zxx"))
        .map(str::to_string)
}

fn has_ancestor(el: ElementRef<'_>, name: &str) -> bool {
    el.ancestors()
        .filter_map(ElementRef::wrap)
        .any(|a| a.value().name() == name)
}

/// Read one `article`. `wanted_id` is the post the page was opened for: of
/// several post links in an article, the one to that post is its own.
fn read_post(article: ElementRef<'_>, s: &Selectors, wanted_id: &str) -> Option<Post> {
    let mut post = Post::default();

    // The post's own address, and the words of the link to it (the time).
    let own: Vec<(ElementRef<'_>, (String, String))> = article
        .select(&s.anchors)
        .filter_map(|a| Some((a, status_link(a.value().attr("href")?)?)))
        .collect();
    let chosen = own
        .iter()
        .find(|(_, (_, id))| id == wanted_id)
        .or_else(|| own.first());
    if let Some((anchor, (handle, id))) = chosen {
        post.url = Some(format!("{CANONICAL_BASE}/{handle}/status/{id}"));
        post.author_handle = Some(handle.clone());
        post.id = Some(id.clone());
        post.time_text = Some(inline_text(*anchor)).filter(|t| !t.is_empty());
        post.created_at = anchor
            .select(&s.time)
            .next()
            .and_then(|t| t.value().attr("datetime"))
            .and_then(normalize_time);
    }
    if post.created_at.is_none() {
        post.created_at = article
            .select(&s.time)
            .next()
            .and_then(|t| t.value().attr("datetime"))
            .and_then(normalize_time)
            .or_else(|| post.id.as_deref().and_then(time_from_id));
    }

    // The author's name: the first link to their profile that says
    // something other than the handle.
    if let Some(handle) = &post.author_handle {
        post.author_name = article
            .select(&s.anchors)
            .filter(|a| {
                a.value()
                    .attr("href")
                    .is_some_and(|href| is_profile_link(href, handle))
            })
            .map(inline_text)
            .find(|name| !name.is_empty() && !name.starts_with('@'));
    }

    // The text, and that of a post quoted inside it.
    let mut texts = article.select(&s.text).filter(|el| !has_ancestor(*el, "a"));
    if let Some(container) = texts.next() {
        let (plain, markdown) = post_text(container, &mut post.links);
        post.text = plain;
        post.markdown = markdown;
        post.lang = language(container);
    }
    if let Some(quoted) = texts.next() {
        let mut ignored = Vec::new();
        let (plain, _) = post_text(quoted, &mut ignored);
        post.quoted_text = Some(plain).filter(|t| !t.is_empty());
    }

    for labelled in article.select(&s.labelled) {
        if let Some(label) = labelled.value().attr("aria-label") {
            read_metrics(label, &mut post.metrics);
        }
    }

    for img in article.select(&s.images) {
        let Some(src) = img.value().attr("src") else {
            continue;
        };
        let kind = if src.contains("_video_thumb") {
            "video"
        } else if src.contains("pbs.twimg.com/media/") {
            "image"
        } else {
            // Avatars, emoji, badges.
            continue;
        };
        let alt = img
            .value()
            .attr("alt")
            .map(str::trim)
            .filter(|a| !a.is_empty() && !matches!(*a, "Image" | "Embedded video"))
            .map(str::to_string);
        post.media.push(Media {
            kind: kind.to_string(),
            url: Some(src.to_string()),
            alt,
        });
    }
    for video in article.select(&s.videos) {
        let poster = video.value().attr("poster").map(str::to_string);
        if poster.is_some() && post.media.iter().any(|m| m.url == poster) {
            continue;
        }
        post.media.push(Media {
            kind: "video".to_string(),
            url: poster,
            alt: None,
        });
    }

    let recognised = post.id.is_some() || !post.text.is_empty();
    recognised.then_some(post)
}

/// Does the page offer to log in, as x.com's pages do to visitors?
fn offers_login(doc: &Html) -> bool {
    doc.select(&sel("a[href]")).any(|a| {
        let href = a.value().attr("href").unwrap_or("");
        href == "/login"
            || href.starts_with("/i/flow/login")
            || href.starts_with("/i/jf/onboarding")
            || href.contains("mode=login")
    })
}

/// Was this page made for a visitor, whatever cookies were sent?
pub fn is_visitor_page(html: &str) -> bool {
    offers_login(&Html::parse_document(html))
}

/// Read a post's page. `None` when the post it was opened for is not on it
/// in a layout this understands.
pub fn parse_page(html: &str, wanted: &PostRef) -> Option<Parsed> {
    let doc = Html::parse_document(html);
    let within_main = doc.select(&sel("main article")).next().is_some();
    let s = Selectors::new(within_main);

    let mut posts: Vec<Post> = Vec::new();
    let mut focal: Option<usize> = None;
    for el in doc.select(&s.posts_and_headings) {
        if el.value().name() == "h2" {
            // Below the replies x.com lists unrelated posts.
            let heading = inline_text(el).to_lowercase();
            if focal.is_some() && heading.starts_with("discover more") {
                break;
            }
            continue;
        }
        if has_ancestor(el, "article") {
            continue;
        }
        let Some(post) = read_post(el, &s, &wanted.id) else {
            continue;
        };
        if focal.is_none() && post.id.as_deref() == Some(wanted.id.as_str()) {
            focal = Some(posts.len());
        }
        posts.push(post);
    }
    // A post without a link to itself can only be the one the page is for
    // when it is the only such post.
    let focal = focal.or_else(|| {
        let mut unnamed = posts
            .iter()
            .enumerate()
            .filter(|(_, p)| p.id.is_none())
            .map(|(i, _)| i);
        match (unnamed.next(), unnamed.next()) {
            (Some(i), None) => Some(i),
            _ => None,
        }
    })?;

    let replies = posts.split_off(focal + 1);
    let mut post = posts.pop()?;
    let context = posts;
    if post.id.is_none() {
        post.id = Some(wanted.id.clone());
        post.url = Some(format!("{CANONICAL_BASE}{}", wanted.path()));
        post.author_handle = post.author_handle.or_else(|| wanted.handle.clone());
        post.created_at = post.created_at.or_else(|| time_from_id(&wanted.id));
    }

    // The page's own metadata gives the exact time of the post it is for.
    let meta = |property: &str| -> Option<String> {
        doc.select(&sel(&format!("meta[property=\"{property}\"]")))
            .next()
            .and_then(|m| m.value().attr("content"))
            .map(str::to_string)
    };
    let page_is_for_post = meta("og:url")
        .and_then(|u| Url::parse(&u).ok())
        .and_then(|u| post_in_path(u.path()))
        .is_some_and(|p| p.id == wanted.id);
    if page_is_for_post
        && let Some(at) = meta("article:published_time")
            .as_deref()
            .and_then(normalize_time)
    {
        post.created_at = Some(at);
    }

    Some(Parsed {
        source: Source::Page,
        post,
        context,
        replies,
        logged_out: offers_login(&doc),
        replies_error: None,
        more_replies: false,
    })
}

/// The address to ask X's embed service (oEmbed) for a post at. `lang`
/// pins the wording of the date; `hide_thread` asks for the post alone.
pub fn embed_request_url(embed_base: &str, post: &PostRef) -> Option<Url> {
    let mut url = Url::parse(embed_base).ok()?;
    url.query_pairs_mut()
        .append_pair("url", &format!("{CANONICAL_BASE}{}", post.path()))
        .append_pair("omit_script", "true")
        .append_pair("hide_thread", "true")
        .append_pair("lang", "en");
    Some(url)
}

/// Read the embed service's answer: a JSON object whose `html` is the post
/// as a `blockquote` (the text in a `p`, then the author and a link to the
/// post whose words are the date). `None` when it is not that, or is about
/// a different post than the one asked for.
pub fn parse_embed(body: &str, wanted: &PostRef) -> Option<Parsed> {
    let answer: serde_json::Value = serde_json::from_str(body).ok()?;
    let html = answer.get("html")?.as_str()?;
    let fragment = Html::parse_fragment(html);
    let quote = fragment.select(&sel("blockquote")).next()?;
    let s = Selectors::new(false);

    // The post's own address: the link the quote ends with, or the `url`
    // given beside it.
    let own_link = quote
        .select(&s.anchors)
        .filter_map(|a| Some((a, status_link(a.value().attr("href")?)?)))
        .filter(|(_, (_, id))| *id == wanted.id)
        .last();
    let (handle, time_text) = match own_link {
        Some((anchor, (handle, _))) => (handle, Some(inline_text(anchor))),
        None => {
            let (handle, _) = answer
                .get("url")
                .and_then(serde_json::Value::as_str)
                .and_then(status_link)
                .filter(|(_, id)| *id == wanted.id)?;
            (handle, None)
        }
    };

    let mut post = Post {
        id: Some(wanted.id.clone()),
        url: Some(format!("{CANONICAL_BASE}/{handle}/status/{}", wanted.id)),
        author_name: answer
            .get("author_name")
            .and_then(serde_json::Value::as_str)
            .map(collapse_ws)
            .filter(|name| !name.is_empty()),
        author_handle: Some(handle),
        // The service gives the day only; the id gives the moment.
        created_at: time_from_id(&wanted.id),
        time_text: time_text.filter(|t| !t.is_empty()),
        ..Post::default()
    };
    let text = quote.select(&sel("p")).next()?;
    let (plain, markdown) = post_text(text, &mut post.links);
    post.text = plain;
    post.markdown = markdown;
    post.lang = language(text);

    Some(Parsed {
        source: Source::Embed,
        post,
        context: Vec::new(),
        replies: Vec::new(),
        logged_out: true,
        replies_error: None,
        more_replies: false,
    })
}

/// What a page without a readable post is, going by what it says. `None`
/// when it says nothing this recognises.
pub fn classify_page(html: &str, final_url: &Url) -> Option<(Status, String)> {
    if is_login_address(final_url) {
        return Some((
            Status::LoginRequired,
            "x.com sent the browser to its login page".into(),
        ));
    }
    let doc = Html::parse_document(html);
    let body = doc
        .select(&sel("body"))
        .next()
        .map(|b| b.text().collect::<String>())
        .unwrap_or_default();
    let said = collapse_ws(&body)
        .to_lowercase()
        .replace(['\u{2019}', '\u{2018}'], "'");
    let has = |needle: &str| said.contains(needle);

    if has("this page doesn't exist") || has("this account doesn't exist") {
        return Some((
            Status::NotFound,
            "x.com says this page does not exist".into(),
        ));
    }
    if has("this post is unavailable")
        || has("this post was deleted")
        || has("this post is from an account that no longer exists")
        || has("this post is from a suspended account")
        || has("account suspended")
    {
        return Some((
            Status::NotFound,
            "x.com says this post is not available (deleted, or its account is gone)".into(),
        ));
    }
    if has("these posts are protected") || has("this account's posts are protected") {
        return Some((
            Status::Blocked,
            "the account's posts are protected: only followers it approved can read them".into(),
        ));
    }
    if has("age-restricted") || has("log in to view") || has("sign in to view") {
        return Some((
            Status::LoginRequired,
            "x.com shows this post only to logged-in accounts".into(),
        ));
    }
    if has("rate limit exceeded") || has("you are rate limited") {
        return Some((Status::Blocked, "x.com says to slow down".into()));
    }
    if has("something went wrong") {
        return Some((
            Status::Error,
            "x.com showed an error page (\"Something went wrong\"); try again later".into(),
        ));
    }
    None
}

fn who(p: &Post) -> String {
    match (&p.author_name, &p.author_handle) {
        (Some(name), Some(handle)) => format!("{name} (@{handle})"),
        (None, Some(handle)) => format!("@{handle}"),
        (Some(name), None) => name.clone(),
        (None, None) => "unknown author".to_string(),
    }
}

fn plural(n: u64, one: &str, many: &str) -> String {
    format!("{} {}", count(n), if n == 1 { one } else { many })
}

/// "2024-03-21 14:52 UTC · 130 replies · 54 reposts · 5,244 likes".
fn facts(p: &Post, link_time: bool) -> String {
    let mut parts: Vec<String> = Vec::new();
    let time = p
        .created_at
        .as_deref()
        .and_then(short_time)
        .or_else(|| p.time_text.clone());
    if let Some(time) = time {
        parts.push(match (&p.url, link_time) {
            (Some(url), true) => format!("[{time}]({url})"),
            _ => time,
        });
    }
    let m = &p.metrics;
    if let Some(n) = m.replies {
        parts.push(plural(n, "reply", "replies"));
    }
    if let Some(n) = m.reposts {
        parts.push(plural(n, "repost", "reposts"));
    }
    if let Some(n) = m.likes {
        parts.push(plural(n, "like", "likes"));
    }
    if let Some(n) = m.bookmarks {
        parts.push(plural(n, "bookmark", "bookmarks"));
    }
    if let Some(n) = m.views {
        parts.push(plural(n, "view", "views"));
    }
    parts.join(" · ")
}

fn media_line(p: &Post, markdown: bool) -> Option<String> {
    if p.media.is_empty() {
        return None;
    }
    let items: Vec<String> = p
        .media
        .iter()
        .map(|m| {
            let label = match &m.alt {
                Some(alt) => format!("{} ({alt})", m.kind),
                None => m.kind.clone(),
            };
            match (&m.url, markdown) {
                (Some(url), true) => format!("[{label}]({url})"),
                (Some(url), false) => format!("{label} {url}"),
                (None, _) => label,
            }
        })
        .collect();
    Some(format!("Media: {}", items.join(", ")))
}

fn indent(text: &str, prefix: &str) -> String {
    text.lines()
        .map(|l| {
            if l.trim().is_empty() {
                String::new()
            } else {
                format!("{prefix}{l}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The body of a post under its heading line: text, quoted text, media.
fn body(p: &Post, markdown: bool) -> String {
    let mut parts: Vec<String> = Vec::new();
    let text = if markdown { &p.markdown } else { &p.text };
    if !text.is_empty() {
        parts.push(text.clone());
    }
    if let Some(quoted) = &p.quoted_text {
        parts.push(if markdown {
            format!("Quoting:\n{}", indent(quoted, "> "))
        } else {
            format!("Quoting: {quoted}")
        });
    }
    if let Some(media) = media_line(p, markdown) {
        parts.push(media);
    }
    parts.join("\n\n")
}

fn list_markdown(posts: &[Post]) -> String {
    posts
        .iter()
        .map(|p| {
            let facts = facts(p, true);
            let head = if facts.is_empty() {
                format!("- **{}**", who(p))
            } else {
                format!("- **{}** · {facts}", who(p))
            };
            let body = body(p, true);
            if body.is_empty() {
                head
            } else {
                format!("{head}\n{}", indent(&body, "  "))
            }
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn list_text(posts: &[Post]) -> String {
    posts
        .iter()
        .map(|p| {
            let facts = facts(p, false);
            let head = if facts.is_empty() {
                who(p)
            } else {
                format!("{} · {facts}", who(p))
            };
            let body = body(p, false);
            if body.is_empty() {
                head
            } else {
                format!("{head}\n{body}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn clip(text: &str, max: usize) -> String {
    let flat = collapse_ws(text);
    if flat.chars().count() <= max {
        flat
    } else {
        let cut: String = flat.chars().take(max).collect();
        format!("{}…", cut.trim_end())
    }
}

/// A reply in `data.replies`: a post, with what most readers look for by
/// plain names. What is not known is null.
fn reply_json(p: &Post) -> serde_json::Value {
    let mut v = json!(p);
    if let Some(v) = v.as_object_mut() {
        v.insert("parent_id".into(), json!(p.parent_id));
        v.insert("author".into(), json!(p.author_handle));
        v.insert("likes".into(), json!(p.metrics.likes));
        v.insert("views".into(), json!(p.metrics.views));
        if p.text_missing {
            v.insert("text".into(), json!(null));
        }
    }
    v
}

/// Turn what a post's page showed into the parts of a result.
pub fn render(parsed: &Parsed) -> Rendered {
    let post = &parsed.post;
    let heading = format!("Post by {}", who(post));
    let facts_md = facts(post, false);
    let shown = parsed.replies.len();
    let (direct, nested) = parsed.direct_and_nested();

    let mut md: Vec<String> = vec![format!("# {heading}")];
    let mut txt: Vec<String> = vec![heading.clone()];
    if !facts_md.is_empty() {
        md.push(facts_md.clone());
        // In plain text the facts sit right under the heading.
        if let Some(first) = txt.last_mut() {
            first.push('\n');
            first.push_str(&facts_md);
        }
    }
    if !parsed.context.is_empty() {
        md.push(format!(
            "## In reply to\n\n{}",
            list_markdown(&parsed.context)
        ));
        txt.push(format!("In reply to\n\n{}", list_text(&parsed.context)));
        md.push("## The post".to_string());
        txt.push("The post".to_string());
    }
    let body_md = body(post, true);
    if !body_md.is_empty() {
        md.push(body_md);
    }
    let body_txt = body(post, false);
    if !body_txt.is_empty() {
        txt.push(body_txt);
    }
    if shown > 0 {
        let title = match post.metrics.replies {
            Some(total) if total > direct as u64 => {
                format!(
                    "Replies ({} of {} shown)",
                    count(direct as u64),
                    count(total)
                )
            }
            _ => format!("Replies ({})", count(shown as u64)),
        };
        md.push(format!("## {title}\n\n{}", list_markdown(&parsed.replies)));
        txt.push(format!("{title}\n\n{}", list_text(&parsed.replies)));
    }

    let mut links = LinkSet::new();
    if let Some(url) = &post.url {
        links.add(url, &heading);
    }
    for p in parsed
        .context
        .iter()
        .chain(std::iter::once(post))
        .chain(parsed.replies.iter())
    {
        for (url, words) in &p.links {
            links.add(url, words);
        }
        for m in &p.media {
            if let Some(url) = &m.url {
                links.add(url, &m.kind);
            }
        }
    }
    for p in parsed.context.iter().chain(parsed.replies.iter()) {
        if let Some(url) = &p.url {
            links.add(url, &format!("Post by {}", who(p)));
        }
    }

    let mut data = Map::new();
    data.insert("kind".into(), json!("post"));
    data.insert("post".into(), json!(post));
    data.insert("context".into(), json!(parsed.context));
    // "None were found" is not the same as "there are none".
    let unknown = parsed.replies_error == Some(LAYOUT_CHANGED)
        && shown == 0
        && post.metrics.replies != Some(0);
    let replies: Vec<serde_json::Value> = parsed.replies.iter().map(reply_json).collect();
    data.insert(
        "replies".into(),
        if unknown { json!(null) } else { json!(replies) },
    );
    data.insert("replies_error".into(), json!(parsed.replies_error));
    data.insert(
        "reply_stats".into(),
        json!({"shown": direct, "nested": nested, "total": post.metrics.replies}),
    );
    data.insert("logged_in".into(), json!(!parsed.logged_out));
    data.insert("source".into(), json!(parsed.source.as_str()));

    let mut warnings: Vec<String> = Vec::new();
    match parsed.source {
        Source::Page | Source::TweetDetail => {
            let what = match parsed.source {
                Source::TweetDetail => "the data the page loads for itself",
                _ => "the page as rendered",
            };
            warnings.push(format!(
                "x_best_effort: read from {what}, which x.com changes without notice"
            ));
            if parsed.replies_error == Some(LAYOUT_CHANGED) {
                warnings.push(
                    match parsed.source {
                        Source::TweetDetail => {
                            "x_layout_changed: the text of some replies was not where scrapr \
                             expects it"
                        }
                        _ => {
                            "x_layout_changed: the page did not load its replies in a form \
                             scrapr knows, so only what it showed was read"
                        }
                    }
                    .to_string(),
                );
            }
            if parsed.logged_out {
                warnings.push(
                    "x_logged_out: read without a login; x.com shows visitors only some of \
                     the replies"
                        .to_string(),
                );
            }
            let answers = match nested {
                0 => String::new(),
                n => format!(", plus {} nested", count(n as u64)),
            };
            match post.metrics.replies {
                Some(total) if total > direct as u64 => warnings.push(format!(
                    "x_replies_partial: {} of {} replies are included{answers}",
                    count(direct as u64),
                    count(total)
                )),
                _ if parsed.more_replies => warnings.push(format!(
                    "x_replies_partial: {} replies are included{answers}; x.com has more",
                    count(direct as u64)
                )),
                _ => {}
            }
            if post.metrics.is_empty() {
                warnings.push(
                    "x_no_counts: the reply, repost and like counts were not found on the page"
                        .to_string(),
                );
            }
        }
        Source::Embed => warnings.push(
            "x_embed_only: this is the post as X's public embed service gives it: text, \
             author and date, without counts, media or replies"
                .to_string(),
        ),
    }

    let title = if post.text.is_empty() {
        format!("{} on X", who(post))
    } else {
        format!(
            "{} on X: \"{}\"",
            who(post),
            clip(&post.text, TITLE_TEXT_CHARS)
        )
    };
    Rendered {
        title: Some(title),
        text: txt.join("\n\n"),
        markdown: md.join("\n\n"),
        links: links.into_links(),
        data,
        warnings,
        canonical_url: post.url.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    fn named(handle: &str, id: &str) -> Option<PostRef> {
        Some(PostRef {
            handle: Some(handle.to_string()),
            id: id.to_string(),
        })
    }

    #[test]
    fn the_embed_service_is_asked_for_the_post_by_its_x_com_address() {
        let wanted = named("some_user", "20").unwrap();
        let url = embed_request_url("https://publish.x.com/oembed", &wanted).unwrap();
        assert_eq!(
            url.as_str(),
            "https://publish.x.com/oembed?url=https%3A%2F%2Fx.com%2Fsome_user%2Fstatus%2F20\
             &omit_script=true&hide_thread=true&lang=en"
        );
        let anonymous = PostRef {
            handle: None,
            id: "20".into(),
        };
        let url = embed_request_url("http://127.0.0.1:9/oembed", &anonymous).unwrap();
        assert!(
            url.as_str()
                .contains("url=https%3A%2F%2Fx.com%2Fi%2Fstatus%2F20"),
            "{url}"
        );
        assert!(embed_request_url("nonsense", &wanted).is_none());
    }

    /// The answer of X's embed service for a post of two lines with a link,
    /// in the form it had on 2026-12-20.
    fn embed_answer(id: &str, date: &str) -> String {
        json!({
            "url": format!("https://x.com/some_user/status/{id}"),
            "author_name": "Some  User",
            "author_url": "https://x.com/some_user",
            "html": format!(
                "<blockquote class=\"twitter-tweet\"><p lang=\"en\" dir=\"ltr\">First line<br>\
                 second line &amp; a <a href=\"https://t.co/abc\">https://t.co/abc</a> for \
                 <a href=\"https://twitter.com/other_user?ref_src=twsrc%5Etfw\">@other_user</a>\
                 </p>&mdash; Some User (@some_user) <a \
                 href=\"https://x.com/some_user/status/{id}?ref_src=twsrc%5Etfw\">{date}</a>\
                 </blockquote>\n\n"
            ),
            "provider_name": "X",
            "type": "rich",
            "version": "1.0"
        })
        .to_string()
    }

    #[test]
    fn a_post_is_read_from_the_embed_service() {
        let id = "1770825760162353449";
        let wanted = PostRef {
            handle: None,
            id: id.into(),
        };
        let parsed = parse_embed(&embed_answer(id, "March 21, 2024"), &wanted).unwrap();
        assert_eq!(parsed.source, Source::Embed);
        assert!(parsed.logged_out);
        assert!(parsed.context.is_empty() && parsed.replies.is_empty());
        let post = &parsed.post;
        assert_eq!(post.id.as_deref(), Some(id));
        // The author is whoever the service says, not what the address said.
        assert_eq!(post.author_handle.as_deref(), Some("some_user"));
        assert_eq!(post.author_name.as_deref(), Some("Some User"));
        assert_eq!(
            post.url.as_deref(),
            Some("https://x.com/some_user/status/1770825760162353449")
        );
        assert_eq!(
            post.text,
            "First line\nsecond line & a https://t.co/abc for @other_user"
        );
        assert_eq!(
            post.markdown,
            "First line\nsecond line & a [https://t.co/abc](https://t.co/abc) for @other_user"
        );
        assert_eq!(
            post.links,
            [(
                "https://t.co/abc".to_string(),
                "https://t.co/abc".to_string()
            )]
        );
        assert_eq!(post.lang.as_deref(), Some("en"));
        // The day as the service words it, the moment from the id.
        assert_eq!(post.time_text.as_deref(), Some("March 21, 2024"));
        assert_eq!(post.created_at.as_deref(), Some("2024-03-21T14:52:16Z"));
        assert!(post.metrics.is_empty() && post.media.is_empty());

        let r = render(&parsed);
        assert_eq!(
            r.title.as_deref(),
            Some(
                "Some User (@some_user) on X: \"First line second line & a https://t.co/abc \
                 for @other_user\""
            )
        );
        assert_eq!(
            r.markdown,
            "# Post by Some User (@some_user)\n\n2024-03-21 14:52 UTC\n\nFirst line\nsecond \
             line & a [https://t.co/abc](https://t.co/abc) for @other_user"
        );
        assert_eq!(r.data["source"], "embed");
        assert_eq!(r.data["logged_in"], false);
        assert_eq!(
            r.data["reply_stats"],
            json!({"shown": 0, "nested": 0, "total": null})
        );
        // It says what it is, and nothing about a page it never saw.
        assert_eq!(r.warnings.len(), 1, "{:?}", r.warnings);
        assert!(
            r.warnings[0].starts_with("x_embed_only:"),
            "{:?}",
            r.warnings
        );

        // An id from before ids carried a time: only the day is known.
        let old = PostRef {
            handle: Some("some_user".into()),
            id: "20".into(),
        };
        let parsed = parse_embed(&embed_answer("20", "March 21, 2006"), &old).unwrap();
        assert_eq!(parsed.post.created_at, None);
        assert_eq!(parsed.post.time_text.as_deref(), Some("March 21, 2006"));
        assert!(
            render(&parsed).markdown.contains("\n\nMarch 21, 2006\n\n"),
            "{}",
            render(&parsed).markdown
        );
    }

    #[test]
    fn an_embed_answer_that_is_not_the_post_is_not_used() {
        let wanted = named("some_user", "1770825760162353449").unwrap();
        // About a different post.
        assert!(parse_embed(&embed_answer("20", "March 21, 2006"), &wanted).is_none());
        // Not JSON, no `html`, no quote, no text.
        for bad in [
            "<html>Not found</html>",
            "{}",
            r#"{"html": 5}"#,
            r#"{"html": "<p>loose words</p>", "url": "https://x.com/some_user/status/1770825760162353449"}"#,
            r#"{"html": "<blockquote>no paragraph</blockquote>", "url": "https://x.com/some_user/status/1770825760162353449"}"#,
            r#"{"errors": [{"message": "Sorry, you are not authorized to see this status."}]}"#,
        ] {
            assert!(parse_embed(bad, &wanted).is_none(), "{bad}");
        }
        // Without the closing link the address beside the quote will do.
        let bare = json!({
            "url": "https://twitter.com/some_user/status/1770825760162353449",
            "html": "<blockquote><p lang=\"zxx\" dir=\"ltr\"><a href=\"https://t.co/p\">pic.twitter.com/p</a></p></blockquote>"
        })
        .to_string();
        let parsed = parse_embed(&bare, &wanted).unwrap();
        assert_eq!(parsed.post.author_handle.as_deref(), Some("some_user"));
        assert_eq!(parsed.post.author_name, None);
        assert_eq!(parsed.post.time_text, None);
        assert_eq!(parsed.post.lang, None, "`zxx` is no language");
        assert_eq!(parsed.post.text, "pic.twitter.com/p");
    }

    #[test]
    fn post_addresses_are_recognised() {
        assert_eq!(
            post_ref(&u("https://x.com/some_user/status/1770825760162353449")),
            named("some_user", "1770825760162353449")
        );
        for same in [
            "https://twitter.com/some_user/status/20",
            "https://www.twitter.com/some_user/status/20?s=20&t=abc",
            "https://mobile.twitter.com/some_user/status/20/photo/1",
            "https://x.com/some_user/statuses/20",
            "http://X.com/some_user/status/20/",
        ] {
            assert_eq!(post_ref(&u(same)), named("some_user", "20"), "{same}");
        }
        for anonymous in ["https://x.com/i/status/20", "https://x.com/i/web/status/20"] {
            assert_eq!(
                post_ref(&u(anonymous)),
                Some(PostRef {
                    handle: None,
                    id: "20".into()
                }),
                "{anonymous}"
            );
        }
        for other in [
            "https://x.com/some_user",
            "https://x.com/home",
            "https://x.com/search?q=rust",
            "https://x.com/some_user/status/not-a-number",
            "https://x.com/a_handle_that_is_far_too_long/status/20",
            "https://x.com/i/flow/login",
            "https://example.com/some_user/status/20",
            "https://notx.com/some_user/status/20",
            "https://x.com.evil.example/some_user/status/20",
        ] {
            assert_eq!(post_ref(&u(other)), None, "{other}");
        }
    }

    #[test]
    fn a_post_ref_builds_its_page_address() {
        let post = named("some_user", "20").unwrap();
        assert_eq!(
            post.page_url("https://x.com").unwrap().as_str(),
            "https://x.com/some_user/status/20"
        );
        assert_eq!(
            post.page_url("http://127.0.0.1:8080/").unwrap().as_str(),
            "http://127.0.0.1:8080/some_user/status/20"
        );
        let anonymous = PostRef {
            handle: None,
            id: "20".into(),
        };
        assert_eq!(anonymous.path(), "/i/status/20");
    }

    #[test]
    fn the_time_of_a_post_is_in_its_id() {
        assert_eq!(
            time_from_id("1770825760162353449").as_deref(),
            Some("2024-03-21T14:52:16Z")
        );
        // The first posts were numbered one by one.
        assert_eq!(time_from_id("20"), None);
        assert_eq!(time_from_id("29700859247"), None);
        assert_eq!(time_from_id("not a number"), None);
        // Not a time that has happened yet.
        assert_eq!(time_from_id("18446744073709551615"), None);
    }

    #[test]
    fn only_a_posts_own_address_counts_as_its_link() {
        assert_eq!(
            status_link("/some_user/status/20"),
            Some(("some_user".into(), "20".into()))
        );
        assert_eq!(
            status_link("https://x.com/some_user/status/20?ref=a"),
            Some(("some_user".into(), "20".into()))
        );
        for other in [
            "/some_user/status/20/photo/1",
            "/some_user/status/20/analytics",
            "/some_user",
            "/i/status/20",
            "https://example.com/some_user/status/20",
            "some_user/status/20",
        ] {
            assert_eq!(status_link(other), None, "{other}");
        }
    }

    #[test]
    fn counts_are_read_from_screen_reader_labels() {
        let mut m = Metrics::default();
        read_metrics(
            "19257 replies, 133288 reposts, 326919 likes, 25485 bookmarks",
            &mut m,
        );
        assert_eq!(
            m,
            Metrics {
                replies: Some(19257),
                reposts: Some(133288),
                likes: Some(326919),
                bookmarks: Some(25485),
                views: None,
            }
        );
        // The first mention wins; a later label fills in what is missing.
        read_metrics("469,029 views. View post analytics", &mut m);
        read_metrics("7 Replies. Reply", &mut m);
        assert_eq!(m.views, Some(469_029));
        assert_eq!(m.replies, Some(19257));

        let mut one = Metrics::default();
        read_metrics("1 Reply. Reply", &mut one);
        read_metrics("1 Like. Like", &mut one);
        read_metrics("Bookmark", &mut one);
        read_metrics("More", &mut one);
        assert_eq!(
            one,
            Metrics {
                replies: Some(1),
                likes: Some(1),
                ..Metrics::default()
            }
        );
    }

    #[test]
    fn login_addresses_are_recognised() {
        for login in [
            "https://x.com/i/flow/login",
            "https://x.com/i/flow/login?redirect_after_login=%2Fa%2Fstatus%2F1",
            "https://x.com/login",
            "https://x.com/i/jf/onboarding/web?mode=login&redirect_after_login=%2Fa",
            "http://127.0.0.1:9/anything?mode=login",
        ] {
            assert!(is_login_address(&u(login)), "{login}");
        }
        for other in [
            "https://x.com/some_user/status/20",
            "https://x.com/login_fan/status/20",
            "https://x.com/home",
        ] {
            assert!(!is_login_address(&u(other)), "{other}");
        }
    }

    #[test]
    fn pages_without_a_post_are_classified_by_what_they_say() {
        let page =
            |words: &str| format!("<html><body><main><div>{words}</div></main></body></html>");
        let at = u("https://x.com/some_user/status/20");
        let status = |words: &str| classify_page(&page(words), &at).map(|(s, _)| s);
        assert_eq!(
            status("Hmm...this page doesn\u{2019}t exist. Try searching for something else."),
            Some(Status::NotFound)
        );
        assert_eq!(status("This Post is unavailable."), Some(Status::NotFound));
        assert_eq!(status("These posts are protected"), Some(Status::Blocked));
        assert_eq!(
            status("Something went wrong. Try reloading."),
            Some(Status::Error)
        );
        assert_eq!(status("A page about something else"), None);
        assert_eq!(
            classify_page(&page("anything"), &u("https://x.com/i/flow/login")).map(|(s, _)| s),
            Some(Status::LoginRequired)
        );
    }

    #[test]
    fn text_keeps_line_breaks_emoji_and_outside_links() {
        let html = concat!(
            r#"<article><a href="/some_user/status/1770825760162353449">Mar 21, 2024</a>"#,
            r#"<div dir="auto" lang="en"><span>First line</span><br><span>second   line "#,
            r#"<img alt="🙂" src="https://abs-0.twimg.com/emoji/v2/svg/1f642.svg"> with </span>"#,
            r#"<a href="/other_user">@other_user</a> and "#,
            r#"<a href="/hashtag/rust?src=hashtag_click">#rust</a>"#,
            "<span>\n\n\nthird line </span>",
            r#"<a href="https://t.co/abc123">example.org/page…</a></div></article>"#,
        );
        let parsed =
            parse_page(html, &named("some_user", "1770825760162353449").unwrap()).expect("a post");
        assert_eq!(
            parsed.post.text,
            "First line\nsecond line 🙂 with @other_user and #rust\n\nthird line example.org/page…"
        );
        assert_eq!(
            parsed.post.markdown,
            "First line\nsecond line 🙂 with @other_user and #rust\n\nthird line \
             [example.org/page…](https://t.co/abc123)"
        );
        assert_eq!(
            parsed.post.links,
            [(
                "https://t.co/abc123".to_string(),
                "example.org/page…".to_string()
            )]
        );
    }

    #[test]
    fn a_page_without_the_wanted_post_is_not_read_as_it() {
        // Other people's posts, none of them the one asked for.
        let html = r#"<main><article><a href="/a_user/status/111">1h</a>
            <div dir="auto" lang="en">One</div></article>
            <article><a href="/b_user/status/222">2h</a>
            <div dir="auto" lang="en">Two</div></article></main>"#;
        assert_eq!(parse_page(html, &named("some_user", "20").unwrap()), None);
        assert_eq!(
            parse_page("<html><body></body></html>", &named("a", "1").unwrap()),
            None
        );
    }
}
