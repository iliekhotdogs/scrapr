//! Snapshot tests for the site adapters, run on stored fixtures.
//!
//! The Reddit fixtures are synthetic: written to the shapes of Reddit's
//! JSON view and of old.reddit.com's markup. The YouTube fixtures are real
//! yt-dlp output for a public video, with the signed URLs replaced.
//!
//! The X fixtures are synthetic too (invented accounts and posts).
//! `x/post_2026.html` follows, element by element, the markup x.com served
//! for a post page on 2026-12-20 to a logged-out visitor. `x/post_legacy.html`
//! follows the older `data-testid` markup as remembered; it was not checked
//! against a live page. `x/embed.json` has the shape of the answer X's embed
//! service gave for a text-only post on 2026-12-20; the forms of the links
//! inside its text (mention, hashtag, picture) are as remembered.
//!
//! Review a changed snapshot with `cargo insta review`, or run the tests
//! with `INSTA_UPDATE=always` and read the diff.

use scrapr_core::adapters::reddit::{self, Parsed};
use scrapr_core::adapters::{Rendered, captions, reddit_html, x, youtube};
use serde_json::{Value, json};

const THREAD_URL: &str = "https://www.reddit.com/r/rust/comments/1abc2de/what_is_the_practical_difference_between_boxdyn/";

fn fixture(name: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn fixture_json(name: &str) -> Value {
    serde_json::from_str(&fixture(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
}

fn plan(url: &str) -> reddit::Plan {
    reddit::plan(&url::Url::parse(url).unwrap(), 200, 25)
        .unwrap_or_else(|| panic!("no plan: {url}"))
}

/// Everything of a rendering except the two long text fields.
fn summary(r: &Rendered) -> Value {
    json!({
        "title": r.title,
        "canonical_url": r.canonical_url,
        "warnings": r.warnings,
        "links": r.links,
        "data": r.data,
    })
}

fn reddit_json(name: &str, url: &str) -> Rendered {
    let parsed = reddit::parse(&fixture_json(name)).unwrap_or_else(|| panic!("{name} not parsed"));
    reddit::render(&parsed, &plan(url))
}

fn reddit_page(name: &str, url: &str) -> Rendered {
    let parsed =
        reddit_html::parse_page(&fixture(name)).unwrap_or_else(|| panic!("{name} not parsed"));
    reddit::render(&parsed, &plan(url))
}

fn x_post(name: &str, url: &str) -> (x::Parsed, Rendered) {
    let wanted = x::post_ref(&url::Url::parse(url).unwrap()).unwrap_or_else(|| panic!("{url}"));
    let parsed = x::parse_page(&fixture(name), &wanted).unwrap_or_else(|| panic!("{name}"));
    let rendered = x::render(&parsed);
    (parsed, rendered)
}

#[test]
fn x_post_in_the_2026_layout() {
    let (parsed, r) = x_post(
        "x/post_2026.html",
        "https://x.com/ada_example/status/1867998500877242593",
    );
    insta::assert_snapshot!("x_post_2026_markdown", r.markdown);
    insta::assert_snapshot!("x_post_2026_text", r.text);
    insta::assert_json_snapshot!("x_post_2026_data", summary(&r));

    assert!(parsed.logged_out, "the page offers to log in");
    assert!(parsed.context.is_empty());
    // The exact time comes from the page's metadata, not from the words
    // "6:22 PM · Dec 14, 2024".
    assert_eq!(
        parsed.post.created_at.as_deref(),
        Some("2024-12-14T18:22:03Z")
    );
    // Replies have no machine-readable time on the page: it is read off
    // their ids.
    assert_eq!(
        parsed.replies[0].created_at.as_deref(),
        Some("2024-12-14T18:27:41Z")
    );
    // A reply that is only a picture is still a reply.
    assert_eq!(parsed.replies[1].text, "");
    assert_eq!(parsed.replies[1].media.len(), 1);
}

#[test]
fn x_post_from_the_embed_service() {
    let wanted = x::post_ref(
        &url::Url::parse("https://twitter.com/i/web/status/1867998500877242593").unwrap(),
    )
    .unwrap();
    let parsed = x::parse_embed(&fixture("x/embed.json"), &wanted).expect("x/embed.json");
    let r = x::render(&parsed);
    insta::assert_snapshot!("x_post_embed_markdown", r.markdown);
    insta::assert_snapshot!("x_post_embed_text", r.text);
    insta::assert_json_snapshot!("x_post_embed_data", summary(&r));

    assert_eq!(parsed.source, x::Source::Embed);
    // The same post as `x/post_2026.html`, as far as the service tells it.
    let (page, _) = x_post(
        "x/post_2026.html",
        "https://x.com/ada_example/status/1867998500877242593",
    );
    assert_eq!(parsed.post.url, page.post.url);
    assert_eq!(parsed.post.author_name, page.post.author_name);
    assert_eq!(parsed.post.lang, page.post.lang);
    // To the second, the id's time is the page's.
    assert_eq!(
        parsed.post.created_at.as_deref(),
        Some("2024-12-14T18:22:03Z")
    );
    assert_eq!(parsed.post.created_at, page.post.created_at);
}

#[test]
fn x_post_in_the_older_layout() {
    // The same post is found whichever way its address is written.
    for url in [
        "https://x.com/grace_example/status/1653006350545846472",
        "https://twitter.com/i/web/status/1653006350545846472",
    ] {
        let (parsed, r) = x_post("x/post_legacy.html", url);
        insta::assert_snapshot!("x_post_legacy_markdown", r.markdown);
        insta::assert_json_snapshot!("x_post_legacy_data", summary(&r));

        assert!(!parsed.logged_out);
        assert_eq!(parsed.context.len(), 1, "the post it replies to");
        assert_eq!(parsed.replies.len(), 2);
        assert!(
            !r.markdown.contains("RECOMMENDED-POST"),
            "posts under \"Discover more\" are not replies"
        );
        assert_eq!(
            parsed.post.quoted_text.as_deref(),
            Some("Sparse is now the default protocol for crates.io.")
        );
    }
}

#[test]
fn reddit_thread_json() {
    let r = reddit_json("reddit/thread.json", THREAD_URL);
    insta::assert_snapshot!("reddit_thread_json_markdown", r.markdown);
    insta::assert_snapshot!("reddit_thread_json_text", r.text);
    insta::assert_json_snapshot!("reddit_thread_json_data", summary(&r));
}

#[test]
fn reddit_listing_json() {
    let r = reddit_json("reddit/listing.json", "https://www.reddit.com/r/rust/");
    insta::assert_snapshot!("reddit_listing_json_markdown", r.markdown);
    insta::assert_snapshot!("reddit_listing_json_text", r.text);
    insta::assert_json_snapshot!("reddit_listing_json_data", summary(&r));
}

#[test]
fn reddit_mixed_listing_json() {
    // A user page lists comments and posts; a community search, communities.
    let r = reddit_json(
        "reddit/user_overview.json",
        "https://www.reddit.com/user/trait_wizard/",
    );
    insta::assert_snapshot!("reddit_mixed_listing_json_markdown", r.markdown);
    insta::assert_json_snapshot!("reddit_mixed_listing_json_data", summary(&r));
}

#[test]
fn reddit_wiki_json() {
    let r = reddit_json("reddit/wiki.json", "https://www.reddit.com/r/rust/wiki/faq");
    assert_eq!(
        r.text, r.markdown,
        "the wiki's Markdown source is the content"
    );
    insta::assert_snapshot!("reddit_wiki_json_markdown", r.markdown);
    insta::assert_json_snapshot!("reddit_wiki_json_data", summary(&r));
}

#[test]
fn reddit_thread_page() {
    let r = reddit_page("reddit/old_thread.html", THREAD_URL);
    insta::assert_snapshot!("reddit_thread_page_markdown", r.markdown);
    insta::assert_json_snapshot!("reddit_thread_page_data", summary(&r));
    assert_eq!(
        reddit_html::logged_in_user(&fixture("reddit/old_thread.html")).as_deref(),
        Some("fixture_reader")
    );
}

#[test]
fn reddit_listing_page() {
    let r = reddit_page("reddit/old_listing.html", "https://www.reddit.com/r/rust/");
    insta::assert_snapshot!("reddit_listing_page_markdown", r.markdown);
    insta::assert_json_snapshot!("reddit_listing_page_data", summary(&r));
    // "Log in" in the header is not an account name.
    assert_eq!(
        reddit_html::logged_in_user(&fixture("reddit/old_listing.html")),
        None
    );
}

/// The page fallback has to tell the same story as the JSON view.
#[test]
fn the_page_fallback_agrees_with_the_json_view() {
    let from_json = reddit::parse(&fixture_json("reddit/thread.json")).unwrap();
    let from_page = reddit_html::parse_page(&fixture("reddit/old_thread.html")).unwrap();
    let (
        Parsed::Thread {
            post: jp,
            comments: jc,
            stats: js,
        },
        Parsed::Thread {
            post: pp,
            comments: pc,
            stats: ps,
        },
    ) = (from_json, from_page)
    else {
        panic!("both fixtures are threads");
    };

    assert_eq!(pp.id, jp.id);
    assert_eq!(pp.title, jp.title);
    assert_eq!(pp.author, jp.author);
    assert_eq!(pp.subreddit, jp.subreddit);
    assert_eq!(pp.permalink, jp.permalink);
    assert_eq!(pp.is_self, jp.is_self);
    assert_eq!(pp.url, jp.url);
    assert_eq!(pp.score, jp.score);
    assert_eq!(pp.num_comments, jp.num_comments);
    assert_eq!(pp.created_utc, jp.created_utc);
    assert_eq!(pp.flair, jp.flair);
    assert!(
        pp.selftext
            .contains("https://doc.rust-lang.org/book/ch17-02-trait-objects.html")
    );
    assert!(pp.selftext.contains("Is one of them slower?"));

    assert_eq!(ps, js, "the same comments are reported as missing");
    assert_eq!(pc.len(), jc.len());
    for (p, j) in pc.iter().zip(&jc) {
        assert_eq!(p.id, j.id);
        assert_eq!(p.depth, j.depth, "depth of {}", j.id);
        assert_eq!(p.parent_id, j.parent_id, "parent of {}", j.id);
        assert_eq!(p.author, j.author, "author of {}", j.id);
        assert_eq!(p.score, j.score, "score of {}", j.id);
        assert_eq!(p.created_utc, j.created_utc, "time of {}", j.id);
        assert_eq!(p.edited, j.edited, "edit time of {}", j.id);
        assert_eq!(p.permalink, j.permalink, "permalink of {}", j.id);
        assert_eq!(p.is_submitter, j.is_submitter, "OP flag of {}", j.id);
        assert_eq!(p.stickied, j.stickied, "pin of {}", j.id);
        assert_eq!(p.distinguished, j.distinguished, "role of {}", j.id);
    }
    // Bodies are Markdown either way; the words are the same. (The page
    // turns a bare address into a `[address](address)` link.)
    let link = regex::Regex::new(r"\[([^\]]*)\]\([^)]*\)").unwrap();
    let words = |s: &str| -> String {
        link.replace_all(s, "$1")
            .chars()
            .filter(|c| c.is_alphanumeric() || c.is_whitespace())
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    };
    for (p, j) in pc.iter().zip(&jc) {
        assert_eq!(words(&p.body), words(&j.body), "body of {}", j.id);
    }
}

#[test]
fn the_listing_page_agrees_with_the_json_view() {
    let ids = |parsed: Parsed| -> (Vec<String>, Option<String>) {
        let Parsed::Listing { items, after, .. } = parsed else {
            panic!("a listing");
        };
        let ids = items
            .iter()
            .map(|item| match item {
                reddit::ListingItem::Post(p) => format!(
                    "{} by {} score {:?} nsfw {} pinned {} locked {} link {:?}",
                    p.id, p.author, p.score, p.over_18, p.stickied, p.locked, p.url
                ),
                other => panic!("unexpected item {other:?}"),
            })
            .collect();
        (ids, after)
    };
    let from_json = ids(reddit::parse(&fixture_json("reddit/listing.json")).unwrap());
    let from_page = ids(reddit_html::parse_page(&fixture("reddit/old_listing.html")).unwrap());
    assert_eq!(from_page, from_json);
    assert_eq!(from_json.0.len(), 4, "the promoted post is not content");
}

#[test]
fn pages_without_posts_are_not_reddit_content() {
    for html in [
        "",
        "<html><body><h1>Welcome to Reddit</h1><form action='/login'></form></body></html>",
        "<html><body><div id='siteTable' class='sitetable'></div></body></html>",
    ] {
        assert!(reddit_html::parse_page(html).is_none(), "{html}");
    }
}

fn youtube_fixture() -> (Value, youtube::VideoInfo) {
    let info = fixture_json("youtube/info.json");
    let video = youtube::parse_info(&info);
    (info, video)
}

#[test]
fn youtube_video_with_written_captions() {
    let (info, video) = youtube_fixture();
    let choice = youtube::choose_captions(&info, &["en".to_string()]).expect("a caption track");
    assert_eq!((choice.lang.as_str(), choice.auto), ("en", false));
    let segments =
        captions::parse_captions("json3", &fixture("youtube/captions_manual.en.json3")).unwrap();
    let transcript = youtube::Transcript::new(&choice, segments);
    let (manual, auto) = youtube::caption_languages(&info);
    let r = youtube::render(&video, Some(&transcript), (&manual, &auto), &[]);
    insta::assert_snapshot!("youtube_written_captions_markdown", r.markdown);
    insta::assert_snapshot!("youtube_written_captions_text", r.text);
    insta::assert_json_snapshot!("youtube_written_captions_data", summary(&r));
}

#[test]
fn youtube_speech_recognition_track() {
    // The start of a real rolling WebVTT track: every line shows up twice
    // in the file and once in the transcript.
    let segments =
        captions::parse_captions("vtt", &fixture("youtube/captions_auto.en.vtt")).unwrap();
    insta::assert_json_snapshot!("youtube_speech_recognition_segments", segments);
    let text = captions::join_text(&segments);
    assert!(
        text.starts_with("I want to introduce uh someone who's going to introduce our keynote"),
        "{text}"
    );
    assert_eq!(
        text.matches("going to introduce our keynote speaker")
            .count(),
        1
    );
}

#[test]
fn youtube_video_without_captions_but_with_comments() {
    let (mut info, _) = youtube_fixture();
    info["subtitles"] = json!({});
    info["automatic_captions"] = json!({});
    info["chapters"] = Value::Null;
    info["comments"] = json!([
        {"id": "Ugw1", "parent": "root", "author": "@first", "text": "The first\nvideo!",
         "like_count": 1200, "timestamp": 1700000000, "is_pinned": true, "author_is_uploader": false},
        {"id": "Ugw1.r1", "parent": "Ugw1", "author": "@jawed", "text": "Indeed.",
         "like_count": 3, "timestamp": 1700000100, "is_pinned": false, "author_is_uploader": true}
    ]);
    let video = youtube::parse_info(&info);
    assert!(youtube::choose_captions(&info, &["en".to_string()]).is_none());
    let comments = youtube::parse_comments(&info);
    let (manual, auto) = youtube::caption_languages(&info);
    let r = youtube::render(&video, None, (&manual, &auto), &comments);
    insta::assert_snapshot!("youtube_no_captions_markdown", r.markdown);
    insta::assert_json_snapshot!("youtube_no_captions_data", summary(&r));
}

/// The conversation as x.com hands it to its own page (synthetic, in the
/// form seen on 2026-12-22).
#[test]
fn x_conversation_from_the_pages_own_data() {
    let answers = [1, 2].map(|n| fixture(&format!("x/tweet_detail_{n}.json")));
    let parsed =
        scrapr_core::adapters::x_replies::parse_tweet_detail(&answers, "1867998500877242593")
            .expect("the post is there");
    let r = x::render(&parsed);
    insta::assert_snapshot!("x_tweet_detail_markdown", r.markdown);
    insta::assert_json_snapshot!("x_tweet_detail_data", summary(&r));
}
