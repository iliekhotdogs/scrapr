//! Reading old.reddit.com pages: the fallback for when Reddit's JSON view
//! is not available but the page itself is (in the user's own logged-in
//! browser session).
//!
//! old.reddit.com marks every post and comment up as a `div.thing` with
//! `data-*` attributes, which makes it far steadier to read than the
//! current site.

use super::reddit::{CANONICAL_BASE, Comment, CommentStats, ListingItem, Parsed, Post, rfc3339};
use crate::extract::{collapse_ws, fragment_markdown};
use regex::Regex;
use scraper::{CaseSensitivity, ElementRef, Html, Selector};
use std::sync::OnceLock;

fn sel(css: &str) -> Selector {
    Selector::parse(css).expect("built-in selector is valid")
}

fn has_class(el: &ElementRef<'_>, class: &str) -> bool {
    el.value()
        .has_class(class, CaseSensitivity::AsciiCaseInsensitive)
}

fn child_elements<'a>(el: &ElementRef<'a>) -> impl Iterator<Item = ElementRef<'a>> {
    el.children().filter_map(ElementRef::wrap)
}

fn child_with_class<'a>(el: &ElementRef<'a>, class: &str) -> Option<ElementRef<'a>> {
    child_elements(el).find(|c| has_class(c, class))
}

fn attr(el: &ElementRef<'_>, name: &str) -> Option<String> {
    el.value()
        .attr(name)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

fn text_of(el: &ElementRef<'_>) -> String {
    collapse_ws(&el.text().collect::<String>())
}

fn absolute(link: &str) -> String {
    if link.starts_with('/') {
        format!("{CANONICAL_BASE}{link}")
    } else {
        // Pages are read from old.reddit.com; cite the canonical host.
        link.replacen("https://old.reddit.com", CANONICAL_BASE, 1)
    }
}

fn unix_from_datetime(el: Option<ElementRef<'_>>) -> Option<i64> {
    let stamp = el?.value().attr("datetime")?;
    chrono::DateTime::parse_from_rfc3339(stamp)
        .ok()
        .map(|d| d.timestamp())
}

/// The Markdown of a rendered body (`div.md`).
fn body_markdown(scope: &ElementRef<'_>) -> String {
    scope
        .select(&sel(".usertext-body .md"))
        .next()
        .map(|md| fragment_markdown(&md.inner_html()))
        .unwrap_or_default()
}

fn post_from(thing: &ElementRef<'_>) -> Option<Post> {
    let fullname = attr(thing, "data-fullname")?;
    let id = fullname.strip_prefix("t3_")?.to_string();
    let domain = attr(thing, "data-domain");
    let is_self =
        has_class(thing, "self") || domain.as_deref().is_some_and(|d| d.starts_with("self."));
    let created_utc = attr(thing, "data-timestamp")
        .and_then(|ms| ms.parse::<i64>().ok())
        .map(|ms| ms / 1000)
        .or_else(|| unix_from_datetime(thing.select(&sel("p.tagline time")).next()));
    let entry = child_with_class(thing, "entry");
    let scope = entry.as_ref().unwrap_or(thing);
    Some(Post {
        id,
        title: scope
            .select(&sel("a.title"))
            .next()
            .map(|a| text_of(&a))
            .unwrap_or_default(),
        author: attr(thing, "data-author").unwrap_or_else(|| "[deleted]".into()),
        subreddit: attr(thing, "data-subreddit").unwrap_or_default(),
        permalink: attr(thing, "data-permalink")
            .map(|p| absolute(&p))
            .unwrap_or_default(),
        url: if is_self {
            None
        } else {
            attr(thing, "data-url").map(|u| absolute(&u))
        },
        domain: if is_self { None } else { domain },
        is_self,
        selftext: scope
            .select(&sel(".expando"))
            .next()
            .map(|e| body_markdown(&e))
            .unwrap_or_default(),
        score: attr(thing, "data-score").and_then(|v| v.parse().ok()),
        upvote_ratio: None,
        num_comments: attr(thing, "data-comments-count").and_then(|v| v.parse().ok()),
        created_utc,
        created: created_utc.and_then(rfc3339),
        edited: unix_from_datetime(scope.select(&sel("time.edited-timestamp")).next())
            .and_then(rfc3339),
        flair: scope
            .select(&sel("span.linkflairlabel"))
            .next()
            .map(|f| text_of(&f))
            .filter(|f| !f.is_empty()),
        over_18: attr(thing, "data-nsfw").as_deref() == Some("true"),
        spoiler: attr(thing, "data-spoiler").as_deref() == Some("true"),
        locked: has_class(thing, "locked"),
        stickied: has_class(thing, "stickied"),
        archived: false,
        removed: None,
        media: Vec::new(),
    })
}

fn replies_count_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\((\d+)\s+repl").expect("valid regex"))
}

/// Walk the `div.thing` children of a comment listing, depth-first.
fn walk(
    listing: &ElementRef<'_>,
    depth: u32,
    parent: &str,
    out: &mut Vec<Comment>,
    stats: &mut CommentStats,
) {
    for thing in child_elements(listing).filter(|c| has_class(c, "thing")) {
        if has_class(&thing, "morechildren") {
            let label = text_of(&thing);
            match replies_count_regex()
                .captures(&label)
                .and_then(|c| c[1].parse::<u64>().ok())
            {
                Some(n) => stats.not_loaded += n,
                None => stats.continue_threads += 1,
            }
            continue;
        }
        if has_class(&thing, "morerecursion") {
            stats.continue_threads += 1;
            continue;
        }
        if !has_class(&thing, "comment") {
            continue;
        }
        let Some(fullname) = attr(&thing, "data-fullname") else {
            continue;
        };
        let Some(entry) = child_with_class(&thing, "entry") else {
            continue;
        };
        let tagline = entry.select(&sel("p.tagline")).next();
        let author_link = tagline
            .as_ref()
            .and_then(|t| t.select(&sel("a.author")).next());
        let score = tagline
            .as_ref()
            .and_then(|t| t.select(&sel("span.score.unvoted")).next())
            .and_then(|sc| {
                attr(&sc, "title")
                    .and_then(|v| v.parse::<i64>().ok())
                    .or_else(|| text_of(&sc).split_whitespace().next()?.parse().ok())
            });
        let created_utc = unix_from_datetime(
            tagline
                .as_ref()
                .and_then(|t| t.select(&sel("time:not(.edited-timestamp)")).next()),
        );
        let distinguished = author_link.as_ref().and_then(|a| {
            if has_class(a, "moderator") {
                Some("moderator".to_string())
            } else if has_class(a, "admin") {
                Some("admin".to_string())
            } else {
                None
            }
        });
        let deleted = has_class(&thing, "deleted");
        let mut body = body_markdown(&entry);
        if deleted {
            // "[deleted]" and "[removed]" are placeholders, not Markdown.
            body = body.replace("\\[", "[").replace("\\]", "]");
        }
        out.push(Comment {
            id: fullname
                .strip_prefix("t1_")
                .unwrap_or(&fullname)
                .to_string(),
            parent_id: Some(parent.to_string()),
            depth,
            author: attr(&thing, "data-author").unwrap_or_else(|| "[deleted]".into()),
            body: if body.is_empty() && deleted {
                "[deleted]".to_string()
            } else {
                body
            },
            score,
            created_utc,
            created: created_utc.and_then(rfc3339),
            edited: unix_from_datetime(
                tagline
                    .as_ref()
                    .and_then(|t| t.select(&sel("time.edited-timestamp")).next()),
            )
            .and_then(rfc3339),
            permalink: attr(&thing, "data-permalink").map(|p| absolute(&p)),
            is_submitter: author_link
                .as_ref()
                .is_some_and(|a| has_class(a, "submitter")),
            stickied: entry.select(&sel(".stickied-tagline")).next().is_some(),
            distinguished,
            subreddit: None,
            link_title: None,
        });
        if let Some(replies) =
            child_with_class(&thing, "child").and_then(|c| child_with_class(&c, "sitetable"))
        {
            walk(&replies, depth + 1, &fullname, out, stats);
        }
    }
}

/// The account the page was rendered for, when it shows one.
pub fn logged_in_user(html: &str) -> Option<String> {
    let doc = Html::parse_document(html);
    doc.select(&sel("#header-bottom-right span.user > a"))
        .next()
        .map(|a| text_of(&a))
        .filter(|name| !name.is_empty() && !name.contains(' '))
}

/// Read an old.reddit.com thread or listing page. `None` when the page has
/// no posts on it (a login wall, an error page, something else entirely).
pub fn parse_page(html: &str) -> Option<Parsed> {
    let doc = Html::parse_document(html);
    let posts: Vec<Post> = doc
        .select(&sel("#siteTable > div.thing.link"))
        .filter(|t| !has_class(t, "promoted") && !has_class(t, "promotedlink"))
        .filter_map(|t| post_from(&t))
        .collect();

    if let Some(area) = doc.select(&sel("div.commentarea")).next() {
        let post = posts.into_iter().next()?;
        let mut comments = Vec::new();
        let mut stats = CommentStats {
            total_reported: post.num_comments,
            ..CommentStats::default()
        };
        if let Some(listing) = area.select(&sel("div.sitetable.nestedlisting")).next() {
            let parent = format!("t3_{}", post.id);
            walk(&listing, 0, &parent, &mut comments, &mut stats);
        }
        stats.returned = comments.len();
        return Some(Parsed::Thread {
            post: Box::new(post),
            comments,
            stats,
        });
    }

    if posts.is_empty() {
        return None;
    }
    // The "next" button carries the cursor for the following page.
    let after = doc
        .select(&sel("span.next-button a"))
        .next()
        .and_then(|a| attr(&a, "href"))
        .and_then(|href| url::Url::parse(&absolute(&href)).ok())
        .and_then(|u| {
            u.query_pairs()
                .find(|(k, _)| k == "after")
                .map(|(_, v)| v.into_owned())
        });
    Some(Parsed::Listing {
        items: posts
            .into_iter()
            .map(|p| ListingItem::Post(Box::new(p)))
            .collect(),
        after,
        before: None,
    })
}
