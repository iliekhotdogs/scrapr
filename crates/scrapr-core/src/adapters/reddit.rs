//! Reddit adapter: threads, listings (subreddit, user, search) and wiki
//! pages from Reddit's JSON view, as structured data.
//!
//! This file is the pure part: turning a Reddit URL into a JSON request,
//! reading the JSON, and rendering it. The fetching (public JSON first,
//! then the user's own saved session) lives in `reddit_fetch.rs`.

use super::{LinkSet, Rendered};
use crate::result::Status;
use serde::Serialize;
use serde_json::{Map, Value, json};
use url::Url;

/// The address used when citing Reddit content.
pub const CANONICAL_BASE: &str = "https://www.reddit.com";
const LISTING_EXCERPT_CHARS: usize = 300;

/// Is this one of Reddit's page hosts? (Media hosts like `i.redd.it` are
/// not: they serve files, not pages.)
pub fn is_reddit_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    let h = h.trim_end_matches('.');
    matches!(
        h,
        "reddit.com"
            | "www.reddit.com"
            | "old.reddit.com"
            | "new.reddit.com"
            | "np.reddit.com"
            | "m.reddit.com"
            | "sh.reddit.com"
            | "redd.it"
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanKind {
    Thread,
    Listing,
    Wiki,
    /// A share link (`/r/x/s/token`) that has to be resolved first.
    Share,
}

/// What to ask Reddit for, derived from a URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub kind: PlanKind,
    /// Path without a trailing slash or `.json` (empty for the front page).
    pub path: String,
    /// Query parameters to send, `raw_json=1` included.
    pub query: Vec<(String, String)>,
}

impl Plan {
    /// Ask for `n` comments (thread) or items (listing), up to Reddit's
    /// own maximum.
    pub fn set_limit(&mut self, n: u32) {
        let max = match self.kind {
            PlanKind::Thread => MAX_THREAD_LIMIT,
            PlanKind::Listing => MAX_LISTING_LIMIT,
            PlanKind::Wiki | PlanKind::Share => return,
        };
        let value = n.clamp(1, max).to_string();
        match self.query.iter_mut().find(|(k, _)| k == "limit") {
            Some((_, v)) => *v = value,
            None => self.query.insert(0, ("limit".into(), value)),
        }
    }

    /// The JSON view of this page under `base` (e.g. `https://www.reddit.com`).
    pub fn json_url(&self, base: &str) -> Option<Url> {
        let mut url = Url::parse(&format!(
            "{}{}/.json",
            base.trim_end_matches('/'),
            self.path
        ))
        .ok()?;
        url.query_pairs_mut().extend_pairs(self.query.iter());
        Some(url)
    }

    /// The human page under `base`, for the HTML fallback and for citing.
    pub fn page_url(&self, base: &str) -> Option<Url> {
        let mut url = Url::parse(&format!("{}{}/", base.trim_end_matches('/'), self.path)).ok()?;
        let shown: Vec<&(String, String)> = self
            .query
            .iter()
            .filter(|(k, _)| k != "raw_json" && k != "limit")
            .collect();
        if !shown.is_empty() {
            url.query_pairs_mut().extend_pairs(shown);
        }
        Some(url)
    }
}

const THREAD_PARAMS: &[&str] = &["sort", "context", "depth"];
const LISTING_PARAMS: &[&str] = &[
    "t",
    "sort",
    "after",
    "before",
    "count",
    "q",
    "restrict_sr",
    "type",
    "include_over_18",
    "show",
];
const LISTING_SORTS: &[&str] = &["hot", "new", "top", "rising", "controversial", "best"];
const USER_TABS: &[&str] = &[
    "overview",
    "submitted",
    "comments",
    "gilded",
    "upvoted",
    "downvoted",
    "hidden",
    "saved",
];

fn is_id(s: &str) -> bool {
    !s.is_empty() && s.len() <= 12 && s.chars().all(|c| c.is_ascii_alphanumeric())
}

fn is_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '+' | '.'))
}

/// Reddit's own maximum for the comments of a thread.
pub const MAX_THREAD_LIMIT: u32 = 500;
/// Reddit's own maximum for the items of a listing.
pub const MAX_LISTING_LIMIT: u32 = 100;

/// Turn a Reddit URL into a request plan, or `None` when the URL is not
/// something the adapter understands (it is then fetched as a normal page).
///
/// `comment_limit` and `listing_limit` are how many comments (threads) or
/// items (listings) to ask for when the URL does not say; a `limit` in the
/// URL wins, up to Reddit's own maximum.
pub fn plan(url: &Url, comment_limit: u32, listing_limit: u32) -> Option<Plan> {
    let host = url.host_str()?.to_ascii_lowercase();
    if !is_reddit_host(&host) {
        return None;
    }
    let short_link = host.trim_end_matches('.') == "redd.it";
    plan_on_reddit(url, short_link, comment_limit, listing_limit)
}

/// Like [`plan`], for an address already known to be Reddit's: where one of
/// Reddit's own redirects ended up. Only the path and query are looked at.
pub fn plan_for_landing(url: &Url, comment_limit: u32, listing_limit: u32) -> Option<Plan> {
    plan_on_reddit(url, false, comment_limit, listing_limit)
}

fn plan_on_reddit(
    url: &Url,
    short_link: bool,
    comment_limit: u32,
    listing_limit: u32,
) -> Option<Plan> {
    let raw_path = url.path().trim_end_matches('/');
    let raw_path = raw_path.strip_suffix(".json").unwrap_or(raw_path);
    let raw_path = raw_path.trim_end_matches('/');
    let segs: Vec<&str> = raw_path.split('/').filter(|s| !s.is_empty()).collect();

    let (kind, path) = if short_link {
        match segs.as_slice() {
            [id] if is_id(id) => (PlanKind::Thread, format!("/comments/{id}")),
            _ => return None,
        }
    } else {
        classify_path(&segs)?
    };

    let wanted: &[&str] = match kind {
        PlanKind::Thread => THREAD_PARAMS,
        PlanKind::Listing => LISTING_PARAMS,
        PlanKind::Wiki | PlanKind::Share => &[],
    };
    let mut query: Vec<(String, String)> = Vec::new();
    let mut url_limit: Option<u32> = None;
    for (k, v) in url.query_pairs() {
        if k == "limit" {
            url_limit = v.parse().ok();
        } else if wanted.contains(&k.as_ref()) && !v.is_empty() && v.len() <= 512 {
            query.push((k.into_owned(), v.into_owned()));
        }
    }
    let limit = match kind {
        PlanKind::Thread => Some(
            url_limit
                .unwrap_or(comment_limit)
                .clamp(1, MAX_THREAD_LIMIT),
        ),
        PlanKind::Listing => Some(
            url_limit
                .unwrap_or(listing_limit)
                .clamp(1, MAX_LISTING_LIMIT),
        ),
        PlanKind::Wiki | PlanKind::Share => None,
    };
    if let Some(limit) = limit {
        query.push(("limit".into(), limit.to_string()));
    }
    query.push(("raw_json".into(), "1".into()));
    Some(Plan { kind, path, query })
}

fn classify_path(segs: &[&str]) -> Option<(PlanKind, String)> {
    let join = |parts: &[&str]| format!("/{}", parts.join("/"));
    match segs {
        // Front page and its sorts.
        [] => Some((PlanKind::Listing, String::new())),
        [sort] if LISTING_SORTS.contains(sort) => Some((PlanKind::Listing, join(segs))),
        ["search"] => Some((PlanKind::Listing, join(segs))),

        // Threads.
        ["comments", id] | ["comments", id, _] if is_id(id) => Some((PlanKind::Thread, join(segs))),
        ["comments", id, _, comment] if is_id(id) && is_id(comment) => {
            Some((PlanKind::Thread, join(segs)))
        }
        ["gallery", id] if is_id(id) => Some((PlanKind::Thread, format!("/comments/{id}"))),
        ["r", sub, "comments", id] | ["r", sub, "comments", id, _] if is_name(sub) && is_id(id) => {
            Some((PlanKind::Thread, join(segs)))
        }
        ["r", sub, "comments", id, _, comment] if is_name(sub) && is_id(id) && is_id(comment) => {
            Some((PlanKind::Thread, join(segs)))
        }
        ["user" | "u", name, "comments", id] | ["user" | "u", name, "comments", id, _]
            if is_name(name) && is_id(id) =>
        {
            Some((PlanKind::Thread, format!("/comments/{id}")))
        }

        // Share links.
        ["r", sub, "s", token] if is_name(sub) && is_id(token) => {
            Some((PlanKind::Share, join(segs)))
        }
        ["u" | "user", name, "s", token] if is_name(name) && is_id(token) => {
            Some((PlanKind::Share, join(segs)))
        }

        // Subreddits.
        ["r", sub] if is_name(sub) => Some((PlanKind::Listing, join(segs))),
        ["r", sub, sort] if is_name(sub) && LISTING_SORTS.contains(sort) => {
            Some((PlanKind::Listing, join(segs)))
        }
        ["r", sub, "search"] if is_name(sub) => Some((PlanKind::Listing, join(segs))),
        ["r", sub, "wiki"] if is_name(sub) => {
            Some((PlanKind::Wiki, format!("/r/{sub}/wiki/index")))
        }
        ["r", sub, "wiki", rest @ ..]
            if is_name(sub) && !rest.is_empty() && rest.iter().all(|p| is_name(p)) =>
        {
            Some((PlanKind::Wiki, join(segs)))
        }

        // Users (`/u/name` is shorthand for `/user/name`).
        ["user" | "u", name] if is_name(name) => Some((PlanKind::Listing, format!("/user/{name}"))),
        ["user" | "u", name, tab] if is_name(name) && USER_TABS.contains(tab) => {
            Some((PlanKind::Listing, format!("/user/{name}/{tab}")))
        }
        ["user" | "u", name, "m", multi] if is_name(name) && is_name(multi) => {
            Some((PlanKind::Listing, format!("/user/{name}/m/{multi}")))
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------
// Model
// ---------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Post {
    pub id: String,
    pub title: String,
    pub author: String,
    pub subreddit: String,
    pub permalink: String,
    /// Where a link post points; `null` for text posts.
    pub url: Option<String>,
    pub domain: Option<String>,
    pub is_self: bool,
    pub selftext: String,
    pub score: Option<i64>,
    pub upvote_ratio: Option<f64>,
    pub num_comments: Option<u64>,
    pub created_utc: Option<i64>,
    pub created: Option<String>,
    pub edited: Option<String>,
    pub flair: Option<String>,
    pub over_18: bool,
    pub spoiler: bool,
    pub locked: bool,
    pub stickied: bool,
    pub archived: bool,
    /// Why the post was removed, when it was (`moderator`, `deleted`, ...).
    pub removed: Option<String>,
    /// Images and videos attached to the post.
    pub media: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Comment {
    pub id: String,
    /// Fullname of what this replies to (`t3_...` the post, `t1_...` a comment).
    pub parent_id: Option<String>,
    /// 0 for a top-level comment.
    pub depth: u32,
    pub author: String,
    pub body: String,
    /// `null` while Reddit hides the score.
    pub score: Option<i64>,
    pub created_utc: Option<i64>,
    pub created: Option<String>,
    pub edited: Option<String>,
    pub permalink: Option<String>,
    /// Written by the author of the post.
    pub is_submitter: bool,
    pub stickied: bool,
    /// `moderator` or `admin` when posted in that role.
    pub distinguished: Option<String>,
    /// Listings only: where the comment was made.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subreddit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link_title: Option<String>,
}

/// How much of a thread's comment tree came back.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CommentStats {
    pub returned: usize,
    /// Reddit's own count for the post.
    pub total_reported: Option<u64>,
    /// Comments Reddit left out of this response ("load more comments").
    pub not_loaded: u64,
    /// Places where deeper replies exist but were cut off.
    pub continue_threads: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ListingItem {
    Post(Box<Post>),
    Comment(Box<Comment>),
    Subreddit {
        name: String,
        title: String,
        description: String,
        subscribers: Option<u64>,
        url: String,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Parsed {
    Thread {
        post: Box<Post>,
        comments: Vec<Comment>,
        stats: CommentStats,
    },
    Listing {
        items: Vec<ListingItem>,
        after: Option<String>,
        before: Option<String>,
    },
    Wiki {
        content: String,
        revised: Option<String>,
        revised_by: Option<String>,
    },
}

fn s(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|x| !x.is_empty())
}

fn b(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn i(v: &Value, key: &str) -> Option<i64> {
    let x = v.get(key)?;
    x.as_i64().or_else(|| x.as_f64().map(|f| f as i64))
}

/// Unix seconds as an RFC 3339 UTC timestamp.
pub fn rfc3339(secs: i64) -> Option<String> {
    chrono::DateTime::<chrono::Utc>::from_timestamp(secs, 0)
        .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

fn short_time(secs: Option<i64>) -> Option<String> {
    chrono::DateTime::<chrono::Utc>::from_timestamp(secs?, 0)
        .map(|d| d.format("%Y-%m-%d %H:%M UTC").to_string())
}

/// `edited` is `false` or a unix timestamp.
fn edited(v: &Value) -> Option<String> {
    i(v, "edited").filter(|t| *t > 0).and_then(rfc3339)
}

fn absolute(permalink: &str) -> String {
    if permalink.starts_with("http://") || permalink.starts_with("https://") {
        permalink.to_string()
    } else {
        format!("{CANONICAL_BASE}{permalink}")
    }
}

fn post_from(d: &Value) -> Post {
    let is_self = b(d, "is_self");
    let permalink = s(d, "permalink").map(|p| absolute(&p)).unwrap_or_default();
    let mut media: Vec<String> = Vec::new();
    if let Some(video) = d
        .pointer("/media/reddit_video/fallback_url")
        .or_else(|| d.pointer("/secure_media/reddit_video/fallback_url"))
        .and_then(Value::as_str)
    {
        media.push(video.to_string());
    }
    // Galleries: media_metadata maps an id to its largest rendition.
    if let Some(items) = d.pointer("/gallery_data/items").and_then(Value::as_array) {
        for item in items {
            let Some(id) = item.get("media_id").and_then(Value::as_str) else {
                continue;
            };
            if let Some(u) = d
                .pointer(&format!("/media_metadata/{id}/s/u"))
                .or_else(|| d.pointer(&format!("/media_metadata/{id}/s/gif")))
                .and_then(Value::as_str)
            {
                media.push(u.to_string());
            }
        }
    }
    let created_utc = i(d, "created_utc");
    Post {
        id: s(d, "id").unwrap_or_default(),
        title: s(d, "title").unwrap_or_default(),
        author: s(d, "author").unwrap_or_else(|| "[deleted]".into()),
        subreddit: s(d, "subreddit").unwrap_or_default(),
        url: if is_self {
            None
        } else {
            s(d, "url_overridden_by_dest").or_else(|| s(d, "url"))
        },
        domain: if is_self { None } else { s(d, "domain") },
        is_self,
        selftext: s(d, "selftext").unwrap_or_default(),
        score: i(d, "score"),
        upvote_ratio: d.get("upvote_ratio").and_then(Value::as_f64),
        num_comments: d.get("num_comments").and_then(Value::as_u64),
        created_utc,
        created: created_utc.and_then(rfc3339),
        edited: edited(d),
        flair: s(d, "link_flair_text"),
        over_18: b(d, "over_18"),
        spoiler: b(d, "spoiler"),
        locked: b(d, "locked"),
        stickied: b(d, "stickied"),
        archived: b(d, "archived"),
        removed: s(d, "removed_by_category"),
        media,
        permalink,
    }
}

fn comment_from(d: &Value, depth: u32) -> Comment {
    let created_utc = i(d, "created_utc");
    Comment {
        id: s(d, "id").unwrap_or_default(),
        parent_id: s(d, "parent_id"),
        depth,
        author: s(d, "author").unwrap_or_else(|| "[deleted]".into()),
        body: s(d, "body").unwrap_or_default(),
        score: if b(d, "score_hidden") {
            None
        } else {
            i(d, "score")
        },
        created_utc,
        created: created_utc.and_then(rfc3339),
        edited: edited(d),
        permalink: s(d, "permalink").map(|p| absolute(&p)),
        is_submitter: b(d, "is_submitter"),
        stickied: b(d, "stickied"),
        distinguished: s(d, "distinguished"),
        subreddit: None,
        link_title: None,
    }
}

/// Walk a comment listing depth-first, flattening it in reading order.
fn flatten(children: &[Value], depth: u32, out: &mut Vec<Comment>, stats: &mut CommentStats) {
    for child in children {
        let kind = child.get("kind").and_then(Value::as_str).unwrap_or("");
        let Some(d) = child.get("data") else {
            continue;
        };
        match kind {
            "t1" => {
                out.push(comment_from(d, depth));
                if let Some(replies) = d
                    .pointer("/replies/data/children")
                    .and_then(Value::as_array)
                {
                    flatten(replies, depth + 1, out, stats);
                }
            }
            "more" => {
                let count = d.get("count").and_then(Value::as_u64).unwrap_or(0);
                if count == 0 {
                    // "Continue this thread": replies exist, uncounted.
                    stats.continue_threads += 1;
                } else {
                    stats.not_loaded += count;
                }
            }
            _ => {}
        }
    }
}

fn listing_children(v: &Value) -> Option<&Vec<Value>> {
    if v.get("kind").and_then(Value::as_str) != Some("Listing") {
        return None;
    }
    v.pointer("/data/children").and_then(Value::as_array)
}

/// Read a response from Reddit's JSON view. `None` when the JSON is not a
/// shape this adapter knows.
pub fn parse(v: &Value) -> Option<Parsed> {
    // A thread is a pair of listings: the post, then its comments.
    if let Some([first, second]) = v.as_array().map(Vec::as_slice) {
        let post_data = listing_children(first)?
            .iter()
            .find(|c| c.get("kind").and_then(Value::as_str) == Some("t3"))?
            .get("data")?;
        let post = post_from(post_data);
        let mut comments = Vec::new();
        let mut stats = CommentStats {
            total_reported: post.num_comments,
            ..CommentStats::default()
        };
        if let Some(children) = listing_children(second) {
            flatten(children, 0, &mut comments, &mut stats);
        }
        stats.returned = comments.len();
        return Some(Parsed::Thread {
            post: Box::new(post),
            comments,
            stats,
        });
    }

    if let Some(children) = listing_children(v) {
        let mut items = Vec::new();
        for child in children {
            let Some(d) = child.get("data") else {
                continue;
            };
            match child.get("kind").and_then(Value::as_str) {
                Some("t3") => items.push(ListingItem::Post(Box::new(post_from(d)))),
                Some("t1") => {
                    let mut c = comment_from(d, 0);
                    c.subreddit = s(d, "subreddit");
                    c.link_title = s(d, "link_title");
                    items.push(ListingItem::Comment(Box::new(c)));
                }
                Some("t5") => items.push(ListingItem::Subreddit {
                    name: s(d, "display_name").unwrap_or_default(),
                    title: s(d, "title").unwrap_or_default(),
                    description: s(d, "public_description").unwrap_or_default(),
                    subscribers: d.get("subscribers").and_then(Value::as_u64),
                    url: s(d, "url").map(|u| absolute(&u)).unwrap_or_default(),
                }),
                _ => {}
            }
        }
        return Some(Parsed::Listing {
            items,
            after: v
                .pointer("/data/after")
                .and_then(Value::as_str)
                .map(str::to_string),
            before: v
                .pointer("/data/before")
                .and_then(Value::as_str)
                .map(str::to_string),
        });
    }

    if v.get("kind").and_then(Value::as_str) == Some("wikipage") {
        let d = v.get("data")?;
        return Some(Parsed::Wiki {
            content: s(d, "content_md").unwrap_or_default(),
            revised: i(d, "revision_date").and_then(rfc3339),
            revised_by: d
                .pointer("/revision_by/data/name")
                .and_then(Value::as_str)
                .map(str::to_string),
        });
    }
    None
}

// ---------------------------------------------------------------------
// Failures
// ---------------------------------------------------------------------

/// Why Reddit did not hand over the content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub status: Status,
    pub reason: String,
    pub http_status: Option<u16>,
}

impl Refusal {
    pub fn new(status: Status, http_status: Option<u16>, reason: impl Into<String>) -> Self {
        Self {
            status,
            reason: reason.into(),
            http_status,
        }
    }

    /// Would the user's own logged-in session plausibly get past this?
    pub fn login_could_help(&self) -> bool {
        match self.status {
            Status::LoginRequired => true,
            // A 429 means slow down, not log in; a 451 is about where the
            // request comes from, not who sends it.
            Status::Blocked => !matches!(self.http_status, Some(429 | 451)),
            _ => false,
        }
    }

    /// Did Reddit say to slow down?
    pub fn is_rate_limit(&self) -> bool {
        self.http_status == Some(429)
    }
}

/// Is this reason for a refusal about what was asked for, so that the rest of
/// Reddit may still be readable?
pub(crate) fn is_about_the_content(reason: &str) -> bool {
    [
        "this community is private",
        "this community is quarantined",
        "this community is gated",
        "age-gated",
    ]
    .iter()
    .any(|start| reason.starts_with(start))
}

/// Classify a response that is not usable JSON content.
///
/// `body` is the response text and `final_url` where the request ended up
/// after redirects.
pub fn classify_refusal(http_status: u16, final_url: &Url, body: &str) -> Refusal {
    let path = final_url.path().to_ascii_lowercase();
    let code = Some(http_status);
    // After a redirect the status is that of the page reddit sent the
    // request to, not of what was asked for. The login page answers a
    // request for JSON with 404 (seen 2026-12-20), which read on its own
    // looks like "this thread does not exist": say whose status it is.
    let landing = if (200..300).contains(&http_status) {
        String::new()
    } else {
        format!(" (that page answered HTTP {http_status})")
    };
    if path.starts_with("/over18") {
        return Refusal::new(
            Status::LoginRequired,
            code,
            format!(
                "age-gated (NSFW){landing}: reddit only shows this to a logged-in account that \
                 allows adult content"
            ),
        );
    }
    if path.starts_with("/login") || path.starts_with("/account/login") {
        return Refusal::new(
            Status::LoginRequired,
            code,
            format!(
                "reddit redirected to its login page{landing}: it only serves this to logged-in \
                 users"
            ),
        );
    }
    let json: Option<Value> = serde_json::from_str(body).ok();
    let reason = json
        .as_ref()
        .and_then(|v| v.get("reason"))
        .and_then(Value::as_str)
        .unwrap_or("");
    match http_status {
        404 => {
            let why = match reason {
                "banned" => "reddit says this community is banned",
                _ => "reddit says this does not exist",
            };
            Refusal::new(Status::NotFound, code, format!("{why} (HTTP 404)"))
        }
        403 => match reason {
            "private" => Refusal::new(
                Status::LoginRequired,
                code,
                "this community is private: only approved members can see it",
            ),
            "quarantined" => Refusal::new(
                Status::LoginRequired,
                code,
                "this community is quarantined: reddit only shows it to logged-in users who opt in",
            ),
            "gated" => Refusal::new(
                Status::LoginRequired,
                code,
                "this community is gated: reddit only shows it to logged-in users who opt in",
            ),
            _ if body.contains("blocked by network security") => Refusal::new(
                Status::Blocked,
                code,
                "reddit refused the request (HTTP 403, \"blocked by network security\")",
            ),
            _ => Refusal::new(
                Status::Blocked,
                code,
                "reddit refused the request (HTTP 403)",
            ),
        },
        401 => Refusal::new(
            Status::LoginRequired,
            code,
            "reddit asks to log in (HTTP 401)",
        ),
        429 => Refusal::new(Status::Blocked, code, "rate limited by reddit (HTTP 429)"),
        451 => Refusal::new(
            Status::Blocked,
            code,
            "unavailable for legal reasons (HTTP 451)",
        ),
        200..=299 => Refusal::new(
            Status::Error,
            code,
            "reddit answered with something other than the JSON view",
        ),
        other => Refusal::new(Status::Error, code, format!("reddit answered HTTP {other}")),
    }
}

// ---------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------

fn points(score: Option<i64>) -> String {
    match score {
        Some(1) => "1 point".to_string(),
        Some(n) => format!("{n} points"),
        None => "score hidden".to_string(),
    }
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

fn post_meta(p: &Post) -> Vec<String> {
    let mut meta = vec![format!("r/{}", p.subreddit), format!("u/{}", p.author)];
    let mut score = points(p.score);
    if let Some(r) = p.upvote_ratio {
        score.push_str(&format!(" ({:.0}% upvoted)", r * 100.0));
    }
    meta.push(score);
    if let Some(n) = p.num_comments {
        meta.push(format!("{n} comment{}", if n == 1 { "" } else { "s" }));
    }
    if let Some(t) = short_time(p.created_utc) {
        meta.push(t);
    }
    if let Some(f) = &p.flair {
        meta.push(format!("flair: {f}"));
    }
    for (flag, on) in [
        ("NSFW", p.over_18),
        ("spoiler", p.spoiler),
        ("locked", p.locked),
        ("archived", p.archived),
    ] {
        if on {
            meta.push(flag.to_string());
        }
    }
    if let Some(r) = &p.removed {
        meta.push(format!("removed ({r})"));
    }
    meta
}

fn comment_meta(c: &Comment) -> String {
    let mut meta = vec![points(c.score)];
    if let Some(t) = short_time(c.created_utc) {
        meta.push(t);
    }
    if c.is_submitter {
        meta.push("OP".into());
    }
    if let Some(d) = &c.distinguished {
        meta.push(d.clone());
    }
    if c.stickied {
        meta.push("pinned".into());
    }
    if c.edited.is_some() {
        meta.push("edited".into());
    }
    meta.join(" · ")
}

/// "N more comments were not loaded". The number is the sum of Reddit's
/// own "load more" counts; on very large threads those add up to more than
/// the total the thread reports, and then the note says so.
fn not_loaded_note(stats: &CommentStats) -> String {
    let base = format!("{} more comments were not loaded", stats.not_loaded);
    match stats.total_reported {
        Some(total) if stats.returned as u64 + stats.not_loaded > total => format!(
            "{base}, going by reddit's \"load more\" counts (they do not add up to the {total} \
             comments it reports for the thread)"
        ),
        _ => base,
    }
}

/// Render a thread: the post, then its comments indented by depth.
pub fn render_thread(post: &Post, comments: &[Comment], stats: &CommentStats) -> Rendered {
    let mut links = LinkSet::new();
    let meta = post_meta(post).join(" · ");

    let mut md = format!("# {}\n\n{meta}\n", post.title);
    let mut text = format!("{}\n{meta}\n", post.title);
    if let Some(u) = &post.url {
        md.push_str(&format!("\nLink: <{u}>\n"));
        text.push_str(&format!("Link: {u}\n"));
        links.add(u, &post.title);
    }
    for m in &post.media {
        md.push_str(&format!("\nMedia: <{m}>\n"));
        text.push_str(&format!("Media: {m}\n"));
        links.add(m, "media");
    }
    if !post.selftext.trim().is_empty() {
        md.push_str(&format!("\n{}\n", post.selftext.trim()));
        text.push_str(&format!("\n{}\n", post.selftext.trim()));
        links.add_from_markdown(&post.selftext);
    }

    let heading = match stats.total_reported {
        Some(total) if total as usize != stats.returned => {
            format!("Comments ({} of {total})", stats.returned)
        }
        _ => format!("Comments ({})", stats.returned),
    };
    md.push_str(&format!("\n## {heading}\n"));
    text.push_str(&format!("\n{heading}\n"));
    for c in comments {
        let pad = "  ".repeat(c.depth as usize);
        let head = comment_meta(c);
        md.push_str(&format!("\n{pad}- **u/{}** · {head}\n", c.author));
        md.push_str(&indent(c.body.trim(), &format!("{pad}  ")));
        md.push('\n');
        text.push_str(&format!("\n{pad}u/{} · {head}\n", c.author));
        text.push_str(&indent(c.body.trim(), &pad));
        text.push('\n');
        links.add_from_markdown(&c.body);
    }

    let mut warnings = Vec::new();
    if stats.not_loaded > 0 || stats.continue_threads > 0 {
        let mut parts = Vec::new();
        if stats.not_loaded > 0 {
            parts.push(not_loaded_note(stats));
        }
        if stats.continue_threads > 0 {
            parts.push(format!(
                "{} deeper reply chain(s) were cut off",
                stats.continue_threads
            ));
        }
        warnings.push(format!("comments_partial: {}", parts.join("; ")));
    }

    let mut data = Map::new();
    data.insert("kind".into(), json!("thread"));
    data.insert("post".into(), json!(post));
    data.insert("comments".into(), json!(comments));
    data.insert("comment_stats".into(), json!(stats));
    Rendered {
        title: Some(post.title.clone()),
        text: text.trim_end().to_string(),
        markdown: md.trim_end().to_string(),
        links: links.into_links(),
        data,
        warnings,
        canonical_url: (!post.permalink.is_empty()).then(|| post.permalink.clone()),
    }
}

fn excerpt(body: &str) -> String {
    let flat = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= LISTING_EXCERPT_CHARS {
        flat
    } else {
        let cut: String = flat.chars().take(LISTING_EXCERPT_CHARS).collect();
        format!("{cut}…")
    }
}

/// A title for a listing, from its path (`/r/rust/top` -> `r/rust: top`).
pub fn listing_title(plan: &Plan) -> String {
    let segs: Vec<&str> = plan.path.split('/').filter(|s| !s.is_empty()).collect();
    let query = plan
        .query
        .iter()
        .find(|(k, _)| k == "q")
        .map(|(_, v)| v.as_str());
    let base = match segs.as_slice() {
        [] => "reddit front page".to_string(),
        ["r", sub] => format!("r/{sub}"),
        ["r", sub, "search"] => format!("r/{sub}: search"),
        ["r", sub, sort] => format!("r/{sub}: {sort}"),
        ["search"] => "reddit search".to_string(),
        ["user", name] => format!("u/{name}"),
        ["user", name, tab] => format!("u/{name}: {tab}"),
        other => other.join("/"),
    };
    match query {
        Some(q) => format!("{base} for \"{q}\""),
        None => base,
    }
}

/// Render a listing of posts, comments or communities.
pub fn render_listing(
    title: &str,
    items: &[ListingItem],
    after: Option<&str>,
    before: Option<&str>,
    page_url: Option<&str>,
) -> Rendered {
    let mut links = LinkSet::new();
    let mut md = format!("# {title}\n");
    let mut text = format!("{title}\n");
    for (n, item) in items.iter().enumerate() {
        let n = n + 1;
        match item {
            ListingItem::Post(p) => {
                let meta = post_meta(p).join(" · ");
                md.push_str(&format!(
                    "\n{n}. [{}]({})\n   {meta}\n",
                    p.title, p.permalink
                ));
                text.push_str(&format!(
                    "\n{n}. {}\n   {meta}\n   {}\n",
                    p.title, p.permalink
                ));
                links.add(&p.permalink, &p.title);
                if let Some(u) = &p.url {
                    md.push_str(&format!("   Link: <{u}>\n"));
                    text.push_str(&format!("   Link: {u}\n"));
                    links.add(u, &p.title);
                }
                if !p.selftext.trim().is_empty() {
                    let ex = excerpt(&p.selftext);
                    md.push_str(&format!("   {ex}\n"));
                    text.push_str(&format!("   {ex}\n"));
                }
            }
            ListingItem::Comment(c) => {
                let place = match (&c.link_title, &c.subreddit) {
                    (Some(t), Some(sub)) => format!(" on \"{t}\" in r/{sub}"),
                    (Some(t), None) => format!(" on \"{t}\""),
                    (None, Some(sub)) => format!(" in r/{sub}"),
                    (None, None) => String::new(),
                };
                let head = format!("comment by u/{}{place} · {}", c.author, comment_meta(c));
                let ex = excerpt(&c.body);
                match &c.permalink {
                    Some(p) => {
                        md.push_str(&format!("\n{n}. [{head}]({p})\n   {ex}\n"));
                        text.push_str(&format!("\n{n}. {head}\n   {p}\n   {ex}\n"));
                        links.add(p, "comment");
                    }
                    None => {
                        md.push_str(&format!("\n{n}. {head}\n   {ex}\n"));
                        text.push_str(&format!("\n{n}. {head}\n   {ex}\n"));
                    }
                }
            }
            ListingItem::Subreddit {
                name,
                title: sub_title,
                description,
                subscribers,
                url,
            } => {
                let members = subscribers
                    .map(|n| format!(" · {n} members"))
                    .unwrap_or_default();
                md.push_str(&format!("\n{n}. [r/{name}]({url}): {sub_title}{members}\n"));
                text.push_str(&format!(
                    "\n{n}. r/{name}: {sub_title}{members}\n   {url}\n"
                ));
                if !description.trim().is_empty() {
                    let ex = excerpt(description);
                    md.push_str(&format!("   {ex}\n"));
                    text.push_str(&format!("   {ex}\n"));
                }
                links.add(url, &format!("r/{name}"));
            }
        }
    }
    if items.is_empty() {
        md.push_str("\n(no items)\n");
        text.push_str("\n(no items)\n");
    }

    let mut data = Map::new();
    data.insert("kind".into(), json!("listing"));
    data.insert("items".into(), json!(items));
    data.insert("after".into(), json!(after));
    data.insert("before".into(), json!(before));
    Rendered {
        title: Some(title.to_string()),
        text: text.trim_end().to_string(),
        markdown: md.trim_end().to_string(),
        links: links.into_links(),
        data,
        warnings: Vec::new(),
        canonical_url: page_url.map(str::to_string),
    }
}

/// Render a wiki page (its Markdown source is the content).
pub fn render_wiki(
    title: &str,
    content: &str,
    revised: Option<&str>,
    revised_by: Option<&str>,
    page_url: Option<&str>,
) -> Rendered {
    let mut links = LinkSet::new();
    links.add_from_markdown(content);
    let mut data = Map::new();
    data.insert("kind".into(), json!("wiki"));
    data.insert("revised".into(), json!(revised));
    data.insert("revised_by".into(), json!(revised_by));
    Rendered {
        title: Some(title.to_string()),
        text: content.trim().to_string(),
        markdown: content.trim().to_string(),
        links: links.into_links(),
        data,
        warnings: Vec::new(),
        canonical_url: page_url.map(str::to_string),
    }
}

/// Render whatever `parse` understood.
pub fn render(parsed: &Parsed, plan: &Plan) -> Rendered {
    let page = plan.page_url(CANONICAL_BASE).map(|u| u.to_string());
    match parsed {
        Parsed::Thread {
            post,
            comments,
            stats,
        } => render_thread(post, comments, stats),
        Parsed::Listing {
            items,
            after,
            before,
        } => render_listing(
            &listing_title(plan),
            items,
            after.as_deref(),
            before.as_deref(),
            page.as_deref(),
        ),
        Parsed::Wiki {
            content,
            revised,
            revised_by,
        } => {
            let title = plan
                .path
                .trim_start_matches('/')
                .replace("/wiki/", " wiki: ");
            render_wiki(
                &title,
                content,
                revised.as_deref(),
                revised_by.as_deref(),
                page.as_deref(),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    fn p(s: &str) -> Plan {
        plan(&u(s), 200, 25).unwrap_or_else(|| panic!("no plan for {s}"))
    }

    fn q<'a>(plan: &'a Plan, key: &str) -> Option<&'a str> {
        plan.query
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    #[test]
    fn reddit_hosts_are_recognised() {
        for h in [
            "reddit.com",
            "www.reddit.com",
            "old.reddit.com",
            "NP.reddit.com",
            "redd.it",
        ] {
            assert!(is_reddit_host(h), "{h}");
        }
        for h in [
            "i.redd.it",
            "v.redd.it",
            "preview.redd.it",
            "notreddit.com",
            "reddit.com.evil.example",
        ] {
            assert!(!is_reddit_host(h), "{h}");
        }
    }

    #[test]
    fn thread_urls_become_thread_plans() {
        let a = p("https://www.reddit.com/r/rust/comments/abc123/some_title/");
        assert_eq!(a.kind, PlanKind::Thread);
        assert_eq!(a.path, "/r/rust/comments/abc123/some_title");
        assert_eq!(q(&a, "limit"), Some("200"));
        assert_eq!(q(&a, "raw_json"), Some("1"));
        assert_eq!(
            a.json_url("https://www.reddit.com").unwrap().as_str(),
            "https://www.reddit.com/r/rust/comments/abc123/some_title/.json?limit=200&raw_json=1"
        );

        // Every front end and spelling leads to the same request.
        for url in [
            "https://old.reddit.com/r/rust/comments/abc123/some_title/",
            "https://np.reddit.com/r/rust/comments/abc123/some_title",
            "https://www.reddit.com/r/rust/comments/abc123/some_title.json",
            "https://www.reddit.com/r/rust/comments/abc123/some_title/?utm_source=share&utm_medium=web",
        ] {
            assert_eq!(p(url), a, "{url}");
        }

        assert_eq!(p("https://redd.it/abc123").path, "/comments/abc123");
        assert_eq!(
            p("https://www.reddit.com/comments/abc123").path,
            "/comments/abc123"
        );
        assert_eq!(
            p("https://www.reddit.com/gallery/abc123").path,
            "/comments/abc123"
        );
        assert_eq!(
            p("https://www.reddit.com/user/someone/comments/abc123/a_post/").path,
            "/comments/abc123"
        );
        // A link to one comment keeps the comment and its context.
        let c = p("https://www.reddit.com/r/rust/comments/abc123/some_title/def456/?context=3");
        assert_eq!(c.path, "/r/rust/comments/abc123/some_title/def456");
        assert_eq!(q(&c, "context"), Some("3"));
    }

    #[test]
    fn thread_options_are_kept_and_capped() {
        let a = p("https://www.reddit.com/r/rust/comments/abc123/t/?sort=top&limit=50");
        assert_eq!(q(&a, "sort"), Some("top"));
        assert_eq!(q(&a, "limit"), Some("50"));
        let b = p("https://www.reddit.com/r/rust/comments/abc123/t/?limit=99999");
        assert_eq!(q(&b, "limit"), Some("500"), "reddit's own maximum");
        let c = plan(
            &u("https://www.reddit.com/r/rust/comments/abc123/t/"),
            5000,
            100,
        )
        .unwrap();
        assert_eq!(q(&c, "limit"), Some("500"), "reddit's own maximum");
        // An explicit limit replaces whatever the URL or the config said.
        let mut d = p("https://www.reddit.com/r/rust/comments/abc123/t/?limit=50");
        d.set_limit(7);
        assert_eq!(q(&d, "limit"), Some("7"));
        d.set_limit(0);
        assert_eq!(q(&d, "limit"), Some("1"));
        let mut listing = p("https://www.reddit.com/r/rust/");
        listing.set_limit(1000);
        assert_eq!(q(&listing, "limit"), Some("100"));
    }

    #[test]
    fn listing_urls_become_listing_plans() {
        let a = p("https://www.reddit.com/r/rust/");
        assert_eq!((a.kind, a.path.as_str()), (PlanKind::Listing, "/r/rust"));
        assert_eq!(q(&a, "limit"), Some("25"));
        assert_eq!(
            a.json_url("https://old.reddit.com").unwrap().as_str(),
            "https://old.reddit.com/r/rust/.json?limit=25&raw_json=1"
        );

        let b = p("https://old.reddit.com/r/rust/top/?t=week&limit=5");
        assert_eq!(b.path, "/r/rust/top");
        assert_eq!(q(&b, "t"), Some("week"));
        assert_eq!(q(&b, "limit"), Some("5"));
        assert_eq!(
            b.page_url(CANONICAL_BASE).unwrap().as_str(),
            "https://www.reddit.com/r/rust/top/?t=week"
        );

        let front = p("https://www.reddit.com/");
        assert_eq!((front.kind, front.path.as_str()), (PlanKind::Listing, ""));
        assert_eq!(
            front.json_url("https://www.reddit.com").unwrap().as_str(),
            "https://www.reddit.com/.json?limit=25&raw_json=1"
        );

        let search =
            p("https://www.reddit.com/r/rust/search?q=async+traits&restrict_sr=1&sort=new");
        assert_eq!(search.path, "/r/rust/search");
        assert_eq!(q(&search, "q"), Some("async traits"));
        assert_eq!(q(&search, "restrict_sr"), Some("1"));

        assert_eq!(p("https://www.reddit.com/u/someone").path, "/user/someone");
        assert_eq!(
            p("https://www.reddit.com/user/someone/submitted/").path,
            "/user/someone/submitted"
        );
        assert_eq!(
            q(&p("https://www.reddit.com/r/rust/?limit=1000"), "limit"),
            Some("100")
        );
    }

    #[test]
    fn other_reddit_urls_are_left_to_the_generic_fetcher() {
        for url in [
            "https://www.reddit.com/login/",
            "https://www.reddit.com/settings",
            "https://www.reddit.com/r/rust/submit",
            "https://www.reddit.com/prefs/apps",
            "https://www.reddit.com/api/v1/me",
            "https://i.redd.it/abcdef.jpg",
            "https://example.com/r/rust/comments/abc123/x/",
            "https://redd.it/",
        ] {
            assert!(plan(&u(url), 200, 100).is_none(), "{url}");
        }
        assert_eq!(
            p("https://www.reddit.com/r/rust/s/AbCdEf123").kind,
            PlanKind::Share
        );
        let wiki = p("https://www.reddit.com/r/rust/wiki/faq");
        assert_eq!(
            (wiki.kind, wiki.path.as_str()),
            (PlanKind::Wiki, "/r/rust/wiki/faq")
        );
        assert_eq!(
            p("https://www.reddit.com/r/rust/wiki/").path,
            "/r/rust/wiki/index"
        );
    }

    #[test]
    fn refusals_are_classified() {
        let json_url = u("https://www.reddit.com/r/x/.json");
        let r = classify_refusal(
            403,
            &json_url,
            r#"{"reason":"private","message":"Forbidden","error":403}"#,
        );
        assert_eq!(r.status, Status::LoginRequired);
        assert!(is_about_the_content(&r.reason), "{}", r.reason);
        assert!(r.login_could_help());

        let r = classify_refusal(
            403,
            &json_url,
            "<body>You've been blocked by network security.</body>",
        );
        assert_eq!(r.status, Status::Blocked);
        assert!(r.reason.contains("network security"));
        assert!(r.login_could_help());

        let r = classify_refusal(429, &json_url, "");
        assert_eq!(r.status, Status::Blocked);
        assert!(r.is_rate_limit());
        assert!(!r.login_could_help(), "a rate limit is not a login problem");

        let r = classify_refusal(451, &json_url, "");
        assert_eq!(r.status, Status::Blocked);
        assert!(!r.is_rate_limit());
        assert!(!r.login_could_help(), "nor is a legal block");

        let r = classify_refusal(404, &json_url, r#"{"message":"Not Found","error":404}"#);
        assert_eq!(r.status, Status::NotFound);
        assert!(!r.login_could_help());
        let r = classify_refusal(404, &json_url, r#"{"reason":"banned","error":404}"#);
        assert!(r.reason.contains("banned"));

        let login = u(
            "https://old.reddit.com/login/?reason=lor2&dest=https%3A%2F%2Fold.reddit.com%2Fr%2Fx%2F.json",
        );
        let r = classify_refusal(200, &login, "<html>Welcome to Reddit</html>");
        assert_eq!(r.status, Status::LoginRequired);
        assert_eq!(
            r.reason,
            "reddit redirected to its login page: it only serves this to logged-in users"
        );
        // The login page's own status is not the thread's.
        let r = classify_refusal(404, &login, "");
        assert_eq!(r.status, Status::LoginRequired);
        assert_eq!(r.http_status, Some(404));
        assert_eq!(
            r.reason,
            "reddit redirected to its login page (that page answered HTTP 404): it only serves \
             this to logged-in users"
        );
        assert!(r.login_could_help());

        let gate = u("https://old.reddit.com/over18?dest=https%3A%2F%2Fold.reddit.com%2Fr%2Fx%2F");
        let r = classify_refusal(200, &gate, "<html>over 18?</html>");
        assert_eq!(r.status, Status::LoginRequired);
        assert!(is_about_the_content(&r.reason), "{}", r.reason);
        for reason in ["quarantined", "gated"] {
            let body = format!(r#"{{"reason":"{reason}","message":"Forbidden","error":403}}"#);
            let r = classify_refusal(403, &json_url, &body);
            assert!(is_about_the_content(&r.reason), "{}", r.reason);
        }
        let r = classify_refusal(403, &json_url, "");
        assert!(!is_about_the_content(&r.reason), "{}", r.reason);

        assert_eq!(classify_refusal(500, &json_url, "").status, Status::Error);
        assert_eq!(
            classify_refusal(200, &json_url, "<html>").status,
            Status::Error
        );
    }

    #[test]
    fn the_not_loaded_note_says_when_reddits_counts_disagree() {
        let mut stats = CommentStats {
            returned: 10,
            total_reported: Some(50),
            not_loaded: 40,
            continue_threads: 0,
        };
        assert_eq!(not_loaded_note(&stats), "40 more comments were not loaded");
        stats.total_reported = None;
        assert_eq!(not_loaded_note(&stats), "40 more comments were not loaded");
        // What reddit answered for a 2012 thread on 2026-12-20: 194
        // comments, stubs counting 27301 more, 22710 reported in all.
        let stats = CommentStats {
            returned: 194,
            total_reported: Some(22710),
            not_loaded: 27301,
            continue_threads: 0,
        };
        assert_eq!(
            not_loaded_note(&stats),
            "27301 more comments were not loaded, going by reddit's \"load more\" counts (they \
             do not add up to the 22710 comments it reports for the thread)"
        );
    }

    #[test]
    fn listing_titles_read_naturally() {
        assert_eq!(
            listing_title(&p("https://www.reddit.com/")),
            "reddit front page"
        );
        assert_eq!(listing_title(&p("https://www.reddit.com/r/rust")), "r/rust");
        assert_eq!(
            listing_title(&p("https://www.reddit.com/r/rust/top")),
            "r/rust: top"
        );
        assert_eq!(
            listing_title(&p("https://www.reddit.com/r/rust/search?q=tokio")),
            "r/rust: search for \"tokio\""
        );
        assert_eq!(
            listing_title(&p("https://www.reddit.com/u/someone")),
            "u/someone"
        );
    }
}
