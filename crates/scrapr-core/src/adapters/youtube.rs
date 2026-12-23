//! YouTube adapter: video metadata and captions through yt-dlp.
//!
//! This file is the pure part: recognising video URLs, reading yt-dlp's
//! info JSON, choosing a caption track, classifying yt-dlp's errors, and
//! rendering. Running yt-dlp lives in `youtube_fetch.rs`.

use super::captions::{Segment, join_text, timestamp};
use super::reddit::rfc3339;
use super::{LinkSet, Rendered};
use crate::result::Status;
use serde::Serialize;
use serde_json::{Map, Value, json};
use url::Url;

const MAX_DESCRIPTION_CHARS: usize = 5000;
/// Without chapters, the transcript is broken into blocks this long.
const BLOCK_SECONDS: f64 = 60.0;
const MAX_LISTED_AUTO_LANGS: usize = 40;

pub fn is_youtube_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    let h = h.trim_end_matches('.');
    matches!(
        h,
        "youtube.com"
            | "www.youtube.com"
            | "m.youtube.com"
            | "music.youtube.com"
            | "youtu.be"
            | "www.youtu.be"
            | "youtube-nocookie.com"
            | "www.youtube-nocookie.com"
    )
}

fn is_video_id(s: &str) -> bool {
    s.len() == 11
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// The video id in a YouTube URL, or `None` when the URL is not a video
/// page (a channel, a playlist, a search...).
pub fn video_id(url: &Url) -> Option<String> {
    let host = url.host_str()?.to_ascii_lowercase();
    if !is_youtube_host(&host) {
        return None;
    }
    let segs: Vec<&str> = url.path().split('/').filter(|s| !s.is_empty()).collect();
    let id = if host.trim_end_matches('.').ends_with("youtu.be") {
        segs.first().map(|s| s.to_string())
    } else {
        match segs.as_slice() {
            ["watch"] => url
                .query_pairs()
                .find(|(k, _)| k == "v")
                .map(|(_, v)| v.into_owned()),
            ["shorts" | "embed" | "live" | "v" | "e", id, ..] => Some(id.to_string()),
            _ => None,
        }
    };
    id.filter(|i| is_video_id(i))
}

/// The address handed to yt-dlp and used for citing.
pub fn watch_url(id: &str) -> String {
    format!("https://www.youtube.com/watch?v={id}")
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Chapter {
    pub start: f64,
    pub end: Option<f64>,
    pub title: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct VideoInfo {
    pub id: String,
    pub title: String,
    pub url: String,
    pub channel: Option<String>,
    pub channel_id: Option<String>,
    pub channel_url: Option<String>,
    /// The channel's @handle.
    pub handle: Option<String>,
    /// Upload date, `YYYY-MM-DD`.
    pub published: Option<String>,
    pub published_at: Option<String>,
    /// Seconds.
    pub duration: Option<f64>,
    pub view_count: Option<u64>,
    pub like_count: Option<u64>,
    pub comment_count: Option<u64>,
    pub description: String,
    pub tags: Vec<String>,
    pub categories: Vec<String>,
    pub chapters: Vec<Chapter>,
    pub language: Option<String>,
    /// `not_live`, `is_live`, `was_live`, `is_upcoming`, `post_live`.
    pub live_status: Option<String>,
    pub age_limit: Option<u64>,
    pub availability: Option<String>,
    pub thumbnail: Option<String>,
}

fn s(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|x| !x.is_empty())
}

fn strings(v: &Value, key: &str) -> Vec<String> {
    v.get(key)
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Read the fields scrapr reports from yt-dlp's info JSON.
pub fn parse_info(v: &Value) -> VideoInfo {
    let id = s(v, "id").unwrap_or_default();
    let published = s(v, "upload_date").and_then(|d| {
        (d.len() == 8 && d.chars().all(|c| c.is_ascii_digit()))
            .then(|| format!("{}-{}-{}", &d[0..4], &d[4..6], &d[6..8]))
    });
    let chapters = v
        .get("chapters")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(|c| {
                    Some(Chapter {
                        start: c.get("start_time")?.as_f64()?,
                        end: c.get("end_time").and_then(Value::as_f64),
                        title: s(c, "title").unwrap_or_default(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    VideoInfo {
        url: s(v, "webpage_url").unwrap_or_else(|| watch_url(&id)),
        title: s(v, "title").unwrap_or_default(),
        channel: s(v, "channel").or_else(|| s(v, "uploader")),
        channel_id: s(v, "channel_id"),
        channel_url: s(v, "channel_url").or_else(|| s(v, "uploader_url")),
        handle: s(v, "uploader_id").filter(|h| h.starts_with('@')),
        published,
        published_at: v.get("timestamp").and_then(Value::as_i64).and_then(rfc3339),
        duration: v.get("duration").and_then(Value::as_f64),
        view_count: v.get("view_count").and_then(Value::as_u64),
        like_count: v.get("like_count").and_then(Value::as_u64),
        comment_count: v.get("comment_count").and_then(Value::as_u64),
        description: s(v, "description").unwrap_or_default(),
        tags: strings(v, "tags"),
        categories: strings(v, "categories"),
        chapters,
        language: s(v, "language"),
        live_status: s(v, "live_status"),
        age_limit: v.get("age_limit").and_then(Value::as_u64),
        availability: s(v, "availability"),
        thumbnail: s(v, "thumbnail"),
        id,
    }
}

/// A caption track picked for download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptionChoice {
    /// yt-dlp's language key, e.g. `en`, `en-US`, `de-orig`.
    pub lang: String,
    /// Speech recognition rather than captions someone wrote.
    pub auto: bool,
}

fn track_langs(info: &Value, key: &str) -> Vec<String> {
    let mut langs: Vec<String> = info
        .get(key)
        .and_then(Value::as_object)
        .map(|o| {
            o.iter()
                // An empty track list is no track; live chat is not captions.
                .filter(|(k, v)| {
                    k.as_str() != "live_chat" && v.as_array().is_some_and(|a| !a.is_empty())
                })
                .map(|(k, _)| k.clone())
                .collect()
        })
        .unwrap_or_default();
    langs.sort();
    langs
}

/// The caption languages a video offers: `(written, speech-recognised)`.
pub fn caption_languages(info: &Value) -> (Vec<String>, Vec<String>) {
    (
        track_langs(info, "subtitles"),
        track_langs(info, "automatic_captions"),
    )
}

/// The base language of a track key: `en-US` -> `en`, `de-orig` -> `de`.
fn base_lang(key: &str) -> String {
    key.split(['-', '_'])
        .next()
        .unwrap_or(key)
        .to_ascii_lowercase()
}

/// The track for language `want`: the exact key, else a regional variant
/// (`en` finds `en-GB`, and the other way round).
fn find_track(langs: &[String], want: &str) -> Option<String> {
    let want = want.to_ascii_lowercase();
    langs
        .iter()
        .find(|l| l.to_ascii_lowercase() == want)
        .or_else(|| langs.iter().find(|l| base_lang(l) == base_lang(&want)))
        .cloned()
}

/// The speech-recognition tracks that are what was actually said, as
/// opposed to YouTube's machine translations of it.
///
/// yt-dlp lists the recognised language twice, as `en` and `en-orig`, and
/// every translation once. Without such a marker nothing is known, and
/// every track counts as original.
fn original_auto_tracks(auto: &[String]) -> Vec<String> {
    let marked: Vec<&str> = auto
        .iter()
        .filter_map(|l| l.strip_suffix("-orig"))
        .collect();
    if marked.is_empty() {
        return auto.to_vec();
    }
    auto.iter()
        .filter(|l| marked.contains(&l.as_str()))
        .cloned()
        .collect()
}

/// Pick the caption track to download. In order:
///
/// 1. captions someone wrote, in a preferred language;
/// 2. speech recognition of a preferred language;
/// 3. captions someone wrote in another language (the video's own first);
/// 4. speech recognition of another language;
/// 5. a machine translation, which is the least accurate and the track
///    YouTube most often refuses to hand out.
///
/// So a transcript comes back whenever the video has any captions, and it
/// is the most faithful one available.
pub fn choose_captions(info: &Value, preferred: &[String]) -> Option<CaptionChoice> {
    let (manual, auto) = caption_languages(info);
    let spoken = original_auto_tracks(&auto);
    let own = info.get("language").and_then(Value::as_str);
    let written = |lang: String| CaptionChoice { lang, auto: false };
    let recognised = |lang: String| CaptionChoice { lang, auto: true };

    if let Some(lang) = preferred.iter().find_map(|want| find_track(&manual, want)) {
        return Some(written(lang));
    }
    if let Some(lang) = preferred.iter().find_map(|want| find_track(&spoken, want)) {
        return Some(recognised(lang));
    }
    if let Some(lang) = own
        .and_then(|o| find_track(&manual, o))
        .or_else(|| manual.first().cloned())
    {
        return Some(written(lang));
    }
    if let Some(lang) = own
        .and_then(|o| find_track(&spoken, o))
        .or_else(|| spoken.first().cloned())
    {
        return Some(recognised(lang));
    }
    preferred
        .iter()
        .find_map(|want| find_track(&auto, want))
        .or_else(|| auto.first().cloned())
        .map(recognised)
}

/// Videos shorter than this are not checked for captions that stop early.
const MIN_SECONDS_FOR_COVERAGE_CHECK: f64 = 120.0;

/// When a transcript stops in the first half of the video: the time it
/// stops at. Some videos carry written captions for their first minutes
/// only.
pub fn stops_early(transcript: &Transcript, duration: Option<f64>) -> Option<f64> {
    let total = duration.filter(|d| *d >= MIN_SECONDS_FOR_COVERAGE_CHECK)?;
    let end = transcript
        .segments
        .iter()
        .map(|s| s.start + s.duration)
        .fold(0.0, f64::max);
    (end < total * 0.5).then_some(end)
}

/// The speech-recognition track of the same language as the written track
/// `lang`, if the video has one.
pub fn spoken_alternative(info: &Value, lang: &str) -> Option<CaptionChoice> {
    let (_, auto) = caption_languages(info);
    find_track(&original_auto_tracks(&auto), lang).map(|lang| CaptionChoice { lang, auto: true })
}

/// Is `lang` (a track key such as `en-US` or `en-orig`) one of the
/// `preferred` languages?
pub fn is_preferred(lang: &str, preferred: &[String]) -> bool {
    preferred.iter().any(|p| base_lang(p) == base_lang(lang))
}

/// A transcript that was downloaded and read.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Transcript {
    pub language: String,
    /// `manual` (written by someone) or `auto` (speech recognition).
    pub kind: &'static str,
    /// The whole transcript as plain text.
    pub text: String,
    pub segments: Vec<Segment>,
}

impl Transcript {
    pub fn new(choice: &CaptionChoice, segments: Vec<Segment>) -> Self {
        Self {
            language: choice.lang.clone(),
            kind: if choice.auto { "auto" } else { "manual" },
            text: join_text(&segments),
            segments,
        }
    }
}

/// A comment under a video.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct VideoComment {
    pub id: String,
    /// The comment this replies to; `null` for a top-level comment.
    pub parent: Option<String>,
    pub author: String,
    pub text: String,
    pub like_count: Option<u64>,
    pub published_at: Option<String>,
    pub pinned: bool,
    pub by_uploader: bool,
}

pub fn parse_comments(info: &Value) -> Vec<VideoComment> {
    info.get("comments")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .map(|c| VideoComment {
                    id: s(c, "id").unwrap_or_default(),
                    parent: s(c, "parent").filter(|p| p != "root"),
                    author: s(c, "author").unwrap_or_else(|| "[unknown]".into()),
                    text: s(c, "text").unwrap_or_default(),
                    like_count: c.get("like_count").and_then(Value::as_u64),
                    published_at: c.get("timestamp").and_then(Value::as_i64).and_then(rfc3339),
                    pinned: c.get("is_pinned").and_then(Value::as_bool).unwrap_or(false),
                    by_uploader: c
                        .get("author_is_uploader")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Does yt-dlp's message say that YouTube turned the request away, whatever
/// the video?
pub(crate) fn is_refusal(message: &str) -> bool {
    let low = message.to_ascii_lowercase();
    [
        "not a bot",
        "http error 403",
        "http error 429",
        "too many requests",
        "rate-limited by youtube",
        "available, try again later",
        "captcha",
    ]
    .iter()
    .any(|n| low.contains(n))
}

/// Does yt-dlp's message tell of a failure that may be over in a moment?
pub(crate) fn is_passing(message: &str) -> bool {
    let low = message.to_ascii_lowercase();
    [
        "http error 5",
        "timed out",
        "timeout",
        "did not finish in time",
        "unable to connect",
        "connection reset",
        "connection aborted",
        "getaddrinfo failed",
        "name resolution",
    ]
    .iter()
    .any(|n| low.contains(n))
}

/// What yt-dlp's error output means for the result.
pub fn classify_error(stderr: &str) -> (Status, String) {
    let message = stderr
        .lines()
        .rev()
        .find(|l| l.trim_start().starts_with("ERROR:"))
        .map(|l| l.trim_start().trim_start_matches("ERROR:").trim())
        .unwrap_or_else(|| stderr.lines().last().unwrap_or("").trim());
    // Drop the "[youtube] <id>: " prefix.
    let message = match message.split_once("]") {
        Some((head, rest)) if head.starts_with('[') => rest
            .trim_start()
            .split_once(": ")
            .map_or(rest.trim(), |(_, m)| m),
        _ => message,
    };
    let message = if message.is_empty() {
        "yt-dlp failed without an error message"
    } else {
        message
    };
    let low = message.to_ascii_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|n| low.contains(n));

    let status = if is_refusal(message) {
        Status::Blocked
    } else if has(&[
        "confirm your age",
        "age-restricted",
        "age restricted",
        "inappropriate for some users",
        "private video",
        "members-only",
        "members only",
        "join this channel",
        "channel's members",
        "been granted access",
        "sign in to",
        "login required",
        "requires payment",
    ]) {
        Status::LoginRequired
    } else if has(&[
        "in your country",
        "not available in your location",
        "geo restricted",
        "geo-restricted",
        "blocked it",
    ]) {
        Status::Blocked
    } else if has(&[
        "video unavailable",
        "has been removed",
        "does not exist",
        "no longer available",
        "is not available",
        "been terminated",
        "incomplete youtube id",
        "unable to recognize",
        "http error 404",
    ]) {
        Status::NotFound
    } else if has(&["timed out", "timeout"]) {
        Status::Timeout
    } else {
        Status::Error
    };
    (status, format!("yt-dlp: {message}"))
}

/// Did yt-dlp fail only because the video has nothing to download? The
/// metadata and captions can still be read then.
pub fn is_format_error(message: &str) -> bool {
    let low = message.to_ascii_lowercase();
    [
        "requested format is not available",
        "no video formats found",
        "only images are available",
    ]
    .iter()
    .any(|n| low.contains(n))
}

/// Is this a failure the user's own logged-in session could get past?
pub fn sign_in_could_help(status: Status, message: &str) -> bool {
    let low = message.to_ascii_lowercase();
    status == Status::LoginRequired || low.contains("sign in") || low.contains("http error 403")
}

/// A number with thousands separators: `12,345`.
pub(crate) fn count(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let cut: String = text.chars().take(max).collect();
        format!("{cut}…")
    }
}

/// A paragraph of transcript.
struct Block {
    start: f64,
    /// Set on the first block of a chapter.
    chapter: Option<String>,
    text: String,
}

/// Break a transcript into paragraphs: a new one at every chapter start
/// and at least once a minute.
fn blocks(info: &VideoInfo, segments: &[Segment]) -> Vec<Block> {
    let chapter_of = |start: f64| -> Option<usize> {
        info.chapters.iter().rposition(|c| start + 0.001 >= c.start)
    };
    let mut out: Vec<Block> = Vec::new();
    let mut current_chapter: Option<usize> = None;
    for seg in segments {
        let chapter = chapter_of(seg.start);
        let new_chapter = chapter != current_chapter;
        let too_long = out
            .last()
            .is_some_and(|b| seg.start - b.start >= BLOCK_SECONDS);
        if out.is_empty() || new_chapter || too_long {
            out.push(Block {
                start: seg.start,
                chapter: if new_chapter {
                    chapter.map(|i| info.chapters[i].title.clone())
                } else {
                    None
                },
                text: seg.text.clone(),
            });
            current_chapter = chapter;
        } else if let Some(last) = out.last_mut() {
            last.text.push(' ');
            last.text.push_str(&seg.text);
        }
    }
    out
}

/// Render a video: metadata, description, chapters, transcript, comments.
pub fn render(
    info: &VideoInfo,
    transcript: Option<&Transcript>,
    captions: (&[String], &[String]),
    comments: &[VideoComment],
) -> Rendered {
    let mut links = LinkSet::new();
    let at = |seconds: f64| format!("https://youtu.be/{}?t={}", info.id, seconds.max(0.0) as u64);

    let mut meta: Vec<String> = Vec::new();
    if let Some(c) = &info.channel {
        meta.push(format!("Channel: {c}"));
    }
    if let Some(p) = &info.published {
        meta.push(format!("Published: {p}"));
    }
    if let Some(d) = info.duration {
        meta.push(format!("Duration: {}", timestamp(d)));
    }
    if let Some(v) = info.view_count {
        meta.push(format!("Views: {}", count(v)));
    }
    if let Some(l) = info.like_count {
        meta.push(format!("Likes: {}", count(l)));
    }
    if let Some(live) = info.live_status.as_deref().filter(|s| *s != "not_live") {
        meta.push(format!("Live status: {live}"));
    }
    let meta = meta.join(" · ");

    let mut md = format!("# {}\n\n{meta}\n", info.title);
    let mut text = format!("{}\n{meta}\n", info.title);
    if let Some(u) = &info.channel_url {
        links.add(u, info.channel.as_deref().unwrap_or_default());
    }

    if !info.description.trim().is_empty() {
        let d = clip(info.description.trim(), MAX_DESCRIPTION_CHARS);
        md.push_str(&format!("\n## Description\n\n{d}\n"));
        text.push_str(&format!("\nDescription:\n{d}\n"));
        links.add_from_markdown(&d);
    }
    if !info.chapters.is_empty() {
        md.push_str("\n## Chapters\n\n");
        text.push_str("\nChapters:\n");
        for c in &info.chapters {
            md.push_str(&format!(
                "- [{}]({}) {}\n",
                timestamp(c.start),
                at(c.start),
                c.title
            ));
            text.push_str(&format!("{} {}\n", timestamp(c.start), c.title));
        }
    }

    let mut warnings = Vec::new();
    match transcript {
        Some(t) => {
            let kind = match t.kind {
                "auto" => "speech recognition",
                _ => "written captions",
            };
            md.push_str(&format!("\n## Transcript\n\n_{}, {kind}_\n", t.language));
            text.push_str(&format!("\nTranscript ({}, {kind}):\n", t.language));
            for block in blocks(info, &t.segments) {
                if let Some(chapter) = block.chapter.as_deref().filter(|c| !c.is_empty()) {
                    md.push_str(&format!("\n### {chapter}\n"));
                    text.push_str(&format!("\n{chapter}\n"));
                }
                md.push_str(&format!(
                    "\n**[{}]({})** {}\n",
                    timestamp(block.start),
                    at(block.start),
                    block.text
                ));
                text.push_str(&format!("[{}] {}\n", timestamp(block.start), block.text));
            }
            if t.segments.is_empty() {
                warnings.push("no_captions: the caption track is empty".to_string());
            }
        }
        None => {
            md.push_str("\n## Transcript\n\n_No captions are available for this video._\n");
            text.push_str("\nTranscript: no captions are available for this video.\n");
        }
    }

    if !comments.is_empty() {
        md.push_str(&format!("\n## Comments ({})\n", comments.len()));
        text.push_str(&format!("\nComments ({}):\n", comments.len()));
        for c in comments {
            let pad = if c.parent.is_some() { "  " } else { "" };
            let mut head = c.author.clone();
            if let Some(l) = c.like_count {
                head.push_str(&format!(" · {} likes", count(l)));
            }
            if c.by_uploader {
                head.push_str(" · uploader");
            }
            if c.pinned {
                head.push_str(" · pinned");
            }
            let body = c.text.split_whitespace().collect::<Vec<_>>().join(" ");
            md.push_str(&format!("\n{pad}- **{head}**\n{pad}  {body}\n"));
            text.push_str(&format!("\n{pad}{head}\n{pad}{body}\n"));
        }
    }

    let (manual, auto) = captions;
    let mut data = Map::new();
    data.insert("kind".into(), json!("video"));
    data.insert("video".into(), json!(info));
    data.insert("transcript".into(), json!(transcript));
    data.insert(
        "captions".into(),
        json!({
            "manual": manual,
            "auto": auto.iter().take(MAX_LISTED_AUTO_LANGS).collect::<Vec<_>>(),
            "auto_count": auto.len(),
        }),
    );
    if !comments.is_empty() {
        data.insert("comments".into(), json!(comments));
    }

    Rendered {
        title: Some(info.title.clone()),
        text: text.trim_end().to_string(),
        markdown: md.trim_end().to_string(),
        links: links.into_links(),
        data,
        warnings,
        canonical_url: Some(info.url.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn video_urls_yield_their_id() {
        for url in [
            "https://www.youtube.com/watch?v=jNQXAC9IVRw",
            "https://youtube.com/watch?v=jNQXAC9IVRw&t=5s&list=PLxyz",
            "https://m.youtube.com/watch?feature=share&v=jNQXAC9IVRw",
            "https://youtu.be/jNQXAC9IVRw",
            "https://youtu.be/jNQXAC9IVRw?si=abcdef",
            "https://www.youtube.com/shorts/jNQXAC9IVRw",
            "https://www.youtube.com/embed/jNQXAC9IVRw?autoplay=1",
            "https://www.youtube.com/live/jNQXAC9IVRw",
            "https://www.youtube-nocookie.com/embed/jNQXAC9IVRw",
            "https://music.youtube.com/watch?v=jNQXAC9IVRw",
        ] {
            assert_eq!(video_id(&u(url)).as_deref(), Some("jNQXAC9IVRw"), "{url}");
        }
    }

    #[test]
    fn other_urls_are_not_videos() {
        for url in [
            "https://www.youtube.com/",
            "https://www.youtube.com/@jawed",
            "https://www.youtube.com/channel/UC4QobU6STFB0P71PMvOGN5A",
            "https://www.youtube.com/playlist?list=PLxyz",
            "https://www.youtube.com/results?search_query=zoo",
            "https://www.youtube.com/watch?v=short",
            "https://www.youtube.com/watch?v=has%20space11",
            "https://www.youtube.com/watch",
            "https://example.com/watch?v=jNQXAC9IVRw",
            "https://notyoutube.com/watch?v=jNQXAC9IVRw",
        ] {
            assert_eq!(video_id(&u(url)), None, "{url}");
        }
    }

    fn tracks(manual: &[&str], auto: &[&str], language: Option<&str>) -> Value {
        let table = |langs: &[&str]| -> Value {
            langs
                .iter()
                .map(|l| (l.to_string(), json!([{"ext": "json3", "url": "https://x"}])))
                .collect::<Map<String, Value>>()
                .into()
        };
        json!({
            "subtitles": table(manual),
            "automatic_captions": table(auto),
            "language": language,
        })
    }

    fn pick(info: &Value, prefs: &[&str]) -> Option<(String, bool)> {
        let prefs: Vec<String> = prefs.iter().map(|p| p.to_string()).collect();
        choose_captions(info, &prefs).map(|c| (c.lang, c.auto))
    }

    #[test]
    fn written_captions_in_a_preferred_language_win() {
        let info = tracks(&["de", "en"], &["en", "de"], None);
        assert_eq!(pick(&info, &["en"]), Some(("en".into(), false)));
        assert_eq!(pick(&info, &["de", "en"]), Some(("de".into(), false)));
        // A regional variant counts for its language.
        let info = tracks(&["en-GB", "fr"], &[], None);
        assert_eq!(pick(&info, &["en"]), Some(("en-GB".into(), false)));
        // Written French does not beat a second-choice written language.
        assert_eq!(pick(&info, &["es", "fr"]), Some(("fr".into(), false)));
    }

    #[test]
    fn speech_recognition_is_the_fallback() {
        let info = tracks(&["fr"], &["de", "en", "en-orig", "fr"], Some("en"));
        // French is written, but English was asked for and is what is spoken.
        assert_eq!(pick(&info, &["en"]), Some(("en".into(), true)));
        // Without the marker nothing says which track is a translation.
        let info = tracks(&["fr"], &["de", "en"], None);
        assert_eq!(pick(&info, &["en"]), Some(("en".into(), true)));
        let info = tracks(&[], &["en", "es", "es-orig"], Some("es"));
        assert_eq!(pick(&info, &["es"]), Some(("es".into(), true)));
    }

    #[test]
    fn what_was_said_beats_a_machine_translation() {
        // A Spanish video: English exists only as YouTube's translation of
        // the recognised Spanish.
        let info = tracks(&[], &["en", "es", "es-orig", "fr"], Some("es"));
        assert_eq!(pick(&info, &["en"]), Some(("es".into(), true)));
        // Written Japanese beats translated English too.
        let info = tracks(&["ja"], &["en", "ja", "ja-orig"], Some("ja"));
        assert_eq!(pick(&info, &["en"]), Some(("ja".into(), false)));
        // The video's own language is taken first among written tracks.
        let info = tracks(&["de", "ja"], &[], Some("ja"));
        assert_eq!(pick(&info, &["en"]), Some(("ja".into(), false)));
        let info = tracks(&["de", "ja"], &[], None);
        assert_eq!(pick(&info, &["en"]), Some(("de".into(), false)));
    }

    #[test]
    fn a_machine_translation_is_the_last_resort() {
        // yt-dlp never reports this, but the order has to be total.
        assert_eq!(
            original_auto_tracks(&["en".into(), "xx-orig".into()]),
            Vec::<String>::new()
        );
        let info = tracks(&[], &["en", "fr", "xx-orig"], None);
        assert_eq!(pick(&info, &["fr"]), Some(("fr".into(), true)));
        assert_eq!(pick(&info, &["ja"]), Some(("en".into(), true)));
    }

    #[test]
    fn a_video_without_the_preferred_language_still_gets_a_transcript() {
        // Only Japanese exists: better than nothing, and reported as such.
        let info = tracks(&["ja"], &[], Some("ja"));
        assert_eq!(pick(&info, &["en"]), Some(("ja".into(), false)));
        let info = tracks(&[], &["ko", "ko-orig"], None);
        assert_eq!(pick(&info, &["en"]), Some(("ko".into(), true)));
        let info = tracks(&[], &["ko"], Some("ko"));
        assert_eq!(pick(&info, &["en"]), Some(("ko".into(), true)));
    }

    #[test]
    fn captions_that_stop_early_are_noticed() {
        let choice = CaptionChoice {
            lang: "en".into(),
            auto: false,
        };
        let seg = |start: f64| Segment {
            start,
            duration: 4.0,
            text: "words".into(),
        };
        let partial = Transcript::new(&choice, vec![seg(0.0), seg(100.0), seg(250.0)]);
        // 254 s of captions on a 90 minute talk.
        assert_eq!(stops_early(&partial, Some(5400.0)), Some(254.0));
        // Covering most of the video, a short video, or an unknown length.
        assert_eq!(stops_early(&partial, Some(400.0)), None);
        assert_eq!(stops_early(&partial, Some(100.0)), None);
        assert_eq!(stops_early(&partial, None), None);

        let info = tracks(&["en"], &["de", "en", "en-orig"], Some("en"));
        assert_eq!(
            spoken_alternative(&info, "en"),
            Some(CaptionChoice {
                lang: "en".into(),
                auto: true
            })
        );
        // A machine translation is not what was said.
        let info = tracks(&["de"], &["de", "en", "en-orig"], Some("en"));
        assert_eq!(spoken_alternative(&info, "de"), None);
    }

    #[test]
    fn no_tracks_means_no_captions() {
        assert_eq!(pick(&tracks(&[], &[], Some("en")), &["en"]), None);
        assert_eq!(pick(&json!({}), &["en"]), None);
        // Live chat replays and empty track lists are not captions.
        let info = json!({"subtitles": {"live_chat": [{"ext": "json"}], "en": []}});
        assert_eq!(pick(&info, &["en"]), None);
        assert_eq!(caption_languages(&info), (vec![], vec![]));
    }

    #[test]
    fn yt_dlp_errors_map_to_statuses() {
        let cases = [
            (
                "ERROR: [youtube] abc: Sign in to confirm your age. This video may be inappropriate for some users.",
                Status::LoginRequired,
            ),
            (
                "ERROR: [youtube] abc: Private video. Sign in if you've been granted access to this video",
                Status::LoginRequired,
            ),
            (
                "ERROR: [youtube] abc: Join this channel to get access to members-only content like this video.",
                Status::LoginRequired,
            ),
            (
                "ERROR: [youtube] abc: Sign in to confirm you’re not a bot. Use --cookies-from-browser",
                Status::Blocked,
            ),
            (
                "ERROR: [youtube] abc: Video unavailable. This content isn't available, try again later. The current session has been rate-limited by YouTube for up to an hour.",
                Status::Blocked,
            ),
            (
                "ERROR: [youtube] abc: Video unavailable. This content isn’t available, try again later.",
                Status::Blocked,
            ),
            (
                "ERROR: [youtube] abc: YouTube is requiring a captcha challenge before playback",
                Status::Blocked,
            ),
            (
                "ERROR: [youtube] abc: Video unavailable. This video is not available",
                Status::NotFound,
            ),
            (
                "ERROR: [youtube] abc: Video unavailable. The uploader has not made this video available in your country",
                Status::Blocked,
            ),
            (
                "ERROR: [youtube] abc: This video has been removed by the uploader",
                Status::NotFound,
            ),
            (
                "ERROR: unable to download video data: HTTP Error 429: Too Many Requests",
                Status::Blocked,
            ),
            (
                "ERROR: [youtube] abc: This live event will begin in 3 hours.",
                Status::Error,
            ),
            (
                "ERROR: [youtube:truncated_id] abc: Incomplete YouTube ID abc.",
                Status::NotFound,
            ),
            ("something broke with no marker", Status::Error),
        ];
        for (stderr, want) in cases {
            let (status, message) = classify_error(stderr);
            assert_eq!(status, want, "{stderr}");
            assert!(message.starts_with("yt-dlp: "), "{message}");
            assert!(!message.contains("[youtube]"), "{message}");
        }
        let (_, message) = classify_error(
            "WARNING: [youtube] No supported JavaScript runtime\nERROR: [youtube] abc: Private video. Sign in",
        );
        assert_eq!(message, "yt-dlp: Private video. Sign in");
        assert_eq!(
            classify_error("").1,
            "yt-dlp: yt-dlp failed without an error message"
        );
    }

    #[test]
    fn format_and_sign_in_failures_are_recognised() {
        let (_, m) = classify_error(
            "ERROR: [youtube] abc: Requested format is not available. Use --list-formats for a list of available formats",
        );
        assert!(is_format_error(&m), "{m}");
        let (_, m) = classify_error(
            "ERROR: [youtube] abc: No video formats found!; please report this issue",
        );
        assert!(is_format_error(&m), "{m}");
        let (status, m) = classify_error(
            "ERROR: [youtube] abc: Private video. Sign in if you've been granted access to this video",
        );
        assert!(!is_format_error(&m));
        assert!(sign_in_could_help(status, &m));
        // The bot check asks for a sign-in too.
        let (status, m) =
            classify_error("ERROR: [youtube] abc: Sign in to confirm you're not a bot.");
        assert_eq!(status, Status::Blocked);
        assert!(sign_in_could_help(status, &m));
        let (status, m) =
            classify_error("ERROR: [youtube] abc: Video unavailable. This video is not available");
        assert!(!sign_in_could_help(status, &m));
    }

    #[test]
    fn preferred_languages_match_by_base_language() {
        let prefs = vec!["en".to_string(), "pt-BR".to_string()];
        assert!(is_preferred("en", &prefs));
        assert!(is_preferred("en-GB", &prefs));
        assert!(is_preferred("en-orig", &prefs));
        assert!(is_preferred("pt", &prefs));
        assert!(!is_preferred("ja", &prefs));
        assert!(!is_preferred("en", &[]));
    }

    #[test]
    fn counts_are_grouped() {
        assert_eq!(count(0), "0");
        assert_eq!(count(999), "999");
        assert_eq!(count(1000), "1,000");
        assert_eq!(count(451901301), "451,901,301");
    }
}
