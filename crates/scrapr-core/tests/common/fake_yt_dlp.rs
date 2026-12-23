//! A stand-in for yt-dlp, so the YouTube adapter can be tested end to end
//! without the network.
//!
//! A test binary built with `harness = false` plays the part itself: when
//! it is started with yt-dlp's arguments (scrapr always passes
//! `--ignore-config`), [`run`] answers the way yt-dlp does, for a handful
//! of made-up videos. The metadata and caption files are the stored
//! fixtures (real yt-dlp output for one public video), adjusted per video.
//!
//! Every invocation is logged, one JSON object per line, to
//! `fake-yt-dlp.log` next to the `--cache-dir` it was given, i.e. in the
//! scrapr home of the test. Cookie values are never logged: only whether
//! the cookie file was there and held a login.

use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

/// The fixture video: written captions in `en` and `de`, chapters.
pub const CAPTIONED: &str = "jNQXAC9IVRw";
/// Speech recognition only (`en`), plus machine translations.
pub const AUTO_ONLY: &str = "autoOnly001";
pub const NO_CAPTIONS: &str = "noCaptions1";
/// Written captions in Japanese only.
pub const FOREIGN: &str = "foreign0001";
/// Private: needs a logged-in session.
pub const PRIVATE: &str = "private0001";
/// Removed.
pub const GONE: &str = "gone0000001";
/// YouTube asks to prove you are not a bot, session or not.
pub const BOT_CHECK: &str = "botcheck001";
/// How the ids of videos begin that YouTube shows to nobody without a login:
/// it asks visitors to prove that they are not a bot.
pub const NO_VISITORS: &str = "novisitors";
/// yt-dlp hangs.
pub const SLOW: &str = "slow0000001";
/// Nothing to download; readable with `--ignore-no-formats-error`.
pub const NO_FORMATS: &str = "noformats01";
/// Ten minutes long; the written captions cover the first 50 seconds.
pub const PARTIAL: &str = "partial0001";
/// The same, with the recognised speech refused with HTTP 429.
pub const PARTIAL_429: &str = "partial4290";
/// The caption download is refused with HTTP 429.
pub const CAPTION_429: &str = "caption4290";
/// The caption download fails with HTTP 503.
pub const CAPTION_503: &str = "caption5030";
/// The metadata is refused with HTTP 403.
pub const FORBIDDEN: &str = "forbidden01";
/// The metadata, or only the captions, are refused with HTTP 403 without a
/// login.
pub const FORBIDDEN_TO_VISITORS: &str = "visitors403";
pub const CAPTION_403: &str = "caption4030";
/// YouTube wants fewer requests, and says so in its own words.
pub const RATE_LIMITED: &str = "ratelimited";
pub const CAPTCHA: &str = "captcha0001";
/// yt-dlp prints something that is not JSON.
pub const GARBAGE: &str = "garbage0001";

const INFO: &str = include_str!("../fixtures/youtube/info.json");
const CAPTIONS_JSON3: &str = include_str!("../fixtures/youtube/captions_manual.en.json3");
const CAPTIONS_VTT: &str = include_str!("../fixtures/youtube/captions_auto.en.vtt");

/// The warning real yt-dlp prints on every run on a machine without deno.
const JS_WARNING: &str = "WARNING: [youtube] No supported JavaScript runtime could be found. Only \
                          deno is enabled by default; to use another runtime add  --js-runtimes \
                          RUNTIME[:PATH]  to your command/config.";

/// Was this process started as yt-dlp?
pub fn is_invocation() -> bool {
    std::env::args().any(|a| a == "--ignore-config")
}

/// The log of a test's fake yt-dlp runs.
pub fn log_path(home: &Path) -> PathBuf {
    home.join("fake-yt-dlp.log")
}

/// The arguments of every run logged under `home`, in order.
pub fn logged_runs(home: &Path) -> Vec<LoggedRun> {
    let Ok(text) = std::fs::read_to_string(log_path(home)) else {
        return Vec::new();
    };
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let v: Value = serde_json::from_str(l).expect("a log line");
            LoggedRun {
                args: v["args"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|s| s.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default(),
                cookie_file_had_login: v["cookies"]["has_login"].as_bool(),
            }
        })
        .collect()
}

#[derive(Debug, Clone)]
pub struct LoggedRun {
    pub args: Vec<String>,
    /// `None`: no `--cookies` was passed. Otherwise whether the file was
    /// there and held a login cookie.
    pub cookie_file_had_login: Option<bool>,
}

impl LoggedRun {
    pub fn has(&self, flag: &str) -> bool {
        self.args.iter().any(|a| a == flag)
    }

    pub fn value_of(&self, flag: &str) -> Option<&str> {
        let at = self.args.iter().position(|a| a == flag)?;
        self.args.get(at + 1).map(String::as_str)
    }

    /// What was asked for after `--`.
    pub fn target(&self) -> Option<&str> {
        let at = self.args.iter().position(|a| a == "--")?;
        self.args.get(at + 1).map(String::as_str)
    }
}

struct Call {
    args: Vec<String>,
}

impl Call {
    fn has(&self, flag: &str) -> bool {
        self.args.iter().any(|a| a == flag)
    }

    fn value_of(&self, flag: &str) -> Option<String> {
        let at = self.args.iter().position(|a| a == flag)?;
        self.args.get(at + 1).cloned()
    }
}

fn fail(message: &str) -> ExitCode {
    eprintln!("{JS_WARNING}");
    eprintln!("{message}");
    ExitCode::from(1)
}

fn json3(lines: usize, seconds_each: u64, what: &str) -> String {
    let events: Vec<Value> = (0..lines as u64)
        .map(|i| {
            json!({
                "tStartMs": i * seconds_each * 1000,
                "dDurationMs": seconds_each * 1000,
                "segs": [{"utf8": format!("{what} line {}", i + 1)}],
            })
        })
        .collect();
    json!({"wireMagic": "pb3", "events": events}).to_string()
}

fn track(id: &str, lang: &str) -> Value {
    json!([
        {"ext": "json3", "url": format!("https://www.youtube.com/api/timedtext?v={id}&lang={lang}&fmt=json3")},
        {"ext": "vtt", "url": format!("https://www.youtube.com/api/timedtext?v={id}&lang={lang}&fmt=vtt")},
    ])
}

/// The metadata of a made-up video: the fixture's, adjusted.
fn info_for(id: &str) -> Value {
    let mut info: Value = serde_json::from_str(INFO).expect("the fixture is JSON");
    if id == CAPTIONED {
        return info;
    }
    info["id"] = json!(id);
    info["webpage_url"] = json!(format!("https://www.youtube.com/watch?v={id}"));
    info["chapters"] = Value::Null;
    info["title"] = json!(format!("Test video {id}"));
    match id {
        AUTO_ONLY => {
            info["language"] = json!("en");
            info["subtitles"] = json!({});
            info["automatic_captions"] = json!({
                "en-orig": track(id, "en-orig"),
                "en": track(id, "en"),
                "fr": track(id, "fr"),
                "de": track(id, "de"),
            });
        }
        NO_CAPTIONS => {
            info["subtitles"] = json!({});
            info["automatic_captions"] = json!({});
        }
        FOREIGN => {
            info["language"] = json!("ja");
            info["subtitles"] = json!({"ja": track(id, "ja")});
            info["automatic_captions"] = json!({});
        }
        PARTIAL | PARTIAL_429 => {
            info["duration"] = json!(600);
            info["duration_string"] = json!("10:00");
            info["language"] = json!("en");
            info["subtitles"] = json!({"en": track(id, "en")});
            info["automatic_captions"] = json!({
                "en-orig": track(id, "en-orig"),
                "en": track(id, "en"),
                "es": track(id, "es"),
            });
        }
        _ => {
            info["subtitles"] = json!({"en": track(id, "en")});
            info["automatic_captions"] = json!({});
        }
    }
    info
}

fn comments(n: usize) -> Value {
    let all = [
        (
            "Ugw1",
            "@first",
            "The first comment.\nWith a second line.",
            1200,
            true,
        ),
        ("Ugw2", "@second", "Second!", 300, false),
        ("Ugw3", "@third", "A third opinion.", 12, false),
        ("Ugw4", "@fourth", "Fourth.", 3, false),
        ("Ugw5", "@fifth", "Fifth.", 0, false),
    ];
    Value::Array(
        all.iter()
            .take(n)
            .map(|(id, author, text, likes, pinned)| {
                json!({
                    "id": id, "parent": "root", "author": author, "text": text,
                    "like_count": likes, "timestamp": 1_700_000_000, "is_pinned": pinned,
                    "author_is_uploader": false,
                })
            })
            .collect(),
    )
}

/// The first run: the metadata of the video named after `--`.
fn dump_info(call: &Call, logged_in: bool) -> ExitCode {
    let target = call
        .args
        .iter()
        .position(|a| a == "--")
        .and_then(|at| call.args.get(at + 1))
        .cloned()
        .unwrap_or_default();
    let Some(id) = target.strip_prefix("https://www.youtube.com/watch?v=") else {
        return fail(&format!(
            "ERROR: fake yt-dlp: expected a plain watch URL after `--`, got `{target}`"
        ));
    };
    match id {
        GONE => return fail(&format!("ERROR: [youtube] {id}: Video unavailable")),
        PRIVATE if !logged_in => {
            return fail(&format!(
                "ERROR: [youtube] {id}: Private video. Sign in if you've been granted access to \
                 this video"
            ));
        }
        _ if id == BOT_CHECK || (id.starts_with(NO_VISITORS) && !logged_in) => {
            return fail(&format!(
                "ERROR: [youtube] {id}: Sign in to confirm you're not a bot. Use \
                 --cookies-from-browser or --cookies for the authentication. See  \
                 https://github.com/yt-dlp/yt-dlp/wiki/FAQ#how-do-i-pass-cookies-to-yt-dlp  for \
                 how to manually pass cookies"
            ));
        }
        _ if id == FORBIDDEN || (id == FORBIDDEN_TO_VISITORS && !logged_in) => {
            return fail(&format!(
                "ERROR: [youtube] {id}: Unable to download API page: HTTP Error 403: Forbidden \
                 (caused by <HTTPError 403: Forbidden>)"
            ));
        }
        RATE_LIMITED => {
            return fail(&format!(
                "ERROR: [youtube] {id}: Video unavailable. This content isn't available, try \
                 again later. The current session has been rate-limited by YouTube for up to an \
                 hour. It is recommended to use `-t sleep` to add a delay between video requests"
            ));
        }
        CAPTCHA => {
            return fail(&format!(
                "ERROR: [youtube] {id}: YouTube is requiring a captcha challenge before playback"
            ));
        }
        SLOW => {
            std::thread::sleep(std::time::Duration::from_secs(120));
            return ExitCode::from(1);
        }
        NO_FORMATS if !call.has("--ignore-no-formats-error") => {
            return fail(&format!(
                "ERROR: [youtube] {id}: Requested format is not available. Use --list-formats \
                 for a list of available formats"
            ));
        }
        GARBAGE => {
            println!("<html><body>this is not what was asked for</body></html>");
            return ExitCode::SUCCESS;
        }
        _ => {}
    }
    let mut info = info_for(id);
    if call.has("--write-comments") {
        let wanted = call
            .value_of("--extractor-args")
            .and_then(|v| {
                let rest = v.split("max_comments=").nth(1)?.to_string();
                rest.split([',', ';']).next()?.parse::<usize>().ok()
            })
            .unwrap_or(usize::MAX);
        info["comments"] = comments(wanted);
        info["comment_count"] = json!(5);
    }
    eprintln!("{JS_WARNING}");
    println!("{info}");
    ExitCode::SUCCESS
}

/// The second run: one caption track of the video in `--load-info-json`.
fn write_captions(call: &Call, info_path: &str, logged_in: bool) -> ExitCode {
    let info: Value = match std::fs::read_to_string(info_path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
    {
        Some(v) => v,
        None => return fail("ERROR: fake yt-dlp: cannot read the info JSON"),
    };
    let id = info["id"].as_str().unwrap_or_default().to_string();
    let (Some(dir), Some(lang)) = (call.value_of("--paths"), call.value_of("--sub-langs")) else {
        return fail("ERROR: fake yt-dlp: --paths and --sub-langs are required");
    };
    if call.value_of("--output").as_deref() != Some("%(id)s.%(ext)s") {
        return fail("ERROR: fake yt-dlp: unexpected --output template");
    }
    // The language list is a regular expression; scrapr escapes it.
    let lang = lang.replace('\\', "");
    let auto = call.has("--write-auto-subs");
    if auto == call.has("--write-subs") {
        return fail("ERROR: fake yt-dlp: exactly one of --write-subs and --write-auto-subs");
    }
    let listed = if auto {
        &info["automatic_captions"]
    } else {
        &info["subtitles"]
    };
    eprintln!("{JS_WARNING}");
    if listed.get(&lang).is_none() {
        // Like yt-dlp: a warning, no file, success.
        eprintln!("WARNING: [youtube] {id}: There are no subtitles for the requested languages");
        return ExitCode::SUCCESS;
    }
    if id == CAPTION_429 || (id == PARTIAL_429 && auto) {
        eprintln!(
            "ERROR: Unable to download video subtitles for '{lang}': HTTP Error 429: Too Many \
             Requests"
        );
        return ExitCode::from(1);
    }
    if id == CAPTION_403 && !logged_in {
        eprintln!(
            "ERROR: Unable to download video subtitles for '{lang}': HTTP Error 403: Forbidden"
        );
        return ExitCode::from(1);
    }
    if id == CAPTION_503 {
        eprintln!(
            "ERROR: Unable to download video subtitles for '{lang}': HTTP Error 503: Service \
             Unavailable"
        );
        return ExitCode::from(1);
    }
    let (ext, body) = match (id.as_str(), auto) {
        (PARTIAL | PARTIAL_429, false) => ("json3", json3(5, 10, "written")),
        (PARTIAL, true) => ("json3", json3(59, 10, "recognised")),
        (_, true) => ("vtt", CAPTIONS_VTT.to_string()),
        (_, false) => ("json3", CAPTIONS_JSON3.to_string()),
    };
    let file = Path::new(&dir).join(format!("{id}.{lang}.{ext}"));
    if let Err(e) = std::fs::write(&file, body) {
        return fail(&format!(
            "ERROR: fake yt-dlp: cannot write {}: {e}",
            file.display()
        ));
    }
    ExitCode::SUCCESS
}

/// Answer one yt-dlp invocation.
pub fn run() -> ExitCode {
    let call = Call {
        args: std::env::args().skip(1).collect(),
    };

    // Was a cookie file handed over, and does it hold a login?
    let cookies = call.value_of("--cookies").map(|file| {
        let text = std::fs::read_to_string(&file).unwrap_or_default();
        text.lines().any(|l| {
            let fields: Vec<&str> = l.split('\t').collect();
            fields.len() == 7 && fields[5] == "SID" && !fields[6].is_empty()
        })
    });
    if let Some(cache_dir) = call.value_of("--cache-dir")
        && let Some(home) = Path::new(&cache_dir).parent()
    {
        use std::io::Write;
        let line = json!({
            "args": call.args,
            "cookies": cookies.map(|has_login| json!({"has_login": has_login})),
        });
        if let Ok(mut log) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path(home))
        {
            let _ = writeln!(log, "{line}");
        }
    }

    for required in ["--no-playlist", "--skip-download", "--no-progress"] {
        if !call.has(required) {
            return fail(&format!("ERROR: fake yt-dlp: `{required}` is missing"));
        }
    }
    if let Some(info_path) = call.value_of("--load-info-json") {
        return write_captions(&call, &info_path, cookies == Some(true));
    }
    if call.has("--dump-single-json") {
        return dump_info(&call, cookies == Some(true));
    }
    fail("ERROR: fake yt-dlp: neither --dump-single-json nor --load-info-json")
}
