//! The YouTube adapter end to end, with a stand-in for yt-dlp.
//!
//! This test binary has its own `main` (`harness = false`): started with
//! yt-dlp's arguments it *is* the fake yt-dlp (see
//! `common/fake_yt_dlp.rs`), otherwise it runs the tests below. The
//! adapter is pointed at this binary through `youtube.yt_dlp_path`, so the
//! real argument building, process handling, file handling and parsing all
//! run; only YouTube itself is made up. Nothing here touches the network.

mod common;

use common::fake_yt_dlp::{self as fake, LoggedRun};
use common::test_config;
use libtest_mimic::{Arguments, Trial};
use scrapr_core::{
    AdapterKind, Config, FetchOptions, FetchResult, Method, Mode, Paths, Scrapr, SelectorSpec,
    Status,
};
use std::future::Future;
use std::path::Path;
use std::process::ExitCode;
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// The value of the session cookie in these tests. It must never show up
/// in a result, in yt-dlp's arguments, or in a file left behind.
const SESSION: &str = "s3cr3t-youtube-session";

fn block_on<F: Future<Output = ()>>(test: F) {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(test);
}

macro_rules! trials {
    ($($name:ident),* $(,)?) => {
        vec![$(Trial::test(stringify!($name), || {
            block_on($name());
            Ok(())
        })),*]
    };
}

fn main() -> ExitCode {
    if fake::is_invocation() {
        return fake::run();
    }
    let args = Arguments::from_args();
    let tests = trials![
        a_captioned_video_becomes_a_transcript,
        every_way_of_writing_a_video_url_reaches_the_same_video,
        speech_recognition_is_used_when_nobody_wrote_captions,
        a_video_without_captions_is_still_a_result,
        caption_languages_follow_the_preference,
        a_bad_language_code_never_reaches_yt_dlp,
        comments_are_fetched_on_request,
        a_removed_video_is_not_found,
        a_private_video_needs_a_sign_in,
        the_session_is_handed_over_only_when_youtube_asks,
        a_bot_check_is_reported_as_blocked,
        a_hung_yt_dlp_is_stopped,
        videos_without_downloadable_formats_are_still_read,
        captions_that_stop_early_give_way_to_speech_recognition,
        a_refused_caption_download_is_a_warning,
        output_that_is_not_metadata_is_an_error,
        a_missing_yt_dlp_is_reported,
        forced_modes_and_selectors_are_reported_as_unused,
        video_results_are_cached,
        extra_arguments_and_the_proxy_reach_every_run,
    ];
    libtest_mimic::run(&args, tests).exit_code()
}

fn config() -> Config {
    let mut c = test_config();
    c.youtube.yt_dlp_path = Some(std::env::current_exe().expect("this test binary"));
    c.youtube.timeout_secs = 30;
    c
}

async fn engine_with(config: Config) -> (Scrapr, TempDir) {
    let home = tempfile::tempdir().expect("temp home");
    let engine = Scrapr::new(config, Paths::with_home(home.path()))
        .await
        .expect("engine");
    (engine, home)
}

async fn engine() -> (Scrapr, TempDir) {
    engine_with(config()).await
}

/// An engine whose cookie file holds a logged-in YouTube session. The
/// cookie file lives outside the engine's home.
async fn engine_with_session() -> (Scrapr, TempDir, TempDir) {
    let elsewhere = tempfile::tempdir().expect("temp dir");
    let cookies = elsewhere.path().join("cookies.txt");
    std::fs::write(
        &cookies,
        format!(
            "# Netscape HTTP Cookie File\n\
             .youtube.com\tTRUE\t/\tTRUE\t4102444800\tSID\t{SESSION}\n\
             .youtube.com\tTRUE\t/\tTRUE\t4102444800\tPREF\tf6=40000000\n\
             .example.org\tTRUE\t/\tFALSE\t4102444800\tunrelated\tother-site-cookie\n"
        ),
    )
    .unwrap();
    let mut c = config();
    c.cookie_file = Some(cookies);
    let (engine, home) = engine_with(c).await;
    (engine, home, elsewhere)
}

fn opts() -> FetchOptions {
    FetchOptions {
        use_cache: false,
        ..FetchOptions::default()
    }
}

fn watch(id: &str) -> String {
    format!("https://www.youtube.com/watch?v={id}")
}

fn has_warning(r: &FetchResult, start: &str) -> bool {
    r.warnings.iter().any(|w| w.starts_with(start))
}

fn runs(home: &TempDir) -> Vec<LoggedRun> {
    fake::logged_runs(home.path())
}

/// Every file under `dir`, recursively.
fn files_under(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(files_under(&path));
        } else {
            out.push(path);
        }
    }
    out
}

/// Nothing is left in the home that a fetch should have cleaned up: no
/// work directory, no cookie file, the session cookie's value nowhere.
fn assert_nothing_left_behind(home: &TempDir) {
    let tmp = home.path().join("tmp");
    let leftovers: Vec<_> = std::fs::read_dir(&tmp)
        .map(|d| d.flatten().map(|e| e.file_name()).collect())
        .unwrap_or_default();
    assert!(leftovers.is_empty(), "work directories left: {leftovers:?}");
    for file in files_under(home.path()) {
        assert_ne!(
            file.file_name().and_then(|n| n.to_str()),
            Some("cookies.txt"),
            "{}",
            file.display()
        );
        let bytes = std::fs::read(&file).unwrap_or_default();
        assert!(
            !String::from_utf8_lossy(&bytes).contains(SESSION),
            "the session cookie is in {}",
            file.display()
        );
    }
}

fn assert_no_secret(r: &FetchResult) {
    let all = serde_json::to_string(r).unwrap();
    assert!(!all.contains(SESSION), "the session cookie leaked: {all}");
}

// ---- transcripts ------------------------------------------------------------

async fn a_captioned_video_becomes_a_transcript() {
    let (engine, home) = engine().await;
    let url = watch(fake::CAPTIONED);
    let r = engine.fetch(&url, &opts()).await;

    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert_eq!(r.method, Method::YtDlp);
    assert_eq!(r.adapter, AdapterKind::Youtube);
    assert_eq!(r.url, url);
    assert_eq!(r.final_url, url);
    assert_eq!(r.http_status, None, "yt-dlp reports no HTTP status");
    assert_eq!(r.title.as_deref(), Some("Me at the zoo"));
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    assert!(r.error.is_none());

    assert_eq!(r.data["kind"], "video");
    assert_eq!(r.data["video"]["id"], fake::CAPTIONED);
    assert_eq!(r.data["video"]["channel"], "jawed");
    let transcript = &r.data["transcript"];
    assert_eq!(transcript["language"], "en");
    assert_eq!(transcript["kind"], "manual");
    let segments = transcript["segments"].as_array().expect("segments");
    assert!(segments.len() >= 5, "{segments:?}");
    for s in segments {
        assert!(s["start"].is_number() && s["duration"].is_number(), "{s}");
        assert!(s["text"].as_str().is_some_and(|t| !t.is_empty()), "{s}");
    }
    let said = transcript["text"].as_str().unwrap_or_default();
    assert!(said.contains("elephants"), "{said}");
    assert!(
        r.text.contains("in front of the elephants"),
        "the transcript is part of the text: {}",
        r.text
    );
    assert!(r.markdown.contains("# Me at the zoo"), "{}", r.markdown);
    assert!(
        r.content_hash
            .as_deref()
            .is_some_and(|h| h.starts_with("sha256:")),
        "{:?}",
        r.content_hash
    );

    // Two short runs: the metadata, then the one caption track.
    let runs = runs(&home);
    assert_eq!(runs.len(), 2, "{runs:#?}");
    let first = &runs[0];
    assert!(first.has("--ignore-config") && first.has("--dump-single-json"));
    assert!(first.has("--no-playlist") && first.has("--skip-download"));
    assert_eq!(first.target(), Some(url.as_str()));
    assert_eq!(
        first.args.last().map(String::as_str),
        Some(url.as_str()),
        "the address is the last argument, after `--`"
    );
    assert!(!first.has("--cookies"), "a public video needs no account");
    assert!(!first.has("--write-comments"));
    assert!(!first.has("--ignore-no-formats-error"));
    let cache_dir = first.value_of("--cache-dir").unwrap_or_default();
    assert!(
        Path::new(cache_dir).starts_with(home.path()),
        "yt-dlp's cache stays in scrapr's home: {cache_dir}"
    );
    let second = &runs[1];
    assert!(second.has("--load-info-json") && second.has("--write-subs"));
    assert!(!second.has("--write-auto-subs") && !second.has("--cookies"));
    assert_eq!(second.value_of("--sub-langs"), Some("en"));
    assert_eq!(second.value_of("--sub-format"), Some("json3/vtt/best"));
    assert_eq!(
        second.target(),
        None,
        "the second run makes no page request"
    );

    assert_nothing_left_behind(&home);
}

async fn every_way_of_writing_a_video_url_reaches_the_same_video() {
    let (engine, home) = engine().await;
    let id = fake::CAPTIONED;
    let forms = [
        format!("https://youtu.be/{id}?si=TrackingToken123"),
        format!("https://www.youtube.com/shorts/{id}"),
        format!("https://m.youtube.com/watch?v={id}&list=PL0123456789&index=3&t=5s"),
        format!("https://www.youtube.com/embed/{id}?autoplay=1"),
        format!("youtube.com/live/{id}"),
        format!("https://music.youtube.com/watch?v={id}&feature=share"),
        format!("https://www.youtube-nocookie.com/embed/{id}"),
    ];
    for url in &forms {
        let r = engine.fetch(url, &opts()).await;
        assert_eq!(r.status, Status::Ok, "{url}: {:?}", r.error);
        assert_eq!(r.adapter, AdapterKind::Youtube, "{url}");
        assert_eq!(r.final_url, watch(id), "{url}");
    }
    // yt-dlp only ever sees the plain watch address: no playlist, no
    // tracking token, nothing of the URL as it was typed.
    let canonical = watch(id);
    for run in runs(&home) {
        if run.has("--dump-single-json") {
            assert_eq!(run.target(), Some(canonical.as_str()));
        }
        assert!(
            !run.args
                .iter()
                .any(|a| a.contains("TrackingToken123") || a.contains("PL0123456789")),
            "{:?}",
            run.args
        );
    }
}

async fn speech_recognition_is_used_when_nobody_wrote_captions() {
    let (engine, home) = engine().await;
    let r = engine.fetch(&watch(fake::AUTO_ONLY), &opts()).await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    let transcript = &r.data["transcript"];
    assert_eq!(transcript["kind"], "auto");
    assert_eq!(transcript["language"], "en");
    let said = transcript["text"].as_str().unwrap_or_default();
    assert!(
        said.starts_with("I want to introduce uh someone who's going to introduce our keynote"),
        "{said}"
    );
    assert_eq!(
        said.matches("going to introduce our keynote speaker")
            .count(),
        1,
        "the rolling captions are de-duplicated"
    );
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    assert_eq!(r.data["captions"]["manual"], serde_json::json!([]));

    let runs = runs(&home);
    assert_eq!(runs.len(), 2);
    assert!(runs[1].has("--write-auto-subs") && !runs[1].has("--write-subs"));
    assert_eq!(
        runs[1].value_of("--sub-langs"),
        Some("en"),
        "the spoken language, not a translation"
    );
    assert_nothing_left_behind(&home);
}

async fn a_video_without_captions_is_still_a_result() {
    let (engine, home) = engine().await;
    let r = engine.fetch(&watch(fake::NO_CAPTIONS), &opts()).await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert_eq!(r.warnings, ["no_captions: this video has no captions"]);
    assert!(r.data["transcript"].is_null());
    assert_eq!(r.data["video"]["id"], fake::NO_CAPTIONS);
    assert!(
        r.text.contains("Test video noCaptions1"),
        "the metadata is still content: {}",
        r.text
    );
    assert_eq!(runs(&home).len(), 1, "no caption run without captions");
}

async fn caption_languages_follow_the_preference() {
    let (engine, home) = engine().await;

    // Asked for German, and the video has it.
    let german = FetchOptions {
        languages: vec!["de".into()],
        ..opts()
    };
    let r = engine.fetch(&watch(fake::CAPTIONED), &german).await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert_eq!(r.data["transcript"]["language"], "de");
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);

    // English is preferred by default; this video only has Japanese.
    let r = engine.fetch(&watch(fake::FOREIGN), &opts()).await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert_eq!(r.data["transcript"]["language"], "ja");
    assert_eq!(
        r.warnings,
        ["caption_language: no captions in en; using `ja`"]
    );

    // The configured preference counts when the caller gives none.
    let mut c = config();
    c.youtube.languages = vec!["ja".into(), "en".into()];
    let (japanese_first, other_home) = engine_with(c).await;
    let r = japanese_first.fetch(&watch(fake::FOREIGN), &opts()).await;
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);

    let langs: Vec<String> = runs(&home)
        .iter()
        .chain(runs(&other_home).iter())
        .filter_map(|r| r.value_of("--sub-langs").map(str::to_string))
        .collect();
    assert_eq!(langs, ["de", "ja", "ja"]);
}

async fn a_bad_language_code_never_reaches_yt_dlp() {
    let (engine, home) = engine().await;
    for bad in ["en,de", "en --exec calc", "all", ".*", ""] {
        let o = FetchOptions {
            languages: vec![bad.into()],
            ..opts()
        };
        let r = engine.fetch(&watch(fake::CAPTIONED), &o).await;
        if bad == "all" {
            // A plain word is a valid code as far as its shape goes: the
            // video simply has no such track.
            assert_eq!(r.status, Status::Ok, "{bad}: {:?}", r.error);
            continue;
        }
        assert_eq!(r.status, Status::Error, "{bad}");
        assert!(
            r.error
                .as_deref()
                .is_some_and(|e| e.contains("not a caption language code")),
            "{bad}: {:?}",
            r.error
        );
    }
    for run in runs(&home) {
        assert!(
            !run.args.iter().any(|a| a.contains("calc") || a == ".*"),
            "{:?}",
            run.args
        );
    }
}

async fn comments_are_fetched_on_request() {
    let (engine, home) = engine().await;
    let with_comments = FetchOptions {
        comments: true,
        limit: Some(3),
        ..opts()
    };
    let r = engine.fetch(&watch(fake::CAPTIONED), &with_comments).await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    let comments = r.data["comments"].as_array().expect("comments");
    assert_eq!(comments.len(), 3);
    assert_eq!(comments[0]["author"], "@first");
    assert!(r.text.contains("The first comment."), "{}", r.text);

    let r = engine.fetch(&watch(fake::CAPTIONED), &opts()).await;
    assert!(
        r.data.get("comments").is_none(),
        "no comments unless asked for"
    );

    let runs = runs(&home);
    let first = &runs[0];
    assert!(first.has("--write-comments"));
    assert_eq!(
        first.value_of("--extractor-args"),
        Some("youtube:max_comments=3,all,0,0;comment_sort=top")
    );
    assert!(!runs[2].has("--write-comments"));
}

// ---- failures ---------------------------------------------------------------

async fn a_removed_video_is_not_found() {
    let (engine, home) = engine().await;
    let r = engine.fetch(&watch(fake::GONE), &opts()).await;
    assert_eq!(r.status, Status::NotFound);
    assert_eq!(r.method, Method::YtDlp);
    assert_eq!(r.adapter, AdapterKind::Youtube);
    assert_eq!(r.error.as_deref(), Some("yt-dlp: Video unavailable"));
    assert_eq!(r.text, "");
    assert!(r.content_hash.is_none());
    assert_eq!(r.data, serde_json::json!({}));
    assert_nothing_left_behind(&home);
}

async fn a_private_video_needs_a_sign_in() {
    let (engine, home) = engine().await;
    let r = engine.fetch(&watch(fake::PRIVATE), &opts()).await;
    assert_eq!(r.status, Status::LoginRequired);
    let error = r.error.as_deref().unwrap_or_default();
    assert!(error.starts_with("yt-dlp: Private video."), "{error}");
    assert!(error.contains("`scrapr login youtube`"), "{error}");
    assert_eq!(r.text, "");
    let runs = runs(&home);
    assert_eq!(runs.len(), 1);
    assert!(!runs[0].has("--cookies"));
}

async fn the_session_is_handed_over_only_when_youtube_asks() {
    let (engine, home, _elsewhere) = engine_with_session().await;

    // A public video: the account stays out of it.
    let r = engine.fetch(&watch(fake::CAPTIONED), &opts()).await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
    let public_runs = runs(&home);
    assert_eq!(public_runs.len(), 2);
    assert!(public_runs.iter().all(|r| !r.has("--cookies")));

    // A private one: asked without the account first, then with it.
    let r = engine.fetch(&watch(fake::PRIVATE), &opts()).await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert!(has_warning(&r, "youtube_session:"), "{:?}", r.warnings);
    assert_eq!(r.data["video"]["id"], fake::PRIVATE);
    assert_eq!(r.data["transcript"]["kind"], "manual");
    assert_no_secret(&r);

    let all = runs(&home);
    let private_runs = &all[2..];
    assert_eq!(private_runs.len(), 3, "{private_runs:#?}");
    assert_eq!(private_runs[0].cookie_file_had_login, None);
    assert_eq!(private_runs[1].cookie_file_had_login, Some(true));
    assert_eq!(
        private_runs[2].cookie_file_had_login,
        Some(true),
        "the caption download of a private video needs the session too"
    );
    for run in private_runs {
        if let Some(file) = run.value_of("--cookies") {
            assert!(
                Path::new(file).starts_with(home.path().join("tmp")),
                "the temporary cookie file lives in scrapr's home: {file}"
            );
        }
        assert!(
            !run.args.iter().any(|a| a.contains(SESSION)),
            "cookie values are never arguments"
        );
    }
    // The temporary cookie file is gone, and so is the work directory.
    assert_nothing_left_behind(&home);
}

async fn a_bot_check_is_reported_as_blocked() {
    let (engine, home) = engine().await;
    let r = engine.fetch(&watch(fake::BOT_CHECK), &opts()).await;
    assert_eq!(r.status, Status::Blocked);
    let error = r.error.as_deref().unwrap_or_default();
    assert!(error.contains("not a bot"), "{error}");
    assert!(error.contains("`scrapr login youtube`"), "{error}");
    assert_eq!(runs(&home).len(), 1, "no retries against a bot check");

    // With a session it is tried once more, and the refusal is final.
    let (engine, home, _elsewhere) = engine_with_session().await;
    let r = engine.fetch(&watch(fake::BOT_CHECK), &opts()).await;
    assert_eq!(r.status, Status::Blocked);
    let error = r.error.as_deref().unwrap_or_default();
    assert!(
        error.ends_with("your saved YouTube session did not get access either"),
        "{error}"
    );
    assert_eq!(runs(&home).len(), 2);
    assert_no_secret(&r);
    assert_nothing_left_behind(&home);
}

async fn a_hung_yt_dlp_is_stopped() {
    let mut c = config();
    c.youtube.timeout_secs = 1;
    let (engine, home) = engine_with(c).await;
    let started = Instant::now();
    let r = engine.fetch(&watch(fake::SLOW), &opts()).await;
    let took = started.elapsed();
    assert_eq!(r.status, Status::Timeout);
    assert_eq!(r.error.as_deref(), Some("yt-dlp did not finish within 1 s"));
    assert!(took < Duration::from_secs(20), "took {took:?}");
    assert_nothing_left_behind(&home);
}

async fn videos_without_downloadable_formats_are_still_read() {
    let (engine, home) = engine().await;
    let r = engine.fetch(&watch(fake::NO_FORMATS), &opts()).await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert_eq!(r.data["transcript"]["kind"], "manual");
    let runs = runs(&home);
    assert_eq!(runs.len(), 3);
    assert!(!runs[0].has("--ignore-no-formats-error"));
    assert!(runs[1].has("--ignore-no-formats-error"));
}

async fn captions_that_stop_early_give_way_to_speech_recognition() {
    let (engine, home) = engine().await;
    let r = engine.fetch(&watch(fake::PARTIAL), &opts()).await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert_eq!(
        r.warnings,
        [
            "captions_incomplete: the written `en` captions stop at 0:50 of 10:00; speech \
             recognition is used instead"
        ]
    );
    let transcript = &r.data["transcript"];
    assert_eq!(transcript["kind"], "auto");
    assert_eq!(transcript["segments"].as_array().map(Vec::len), Some(59));
    assert!(
        transcript["text"]
            .as_str()
            .is_some_and(|t| t.contains("recognised line 59") && !t.contains("written line")),
        "{transcript}"
    );
    let runs = runs(&home);
    assert_eq!(runs.len(), 3);
    assert!(runs[1].has("--write-subs"));
    assert!(runs[2].has("--write-auto-subs"));
    assert_nothing_left_behind(&home);
}

async fn a_refused_caption_download_is_a_warning() {
    let (engine, _home) = engine().await;
    let r = engine.fetch(&watch(fake::CAPTION_429), &opts()).await;
    assert_eq!(
        r.status,
        Status::Ok,
        "the video's metadata is real content: {:?}",
        r.error
    );
    assert!(r.data["transcript"].is_null());
    assert_eq!(
        r.warnings,
        [
            "captions_failed: yt-dlp: Unable to download video subtitles for 'en': HTTP Error \
             429: Too Many Requests"
        ]
    );
}

async fn output_that_is_not_metadata_is_an_error() {
    let (engine, _home) = engine().await;
    let r = engine.fetch(&watch(fake::GARBAGE), &opts()).await;
    assert_eq!(r.status, Status::Error);
    assert_eq!(
        r.error.as_deref(),
        Some("yt-dlp did not print the video's metadata as JSON")
    );
    assert_eq!(r.text, "");
}

async fn a_missing_yt_dlp_is_reported() {
    let mut c = config();
    c.youtube.yt_dlp_path = Some(std::env::temp_dir().join("scrapr-test-no-such-yt-dlp.exe"));
    let (engine, _home) = engine_with(c).await;
    let r = engine.fetch(&watch(fake::CAPTIONED), &opts()).await;
    assert_eq!(r.status, Status::Error);
    assert_eq!(r.adapter, AdapterKind::Youtube);
    let error = r.error.as_deref().unwrap_or_default();
    assert!(error.starts_with("yt-dlp was not found"), "{error}");
    assert!(error.contains("youtube.yt_dlp_path"), "{error}");
}

// ---- options ----------------------------------------------------------------

async fn forced_modes_and_selectors_are_reported_as_unused() {
    let (engine, _home) = engine().await;
    let o = FetchOptions {
        mode: Mode::Browser,
        selectors: vec![SelectorSpec::text("h1")],
        ..opts()
    };
    let r = engine.fetch(&watch(fake::CAPTIONED), &o).await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    assert_eq!(r.method, Method::YtDlp);
    assert!(has_warning(&r, "mode_ignored:"), "{:?}", r.warnings);
    assert!(has_warning(&r, "selectors_ignored:"), "{:?}", r.warnings);
}

async fn video_results_are_cached() {
    let mut c = config();
    c.cache.enabled = true;
    let (engine, home) = engine_with(c).await;
    let cached = FetchOptions::default();
    let first = engine.fetch(&watch(fake::CAPTIONED), &cached).await;
    let second = engine.fetch(&watch(fake::CAPTIONED), &cached).await;
    assert_eq!(first.status, Status::Ok, "{:?}", first.error);
    assert!(!first.cached);
    assert!(second.cached);
    assert_eq!(second.content_hash, first.content_hash);
    assert_eq!(second.data, first.data);
    assert_eq!(runs(&home).len(), 2, "the second fetch ran nothing");

    // Other options are another question; failures are not cached.
    let german = FetchOptions {
        languages: vec!["de".into()],
        ..FetchOptions::default()
    };
    assert!(!engine.fetch(&watch(fake::CAPTIONED), &german).await.cached);
    assert!(!engine.fetch(&watch(fake::GONE), &cached).await.cached);
    assert!(!engine.fetch(&watch(fake::GONE), &cached).await.cached);
    engine.shutdown().await;
}

async fn extra_arguments_and_the_proxy_reach_every_run() {
    let mut c = config();
    c.youtube.extra_args = vec!["--js-runtimes".into(), "node".into()];
    c.proxy = Some("http://127.0.0.1:9".into());
    let (engine, home) = engine_with(c).await;
    let r = engine.fetch(&watch(fake::CAPTIONED), &opts()).await;
    assert_eq!(r.status, Status::Ok, "{:?}", r.error);
    let runs = runs(&home);
    assert_eq!(runs.len(), 2);
    for run in &runs {
        assert_eq!(run.value_of("--js-runtimes"), Some("node"));
        assert_eq!(run.value_of("--proxy"), Some("http://127.0.0.1:9"));
    }
    // In the first run they come before the `--` that ends the options.
    let first = &runs[0].args;
    let extra = first.iter().position(|a| a == "--js-runtimes").unwrap();
    let end = first.iter().position(|a| a == "--").unwrap();
    assert!(extra < end, "{first:?}");
}
