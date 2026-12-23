//! Running yt-dlp for the YouTube adapter.
//!
//! Two short runs per video: one for the metadata, one for the caption
//! track picked from it. yt-dlp is always given a plain
//! `youtube.com/watch?v=<id>` address, never the URL as it was typed.
//!
//! Public videos are read without any account. The user's own YouTube
//! session (cookie file or saved browser profile) is handed to yt-dlp only
//! when YouTube asks for a sign-in, through a temporary cookie file that
//! exists for the length of each run and is deleted straight after it.

use super::captions::{parse_captions, timestamp};
use super::youtube::{self, CaptionChoice, Transcript};
use crate::config::{find_yt_dlp, is_language_code};
use crate::cookies::{ImportedCookie, to_netscape};
use crate::engine::{FetchOptions, Mode, Scrapr};
use crate::procguard::KillGroup;
use crate::result::{AdapterKind, FetchResult, Method, Status, ViewedAs};
use serde_json::Value;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use url::Url;

/// The largest metadata document accepted from yt-dlp.
const MAX_INFO_BYTES: usize = 64 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 256 * 1024;
const MAX_CAPTION_BYTES: u64 = 32 * 1024 * 1024;
/// Comments fetched with `comments` when no limit is given.
const DEFAULT_COMMENTS: u32 = 50;
const MAX_COMMENTS: u32 = 1000;
/// The sites a YouTube login lives on.
const YOUTUBE_SITES: [&str; 2] = ["youtube.com", "google.com"];
/// Cookies that only exist while logged in to Google.
const YOUTUBE_SESSION_COOKIES: [&str; 4] =
    ["SID", "__Secure-1PSID", "__Secure-3PSID", "LOGIN_INFO"];
/// yt-dlp runs are paced like requests to this host.
const RATE_HOST: &str = "www.youtube.com";
/// Leftover work directories older than this are removed.
const STALE_AFTER: Duration = Duration::from_secs(3600);

/// A scratch directory for one fetch, removed when dropped.
struct WorkDir {
    path: PathBuf,
}

impl WorkDir {
    fn create(tmp: &Path) -> std::io::Result<Self> {
        sweep_stale(tmp, STALE_AFTER);
        let path = tmp.join(format!(
            "yt-{}-{:08x}",
            std::process::id(),
            fastrand::u32(..)
        ));
        std::fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Remove work directories a crashed run left behind (they can hold a
/// cookie file).
fn sweep_stale(tmp: &Path, older_than: Duration) {
    let Ok(entries) = std::fs::read_dir(tmp) else {
        return;
    };
    for entry in entries.flatten() {
        let ours = entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.starts_with("yt-"));
        let path = entry.path();
        if !ours || !path.is_dir() {
            continue;
        }
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age >= older_than);
        if old {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

/// Write the session cookies where yt-dlp can read them. The file sits in
/// the fetch's own work directory under scrapr's home and is removed after
/// the run.
fn write_cookie_file(path: &Path, cookies: &[ImportedCookie]) -> std::io::Result<()> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(to_netscape(cookies).as_bytes())?;
    file.flush()
}

struct Run {
    success: bool,
    stdout: Vec<u8>,
    stderr: String,
}

enum RunFailure {
    Start(String),
    Timeout,
}

async fn read_capped<R: AsyncRead + Unpin>(reader: Option<R>, cap: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let Some(mut reader) = reader else {
        return out;
    };
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                // Past the cap the output is still drained, so the program
                // is never left blocked on a full pipe.
                let room = cap.saturating_sub(out.len());
                out.extend_from_slice(&buf[..n.min(room)]);
            }
        }
    }
    out
}

/// Run yt-dlp to completion, or end it (and whatever it started) when it
/// takes longer than `limit`.
async fn run(exe: &Path, args: &[OsString], limit: Duration) -> Result<Run, RunFailure> {
    let mut cmd = tokio::process::Command::new(exe);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        // CREATE_NO_WINDOW: no console window flashes up under a GUI host.
        cmd.creation_flags(0x0800_0000);
    }
    let mut child = cmd.spawn().map_err(|e| {
        RunFailure::Start(format!(
            "yt-dlp could not be started ({}): {e}",
            exe.display()
        ))
    })?;
    let group = KillGroup::of(&child);
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let finished = tokio::time::timeout(limit, async {
        tokio::join!(
            read_capped(stdout, MAX_INFO_BYTES),
            read_capped(stderr, MAX_STDERR_BYTES),
            child.wait()
        )
    })
    .await;
    match finished {
        Ok((stdout, stderr, status)) => Ok(Run {
            success: status.is_ok_and(|s| s.success()),
            stdout,
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        }),
        Err(_) => {
            group.kill();
            let _ = child.kill().await;
            Err(RunFailure::Timeout)
        }
    }
}

/// The caption file yt-dlp wrote for video `id`, with its format.
fn find_caption_file(dir: &Path, id: &str) -> Option<(PathBuf, String)> {
    let prefix = format!("{id}.");
    let mut found: Vec<(u8, PathBuf, String)> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let name = entry.file_name().to_str()?.to_string();
            if !name.starts_with(&prefix) || !path.is_file() {
                return None;
            }
            let ext = path.extension()?.to_str()?.to_ascii_lowercase();
            let rank = match ext.as_str() {
                "json3" => 0,
                "vtt" => 1,
                // Half-written downloads.
                "part" | "ytdl" => return None,
                _ => 2,
            };
            Some((rank, path, ext))
        })
        .collect();
    found.sort();
    found.into_iter().next().map(|(_, path, ext)| (path, ext))
}

/// What a caption track that could not be fetched means for the rest: a
/// refusal goes for the site, and what may be over in a moment is worth
/// asking for again, so the result is not kept.
fn note_captions_failure(result: &mut FetchResult, why: &str) {
    let refused = youtube::is_refusal(why);
    if refused {
        result.refused = Some("blocked (captions)".into());
    } else if youtube::is_passing(why) {
        result.try_again = true;
    }
    result.stand_in |= refused || result.try_again;
}

const SESSION_USED: &str =
    "youtube_session: YouTube asked for a sign-in, so your saved YouTube session was used";

fn sign_in_hint(used_session: bool) -> &'static str {
    if used_session {
        "; your saved YouTube session did not get access either"
    } else {
        "; log in once with `scrapr login youtube` (or pass a cookie file) and try again"
    }
}

impl Scrapr {
    /// The user's own logged-in YouTube session, or nothing.
    async fn youtube_session(&self) -> Vec<ImportedCookie> {
        let mut all = Vec::new();
        for site in YOUTUBE_SITES {
            all.extend(self.session_cookies(site).await);
        }
        let logged_in = all
            .iter()
            .any(|c| YOUTUBE_SESSION_COOKIES.contains(&c.name.as_str()) && !c.value.is_empty());
        if logged_in { all } else { Vec::new() }
    }

    /// One paced yt-dlp run. With a `session`, its cookies are in the file
    /// for the length of the run and removed straight after it. Once YouTube
    /// turned a visitor of this run away, the saved session is used instead
    /// of asking as another one.
    async fn yt_dlp(
        &self,
        exe: &Path,
        cookie_file: &Path,
        more_args: &[OsString],
        session: &mut Option<Vec<ImportedCookie>>,
    ) -> Result<Run, RunFailure> {
        let visitors_refused = || self.limiter().is_way_closed(RATE_HOST);
        let mut looked = session.is_some();
        loop {
            if !looked && visitors_refused() {
                // This can take a while: a turn taken before would be over.
                *session = Some(self.youtube_session().await).filter(|c| !c.is_empty());
                looked = true;
            }
            self.limiter().acquire(RATE_HOST).await;
            if looked || !visitors_refused() {
                break;
            }
        }
        if self.limiter().is_stopped(RATE_HOST) {
            return Err(RunFailure::Start(crate::rate::SITE_STOPPED.into()));
        }
        let session = session.as_deref().map(|cookies| (cookie_file, cookies));
        let mut args = self.yt_dlp_args(session.map(|(file, _)| file));
        args.extend_from_slice(more_args);
        let limit = Duration::from_secs(self.config().youtube.timeout_secs);
        // Without the arguments: they can hold a proxy's password.
        tracing::debug!(yt_dlp = %exe.display(), "running yt-dlp");
        if let Some((file, cookies)) = session {
            write_cookie_file(file, cookies).map_err(|e| {
                RunFailure::Start(format!(
                    "could not hand the saved YouTube session to yt-dlp: {e}"
                ))
            })?;
        }
        let outcome = run(exe, &args, limit).await;
        if let Some((file, _)) = session {
            // yt-dlp is done with the session cookies.
            let _ = std::fs::remove_file(file);
        }
        if let Ok(done) = &outcome {
            for line in done.stderr.lines().filter(|l| !l.trim().is_empty()) {
                tracing::debug!("yt-dlp: {line}");
            }
        }
        outcome
    }

    /// After a failed run without a session: is there one that could help?
    async fn youtube_sign_in(
        &self,
        status: Status,
        message: &str,
        session: &mut Option<Vec<ImportedCookie>>,
    ) -> bool {
        if session.is_some() || !youtube::sign_in_could_help(status, message) {
            return false;
        }
        *session = Some(self.youtube_session().await).filter(|c| !c.is_empty());
        if session.is_some() && self.is_swarm() && youtube::is_refusal(message) {
            self.limiter().close_way(RATE_HOST);
        }
        session.is_some()
    }

    /// Arguments every yt-dlp run gets.
    fn yt_dlp_args(&self, cookie_file: Option<&Path>) -> Vec<OsString> {
        let mut args: Vec<OsString> = vec![
            "--ignore-config".into(),
            "--no-playlist".into(),
            "--no-progress".into(),
            "--skip-download".into(),
            "--cache-dir".into(),
            self.paths().home.join("yt-dlp-cache").into(),
        ];
        if let Some(proxy) = &self.config().proxy {
            args.push("--proxy".into());
            args.push(proxy.into());
        }
        if let Some(file) = cookie_file {
            args.push("--cookies".into());
            args.push(file.into());
        }
        args
    }

    /// Fetch a YouTube video: metadata, captions and (when asked) comments.
    pub(crate) async fn fetch_youtube(
        &self,
        target: &Url,
        id: &str,
        opts: &FetchOptions,
    ) -> FetchResult {
        let mut result = FetchResult::new(target.as_str(), Method::YtDlp, AdapterKind::Youtube);
        let cfg = self.config().youtube.clone();
        let Some(exe) = find_yt_dlp(&cfg) else {
            result.error = Some(
                "yt-dlp was not found; install it, or set `youtube.yt_dlp_path` in scrapr.toml \
                 (or the SCRAPR_YT_DLP environment variable)"
                    .into(),
            );
            return result;
        };
        let languages = if opts.languages.is_empty() {
            cfg.languages.clone()
        } else {
            opts.languages.clone()
        };
        if let Some(bad) = languages.iter().find(|l| !is_language_code(l)) {
            result.error = Some(format!(
                "`{bad}` is not a caption language code (use codes such as `en` or `pt-BR`)"
            ));
            return result;
        }
        if !opts.selectors.is_empty() {
            result.warn(
                "selectors_ignored: CSS selectors do not apply to a YouTube video (use no-adapter \
                 mode to fetch the page itself)",
            );
        }
        if opts.mode != Mode::Auto {
            result.warn(
                "mode_ignored: YouTube videos are always read with yt-dlp (use no-adapter mode to \
                 fetch the page itself)",
            );
        }
        let work = match WorkDir::create(&self.paths().tmp_dir()) {
            Ok(w) => w,
            Err(e) => {
                result.error = Some(format!("cannot create a work directory: {e}"));
                return result;
            }
        };
        let watch_url = youtube::watch_url(id);
        let cookie_path = work.path.join("cookies.txt");
        let max_comments = opts
            .limit
            .unwrap_or(DEFAULT_COMMENTS)
            .clamp(1, MAX_COMMENTS);

        // 1. The metadata, without an account first.
        let mut session: Option<Vec<ImportedCookie>> = None;
        let mut ignore_formats = false;
        let (info_bytes, info) = loop {
            let mut args: Vec<OsString> = vec!["--dump-single-json".into()];
            if ignore_formats {
                args.push("--ignore-no-formats-error".into());
            }
            if opts.comments {
                args.push("--write-comments".into());
                args.push("--extractor-args".into());
                // Top-level comments only, best first.
                args.push(
                    format!("youtube:max_comments={max_comments},all,0,0;comment_sort=top").into(),
                );
            }
            // The user's own extra arguments go last, so they win.
            args.extend(cfg.extra_args.iter().map(OsString::from));
            args.push("--".into());
            args.push(watch_url.as_str().into());

            let outcome = self.yt_dlp(&exe, &cookie_path, &args, &mut session).await;
            let done = match outcome {
                Ok(done) => done,
                Err(RunFailure::Timeout) => {
                    result.status = Status::Timeout;
                    result.error = Some(format!(
                        "yt-dlp did not finish within {} s",
                        cfg.timeout_secs
                    ));
                    return result;
                }
                Err(RunFailure::Start(message)) => {
                    result.error = Some(message);
                    return result;
                }
            };
            if done.success {
                match serde_json::from_slice::<Value>(&done.stdout) {
                    Ok(value) if value.get("id").is_some() => break (done.stdout, value),
                    _ => {
                        result.error =
                            Some("yt-dlp did not print the video's metadata as JSON".into());
                        return result;
                    }
                }
            }
            let (status, message) = youtube::classify_error(&done.stderr);
            // Only the metadata and captions are wanted: a video without
            // downloadable formats is still worth reading.
            if !ignore_formats && youtube::is_format_error(&message) {
                ignore_formats = true;
                continue;
            }
            let wants_sign_in = youtube::sign_in_could_help(status, &message);
            if self.youtube_sign_in(status, &message, &mut session).await {
                continue;
            }
            let hint = if wants_sign_in {
                sign_in_hint(session.is_some())
            } else {
                ""
            };
            if session.is_some() {
                result.warn(SESSION_USED);
            }
            result.status = status;
            result.error = Some(format!("{message}{hint}"));
            return result;
        };

        let video = youtube::parse_info(&info);
        if video.title.is_empty() && ignore_formats {
            // With format errors ignored yt-dlp also plays down "this video
            // is unavailable": no title means there is nothing to report.
            result.error = Some("yt-dlp returned no metadata for this video".into());
            return result;
        }

        // 2. The captions.
        let (manual, auto) = youtube::caption_languages(&info);
        let mut transcript: Option<Transcript> = None;
        match youtube::choose_captions(&info, &languages) {
            None => result.warn("no_captions: this video has no captions"),
            Some(choice) => {
                if !youtube::is_preferred(&choice.lang, &languages) {
                    result.warn(format!(
                        "caption_language: no captions in {}; using `{}`",
                        languages.join(", "),
                        choice.lang
                    ));
                }
                match self
                    .youtube_captions(&exe, &work, &video.id, &info_bytes, &choice, &mut session)
                    .await
                {
                    Ok(t) => transcript = Some(t),
                    Err(why) => {
                        note_captions_failure(&mut result, &why);
                        result.warn(format!("captions_failed: {why}"));
                    }
                }
            }
        }

        // Written captions that stop early: what was recognised from the
        // speech is the fuller transcript.
        if let Some(written) = &transcript
            && written.kind == "manual"
            && let Some(end) = youtube::stops_early(written, video.duration)
        {
            let stops = format!(
                "the written `{}` captions stop at {} of {}",
                written.language,
                timestamp(end),
                timestamp(video.duration.unwrap_or(0.0))
            );
            match youtube::spoken_alternative(&info, &written.language) {
                None => result.warn(format!("captions_incomplete: {stops}")),
                Some(spoken) => {
                    match self
                        .youtube_captions(
                            &exe,
                            &work,
                            &video.id,
                            &info_bytes,
                            &spoken,
                            &mut session,
                        )
                        .await
                    {
                        Ok(full) if full.text.len() > written.text.len() => {
                            result.warn(format!(
                                "captions_incomplete: {stops}; speech recognition is used instead"
                            ));
                            transcript = Some(full);
                        }
                        Ok(_) => {}
                        Err(why) => {
                            note_captions_failure(&mut result, &why);
                            result.warn(format!(
                                "captions_incomplete: {stops}, and speech recognition could not \
                                 be fetched ({why})"
                            ));
                        }
                    }
                }
            }
        }

        // For the captions at the latest.
        if session.is_some() {
            result.warn(SESSION_USED);
            // Refused as a visitor, answered with the session.
            result.viewed_as = ViewedAs::LoggedIn;
        }

        let mut comments = if opts.comments {
            youtube::parse_comments(&info)
        } else {
            Vec::new()
        };
        comments.truncate(max_comments as usize);

        let rendered = youtube::render(&video, transcript.as_ref(), (&manual, &auto), &comments);
        rendered.apply(&mut result);
        if opts.comments && comments.is_empty() {
            result.set_data("comments", Value::Array(Vec::new()));
        }
        result.status = Status::Ok;
        result
    }

    /// Download and read one caption track. `session` is the user's own
    /// YouTube session when the video needed it.
    async fn youtube_captions(
        &self,
        exe: &Path,
        work: &WorkDir,
        id: &str,
        info: &[u8],
        choice: &CaptionChoice,
        session: &mut Option<Vec<ImportedCookie>>,
    ) -> Result<Transcript, String> {
        if choice
            .lang
            .chars()
            .any(|c| c == ',' || c.is_whitespace() || c.is_control())
        {
            return Err(format!("unusable caption track name `{}`", choice.lang));
        }
        let info_path = work.path.join("info.json");
        tokio::fs::write(&info_path, info)
            .await
            .map_err(|e| format!("cannot write to the work directory: {e}"))?;

        let cookie_path = work.path.join("cookies.txt");
        let mut args: Vec<OsString> = vec!["--load-info-json".into(), info_path.into()];
        args.push(if choice.auto {
            "--write-auto-subs".into()
        } else {
            "--write-subs".into()
        });
        args.push("--sub-langs".into());
        // yt-dlp reads the language list as regular expressions.
        args.push(regex::escape(&choice.lang).into());
        args.push("--sub-format".into());
        args.push("json3/vtt/best".into());
        args.push("--paths".into());
        args.push(work.path.clone().into());
        args.push("--output".into());
        args.push("%(id)s.%(ext)s".into());
        let extra_args = &self.config().youtube.extra_args;
        args.extend(extra_args.iter().map(OsString::from));

        loop {
            let done = match self.yt_dlp(exe, &cookie_path, &args, session).await {
                Ok(done) => done,
                Err(RunFailure::Timeout) => return Err("yt-dlp did not finish in time".into()),
                Err(RunFailure::Start(message)) => return Err(message),
            };
            if done.success {
                break;
            }
            let (status, message) = youtube::classify_error(&done.stderr);
            if !self.youtube_sign_in(status, &message, session).await {
                return Err(message);
            }
        }
        let Some((path, ext)) = find_caption_file(&work.path, id) else {
            return Err(format!(
                "yt-dlp did not write the `{}` caption track",
                choice.lang
            ));
        };
        let size = tokio::fs::metadata(&path).await.map_or(0, |m| m.len());
        if size > MAX_CAPTION_BYTES {
            return Err(format!("the caption file is too large ({size} bytes)"));
        }
        let bytes = tokio::fs::read(&path)
            .await
            .map_err(|e| format!("cannot read the caption file: {e}"))?;
        // A later track of the same language must not find this file.
        let _ = tokio::fs::remove_file(&path).await;
        let content = String::from_utf8_lossy(&bytes).into_owned();
        let choice = choice.clone();
        tokio::task::spawn_blocking(move || {
            parse_captions(&ext, &content).map(|segments| Transcript::new(&choice, segments))
        })
        .await
        .map_err(|e| format!("failed to read the caption file: {e}"))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_best_caption_file_is_found() {
        let dir = tempfile::tempdir().unwrap();
        let id = "jNQXAC9IVRw";
        assert_eq!(find_caption_file(dir.path(), id), None);
        for name in [
            "info.json",
            "cookies.txt",
            "jNQXAC9IVRw.en.vtt",
            "jNQXAC9IVRw.en.json3.part",
            "otherVideo11.en.json3",
        ] {
            std::fs::write(dir.path().join(name), "x").unwrap();
        }
        let (path, ext) = find_caption_file(dir.path(), id).unwrap();
        assert_eq!(ext, "vtt");
        assert_eq!(path.file_name().unwrap(), "jNQXAC9IVRw.en.vtt");
        std::fs::write(dir.path().join("jNQXAC9IVRw.en.json3"), "x").unwrap();
        let (path, ext) = find_caption_file(dir.path(), id).unwrap();
        assert_eq!(ext, "json3");
        assert_eq!(path.file_name().unwrap(), "jNQXAC9IVRw.en.json3");
    }

    #[test]
    fn work_directories_clean_up_after_themselves() {
        let tmp = tempfile::tempdir().unwrap();
        let stale = tmp.path().join("yt-1-deadbeef");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(stale.join("cookies.txt"), "secret").unwrap();
        let unrelated = tmp.path().join("chrome-1-deadbeef");
        std::fs::create_dir_all(&unrelated).unwrap();

        // A fresh leftover is kept (another scrapr may be using it)...
        let work = WorkDir::create(tmp.path()).unwrap();
        assert!(stale.exists());
        let path = work.path.clone();
        assert!(path.is_dir());
        std::fs::write(path.join("cookies.txt"), "secret").unwrap();
        drop(work);
        assert!(!path.exists(), "the work directory is removed on drop");

        // ...an old one is removed, and nothing else is touched.
        sweep_stale(tmp.path(), Duration::ZERO);
        assert!(!stale.exists());
        assert!(unrelated.exists());
    }

    #[test]
    fn the_cookie_file_is_what_yt_dlp_reads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cookies.txt");
        let cookies = vec![ImportedCookie {
            name: "SID".into(),
            value: "v".into(),
            domain: "youtube.com".into(),
            include_subdomains: true,
            path: "/".into(),
            secure: true,
            http_only: true,
            expires: Some(4_102_444_800),
            same_site: None,
        }];
        write_cookie_file(&path, &cookies).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("# Netscape HTTP Cookie File\n"), "{text}");
        assert!(
            text.contains("#HttpOnly_.youtube.com\tTRUE\t/\tTRUE\t4102444800\tSID\tv\n"),
            "{text}"
        );
    }
}
