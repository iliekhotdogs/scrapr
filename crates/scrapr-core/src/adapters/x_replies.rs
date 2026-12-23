//! A conversation on X, read from the answers x.com gives a post's page
//! when the page loads and is scrolled (its `TweetDetail` requests).
//!
//! The format is x.com's own and undocumented. Two forms are understood:
//! the one seen on 2026-12-22 (`details`, `counts`, `entry_id`) and the
//! older one (`legacy`, `entryId`). A value that is not where it is
//! expected is left empty, never guessed. When the post the page is for is
//! in none of the answers, [`parse_tweet_detail`] returns `None`.

use super::x::{
    CANONICAL_BASE, LAYOUT_CHANGED, Media, Metrics, Parsed, Post, Source, external_link, is_handle,
    is_post_id, tidy_lines, time_from_id,
};
use serde_json::Value;
use std::collections::HashSet;

/// The first of `paths` (JSON pointers) that leads somewhere.
fn at<'a>(v: &'a Value, paths: &[&str]) -> Option<&'a Value> {
    paths
        .iter()
        .find_map(|p| v.pointer(p).filter(|found| !found.is_null()))
}

fn text_at<'a>(v: &'a Value, paths: &[&str]) -> Option<&'a str> {
    at(v, paths)?.as_str().filter(|s| !s.is_empty())
}

/// A count: a number, or digits in a string.
fn count_at(v: &Value, paths: &[&str]) -> Option<u64> {
    let found = at(v, paths)?;
    found.as_u64().or_else(|| found.as_str()?.parse().ok())
}

fn entry_id(v: &Value) -> &str {
    text_at(v, &["/entry_id", "/entryId"]).unwrap_or("")
}

/// The post in a `tweet_results`, out of the wrapper it has when there are
/// limits on who may answer. `None` for one that is not available.
fn unwrap_tweet(results: &Value) -> Option<&Value> {
    let result = results.get("result")?;
    let tweet = result.get("tweet").unwrap_or(result);
    let id = text_at(tweet, &["/rest_id"])?;
    is_post_id(id).then_some(tweet)
}

/// The post in an item of the conversation, unless it is an advertisement.
fn own_tweet<'a>(id: &str, content: &'a Value) -> Option<&'a Value> {
    let promoted = id.contains("promoted")
        || content.get("promotedMetadata").is_some()
        || content.get("promoted_metadata").is_some();
    if promoted {
        return None;
    }
    unwrap_tweet(content.get("tweet_results")?)
}

fn is_of_conversation(entry_id: &str) -> bool {
    entry_id.starts_with("tweet-") || entry_id.starts_with("conversationthread-")
}

fn instructions(answer: &Value) -> Option<&Vec<Value>> {
    at(
        answer,
        &[
            "/data/threaded_conversation_with_injections_v2/instructions",
            "/data/threaded_conversation_with_injections/instructions",
        ],
    )?
    .as_array()
}

/// Does an answer say how to ask for more: further down (`bottom`), or more
/// answers to a reply, which the page only asks for when somebody clicks?
fn has_more(answer: &Value, bottom: bool) -> bool {
    fn any(v: &Value, wanted: &dyn Fn(&str) -> bool) -> bool {
        match v {
            Value::Object(map) => wanted(entry_id(v)) || map.values().any(|v| any(v, wanted)),
            Value::Array(all) => all.iter().any(|v| any(v, wanted)),
            _ => false,
        }
    }
    let wanted = |id: &str| {
        if bottom {
            id.starts_with("cursor-bottom") || id.starts_with("cursor-showmore")
        } else {
            id.starts_with("conversationthread-") && id.contains("-cursor-showmore")
        }
    };
    instructions(answer).is_some_and(|all| all.iter().any(|v| any(v, &wanted)))
}

/// The posts of a conversation in one answer, in order, with what does not
/// belong to it (advertisements, suggestions) left out.
fn tweets(answer: &Value) -> Vec<&Value> {
    let Some(instructions) = instructions(answer) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for instruction in instructions {
        // More of a conversation that is already there comes as items of
        // their own.
        let loose = at(instruction, &["/moduleItems", "/module_items"]);
        for item in loose.and_then(Value::as_array).into_iter().flatten() {
            let id = entry_id(item);
            if is_of_conversation(id)
                && let Some(content) = item.pointer("/item/itemContent")
            {
                found.extend(own_tweet(id, content));
            }
        }
        let entries = instruction.get("entries").and_then(Value::as_array);
        for entry in entries.into_iter().flatten() {
            let id = entry_id(entry);
            if !is_of_conversation(id) {
                continue;
            }
            if let Some(content) = entry.pointer("/content/itemContent") {
                found.extend(own_tweet(id, content));
            }
            let items = entry.pointer("/content/items").and_then(Value::as_array);
            for item in items.into_iter().flatten() {
                if let Some(content) = item.pointer("/item/itemContent") {
                    found.extend(own_tweet(entry_id(item), content));
                }
            }
        }
    }
    found
}

/// The three characters X escapes in the text of posts.
fn unescape(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// The text of a post, plain and as Markdown, with short links replaced by
/// what they stand for. Links that lead off X go to `links`. `None` when it
/// is not where it is expected.
fn post_text(tweet: &Value, links: &mut Vec<(String, String)>) -> Option<(String, String)> {
    // A long post has its whole text apart.
    let long = text_at(tweet, &["/note_tweet/note_tweet_results/result/text"]);
    let raw = match long {
        Some(text) => text.to_string(),
        None => {
            let full = at(tweet, &["/details/full_text", "/legacy/full_text"])?.as_str()?;
            // Outside the range are the names of those it answers to, and
            // the link to its own pictures.
            let range = at(
                tweet,
                &["/details/display_text_range", "/legacy/display_text_range"],
            );
            let edge = |i: usize| Some(range?.get(i)?.as_u64()? as usize);
            match (edge(0), edge(1)) {
                (Some(from), Some(to)) if from <= to => {
                    full.chars().skip(from).take(to - from).collect()
                }
                (Some(from), None) => full.chars().skip(from).collect(),
                _ => full.to_string(),
            }
        }
    };
    let mut plain = unescape(&raw);
    let mut markdown = plain.clone();
    let urls = at(
        tweet,
        &[
            "/note_tweet/note_tweet_results/result/entity_set/urls",
            "/url_entities",
            "/legacy/entities/urls",
        ],
    );
    for entity in urls.and_then(Value::as_array).into_iter().flatten() {
        let (Some(short), Some(full)) = (
            text_at(entity, &["/url"]),
            text_at(entity, &["/expanded_url"]),
        ) else {
            continue;
        };
        let words = text_at(entity, &["/display_url"]).unwrap_or(full);
        plain = plain.replace(short, words);
        match external_link(full) {
            Some(url) if markdown.contains(short) => {
                markdown = markdown.replace(short, &format!("[{words}]({url})"));
                links.push((url, words.to_string()));
            }
            _ => markdown = markdown.replace(short, words),
        }
    }
    Some((tidy_lines(&plain), tidy_lines(&markdown)))
}

fn media(tweet: &Value) -> Vec<Media> {
    let listed = at(
        tweet,
        &[
            "/media_entities2",
            "/legacy/extended_entities/media",
            "/legacy/entities/media",
        ],
    );
    listed
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|m| Media {
            kind: match text_at(m, &["/type"]) {
                Some("video" | "animated_gif") => "video",
                _ => "image",
            }
            .to_string(),
            url: text_at(m, &["/media_url_https"]).map(str::to_string),
            alt: text_at(m, &["/ext_alt_text"]).map(str::to_string),
        })
        .collect()
}

fn created_at(tweet: &Value, id: &str) -> Option<String> {
    let exact = at(tweet, &["/details/created_at_ms"])
        .and_then(Value::as_i64)
        .and_then(chrono::DateTime::<chrono::Utc>::from_timestamp_millis)
        .or_else(|| {
            let words = text_at(tweet, &["/legacy/created_at"])?;
            chrono::DateTime::parse_from_str(words, "%a %b %d %H:%M:%S %z %Y")
                .ok()
                .map(|d| d.with_timezone(&chrono::Utc))
        });
    match exact {
        Some(d) => Some(d.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
        None => time_from_id(id),
    }
}

fn read_post(tweet: &Value) -> Option<Post> {
    let id = text_at(tweet, &["/rest_id"])?.to_string();
    let user = at(tweet, &["/core/user_results/result"]).unwrap_or(&Value::Null);
    let handle = text_at(user, &["/core/screen_name", "/legacy/screen_name"])
        .filter(|h| is_handle(h))
        .map(str::to_string);
    let mut links = Vec::new();
    let words = post_text(tweet, &mut links);
    let text_missing = words.is_none();
    let (text, markdown) = words.unwrap_or_default();
    let quoted_text = tweet
        .pointer("/quoted_tweet_results")
        .or_else(|| tweet.pointer("/quoted_status_result"))
        .and_then(unwrap_tweet)
        .and_then(|quoted| post_text(quoted, &mut Vec::new()))
        .map(|(plain, _)| plain)
        .filter(|t| !t.is_empty());
    let count = |new: &str, old: &str| {
        count_at(
            tweet,
            &[
                format!("/counts/{new}").as_str(),
                format!("/legacy/{old}").as_str(),
            ],
        )
    };
    Some(Post {
        url: Some(match &handle {
            Some(handle) => format!("{CANONICAL_BASE}/{handle}/status/{id}"),
            None => format!("{CANONICAL_BASE}/i/status/{id}"),
        }),
        parent_id: text_at(
            tweet,
            &[
                "/reply_to_results/rest_id",
                "/legacy/in_reply_to_status_id_str",
            ],
        )
        .filter(|p| is_post_id(p))
        .map(str::to_string),
        author_name: text_at(user, &["/core/name", "/legacy/name"]).map(str::to_string),
        author_handle: handle,
        created_at: created_at(tweet, &id),
        time_text: None,
        text,
        text_missing,
        markdown,
        // `und`, `zxx`, `qme` and the like are X's ways of saying that a
        // post has no words in a language.
        lang: text_at(tweet, &["/legacy/lang"])
            .filter(|l| !matches!(*l, "und" | "zxx") && !(l.len() == 3 && l.starts_with('q')))
            .map(str::to_string),
        metrics: Metrics {
            replies: count("reply_count", "reply_count"),
            reposts: count("retweet_count", "retweet_count"),
            likes: count("favorite_count", "favorite_count"),
            bookmarks: count("bookmark_count", "bookmark_count"),
            views: count_at(tweet, &["/views/count"]),
        },
        media: media(tweet),
        quoted_text,
        links,
        id: Some(id),
    })
}

/// How many replies [`parse_tweet_detail`] finds.
pub fn count_replies(answers: &[String], wanted_id: &str) -> usize {
    parse_tweet_detail(answers, wanted_id).map_or(0, |parsed| parsed.replies.len())
}

/// Put together the conversation around the post `wanted_id` from the
/// answers a page got, in the order it got them.
pub fn parse_tweet_detail(answers: &[String], wanted_id: &str) -> Option<Parsed> {
    let mut seen = HashSet::new();
    let mut posts: Vec<Post> = Vec::new();
    let (mut more_below, mut more_within) = (false, false);
    for answer in answers {
        let Ok(answer) = serde_json::from_str::<Value>(answer) else {
            continue;
        };
        if instructions(&answer).is_some() {
            // Each answer goes on where the one before it ended.
            more_below = has_more(&answer, true);
            more_within |= has_more(&answer, false);
        }
        for post in tweets(&answer).into_iter().filter_map(read_post) {
            if post.id.clone().is_some_and(|id| seen.insert(id)) {
                posts.push(post);
            }
        }
    }
    let focal = posts
        .iter()
        .position(|p| p.id.as_deref() == Some(wanted_id))?;
    let replies = posts.split_off(focal + 1);
    let post = posts.pop().filter(|post| !post.text_missing)?;
    let odd = replies.iter().any(|r| r.text_missing);
    Some(Parsed {
        source: Source::TweetDetail,
        post,
        context: posts,
        replies,
        logged_out: false,
        replies_error: odd.then_some(LAYOUT_CHANGED),
        more_replies: more_below || more_within,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn older_form() -> String {
        let user = |handle: &str| {
            json!({"result": {"__typename": "User", "legacy":
                {"name": "Old Name", "screen_name": handle}}})
        };
        let tweet = |id: &str, parent: Option<&str>, text: &str, range: [u64; 2]| {
            json!({"__typename": "Tweet", "rest_id": id,
                "core": {"user_results": user("old_user")},
                "views": {"state": "Enabled"},
                "legacy": {"full_text": text, "display_text_range": range, "lang": "en",
                    "created_at": "Fri Dec 13 09:00:00 +0000 2024",
                    "favorite_count": 5, "reply_count": 2, "retweet_count": 1,
                    "in_reply_to_status_id_str": parent,
                    "entities": {"urls": [{"url": "https://t.co/abc",
                        "expanded_url": "https://example.org/page?a=1",
                        "display_url": "example.org/page"}]}}})
        };
        let entry = |id: &str, tweet: Value| {
            json!({"entryId": format!("tweet-{id}"), "content": {"entryType":
                "TimelineTimelineItem", "itemContent": {"tweet_results": {"result": tweet}}}})
        };
        let limited = json!({"__typename": "TweetWithVisibilityResults",
            "tweet": tweet("103", Some("102"), "@old_user &lt;3 https://t.co/abc", [10, 32])});
        json!({"data": {"threaded_conversation_with_injections_v2": {"instructions": [
            {"type": "TimelineAddEntries", "entries": [
                entry("101", tweet("101", None, "The start", [0, 9])),
                entry("102", tweet("102", Some("101"), "The post", [0, 8])),
                {"entryId": "conversationthread-103", "content": {"items": [
                    {"entryId": "conversationthread-103-tweet-103",
                     "item": {"itemContent": {"tweet_results": {"result": limited}}}}]}},
                {"entryId": "conversationthread-106", "content": {"items": [
                    {"entryId": "conversationthread-106-cursor-showmore-1",
                     "item": {"itemContent": {"cursorType": "ShowMore"}}}]}},
                {"entryId": "tweet-104", "content": {"itemContent": {"tweet_results":
                    {"result": {"__typename": "TweetTombstone"}}}}},
            ]},
            {"type": "TimelineAddToModule", "moduleItems": [
                {"entryId": "conversationthread-103-tweet-105", "item": {"itemContent":
                    {"tweet_results": {"result": tweet("105", Some("103"), "More", [0, 4])}}}}]},
            {"type": "TimelineAddToModule", "moduleItems": [
                {"entryId": "tweetdetailrelatedtweets-1-tweet-107", "item": {"itemContent":
                    {"tweet_results": {"result": tweet("107", None, "Suggested", [0, 9])}}}}]}
        ]}}})
        .to_string()
    }

    #[test]
    fn the_older_form_is_read_too() {
        let answers = [older_form()];
        assert_eq!(count_replies(&answers, "102"), 2, "without the post above");
        let parsed = parse_tweet_detail(&answers, "102").unwrap();
        assert_eq!(parsed.context.len(), 1);
        assert!(parsed.more_replies, "there is a button to show more");
        assert_eq!(parsed.post.text, "The post");
        assert_eq!(parsed.post.parent_id.as_deref(), Some("101"));
        let ids: Vec<_> = parsed
            .replies
            .iter()
            .map(|r| (r.id.as_deref().unwrap(), r.parent_id.as_deref().unwrap()))
            .collect();
        assert_eq!(ids, [("103", "102"), ("105", "103")]);
        let first = &parsed.replies[0];
        assert_eq!(first.text, "<3 example.org/page");
        assert_eq!(
            first.markdown,
            "<3 [example.org/page](https://example.org/page?a=1)"
        );
        assert_eq!(first.author_handle.as_deref(), Some("old_user"));
        assert_eq!(first.created_at.as_deref(), Some("2024-12-13T09:00:00Z"));
        assert_eq!(first.metrics.likes, Some(5));
        assert_eq!(first.metrics.views, None, "not given, so not guessed");
    }

    #[test]
    fn a_text_that_is_not_where_it_was_is_not_an_empty_text() {
        let mut answer: Value = serde_json::from_str(&older_form()).unwrap();
        let entries = "/data/threaded_conversation_with_injections_v2/instructions/0/entries";
        let reply = format!("{entries}/2/content/items/0/item/itemContent/tweet_results/result");
        let legacy = answer
            .pointer_mut(&format!("{reply}/tweet/legacy"))
            .unwrap();
        legacy["words"] = legacy["full_text"].take();
        let parsed = parse_tweet_detail(&[answer.to_string()], "102").unwrap();
        assert_eq!(parsed.replies_error, Some(LAYOUT_CHANGED));
        let data = super::super::x::render(&parsed).data;
        assert_eq!(data["replies"][0]["text"], Value::Null);
        assert_eq!(data["replies"][1]["text"], "More");
        // Without the text of the post itself there is nothing to go by.
        let post = format!("{entries}/1/content/itemContent/tweet_results/result/legacy");
        answer.pointer_mut(&post).unwrap()["full_text"] = Value::Null;
        assert_eq!(parse_tweet_detail(&[answer.to_string()], "102"), None);
    }

    #[test]
    fn answers_without_the_post_are_no_conversation() {
        assert_eq!(parse_tweet_detail(&[older_form()], "999"), None);
        for odd in [
            "",
            "not json",
            "{}",
            r#"{"errors":[{"message":"x"}],"data":{}}"#,
            r#"{"data":{"threaded_conversation_with_injections_v2":{"instructions":[
                {"entries":[{"entry_id":"tweet-1","content":{"itemContent":{}}}]}]}}}"#,
        ] {
            assert_eq!(parse_tweet_detail(&[odd.to_string()], "1"), None, "{odd}");
            assert_eq!(count_replies(&[odd.to_string()], "1"), 0, "{odd}");
        }
    }
}
