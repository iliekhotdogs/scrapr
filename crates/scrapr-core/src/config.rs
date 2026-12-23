//! Configuration (`scrapr.toml`) and on-disk locations.
//!
//! Everything scrapr writes (config, cache, browser profiles with their
//! cookies) lives under one home directory outside any repository:
//! `%LOCALAPPDATA%\scrapr` on Windows, or `$SCRAPR_HOME` when set.

use crate::error::{Result, ScraprError};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The honest default User-Agent for static requests.
pub const DEFAULT_USER_AGENT: &str = concat!(
    "scrapr/",
    env!("CARGO_PKG_VERSION"),
    " (personal research tool)"
);

/// Name of the browser profile used when none is given.
pub const DEFAULT_PROFILE: &str = "default";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// User-Agent for static HTTP requests.
    pub user_agent: String,
    /// Extra request headers for static HTTP requests.
    pub headers: BTreeMap<String, String>,
    /// Proxy URL (http, https or socks5) for all requests.
    pub proxy: Option<String>,
    /// Per-request timeout for static HTTP requests.
    pub timeout_secs: u64,
    /// Bodies larger than this are truncated.
    pub max_body_bytes: u64,
    pub max_redirects: u32,
    /// Retries after the first attempt (network errors, 429, 5xx).
    pub retries: u32,
    /// Delay before the first retry; doubles on each further retry.
    pub retry_backoff_ms: u64,
    /// Allow localhost and private network addresses (disables the SSRF guard).
    pub allow_private: bool,
    /// Hosts exempt from the SSRF guard, as `host` or `host:port`,
    /// e.g. `["localhost:8080", "nas.local"]`.
    pub allow_hosts: Vec<String>,
    /// Cookie file (Netscape cookies.txt or JSON) to load on start.
    pub cookie_file: Option<PathBuf>,
    pub rate_limit: RateLimitConfig,
    pub cache: CacheConfig,
    pub browser: BrowserConfig,
    pub youtube: YoutubeConfig,
    pub reddit: RedditConfig,
    pub x: XConfig,
    pub mcp: McpConfig,
    /// Named CSS selectors, usable with `--selector <name>`.
    pub selectors: BTreeMap<String, SelectorConfig>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            user_agent: DEFAULT_USER_AGENT.to_string(),
            headers: BTreeMap::new(),
            proxy: None,
            timeout_secs: 30,
            max_body_bytes: 10 * 1024 * 1024,
            max_redirects: 10,
            retries: 2,
            retry_backoff_ms: 500,
            allow_private: false,
            allow_hosts: Vec::new(),
            cookie_file: None,
            rate_limit: RateLimitConfig::default(),
            cache: CacheConfig::default(),
            browser: BrowserConfig::default(),
            youtube: YoutubeConfig::default(),
            reddit: RedditConfig::default(),
            x: XConfig::default(),
            mcp: McpConfig::default(),
            selectors: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RateLimitConfig {
    /// Requests per second per domain. `0` disables rate limiting.
    pub default_rps: f64,
    /// Per-domain overrides, e.g. `"reddit.com" = 0.5`.
    pub domains: BTreeMap<String, f64>,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            default_rps: 1.0,
            domains: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CacheConfig {
    pub enabled: bool,
    pub ttl_secs: u64,
    /// Cache database location. Defaults to `<home>/cache.db`.
    pub path: Option<PathBuf>,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            ttl_secs: 3600,
            path: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BrowserConfig {
    /// Chrome or Edge executable. Auto-detected when unset.
    pub chrome_path: Option<PathBuf>,
    /// Browser profile name under `<home>/profiles/`.
    pub profile: String,
    /// Run the browser without a window for fetches.
    pub headless: bool,
    /// How long to wait for a page to load.
    pub nav_timeout_secs: u64,
    /// Longest extra wait for scripts to finish rendering after load.
    pub settle_ms: u64,
    /// Opt-in User-Agent override for the browser. By default Chrome's own
    /// (honest) User-Agent is used.
    pub user_agent: Option<String>,
    /// How long to wait for another scrapr process using the same profile.
    pub lock_timeout_secs: u64,
    /// More sites to read with the saved login straight away, instead of
    /// only when they show a login wall. The sites `scrapr login` knows by
    /// name are read that way already.
    pub login_first: Vec<String>,
}

impl Default for BrowserConfig {
    fn default() -> Self {
        Self {
            chrome_path: None,
            profile: DEFAULT_PROFILE.to_string(),
            headless: true,
            nav_timeout_secs: 30,
            settle_ms: 4000,
            user_agent: None,
            lock_timeout_secs: 60,
            login_first: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct YoutubeConfig {
    /// yt-dlp executable. Auto-detected when unset.
    pub yt_dlp_path: Option<PathBuf>,
    /// Caption languages in order of preference.
    pub languages: Vec<String>,
    /// Time limit for one yt-dlp run.
    pub timeout_secs: u64,
    /// Extra arguments passed to every yt-dlp run (for example
    /// `["--js-runtimes", "node"]`).
    pub extra_args: Vec<String>,
}

impl Default for YoutubeConfig {
    fn default() -> Self {
        Self {
            yt_dlp_path: None,
            languages: vec!["en".to_string()],
            timeout_secs: 120,
            extra_args: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RedditConfig {
    /// User-Agent for Reddit's JSON endpoints. Reddit asks for a descriptive
    /// one; set e.g. `windows:scrapr:0.1 (by /u/yourname)` if you like.
    pub user_agent: Option<String>,
    /// How many comments to ask for per thread (Reddit's maximum is 500).
    pub comment_limit: u32,
    /// How many posts to ask for per listing (Reddit's maximum is 100).
    pub listing_limit: u32,
    /// Where the public JSON view is asked for.
    pub public_base: String,
    /// Where the JSON view and pages are asked for with a logged-in
    /// session.
    pub session_base: String,
}

impl Default for RedditConfig {
    fn default() -> Self {
        Self {
            user_agent: None,
            comment_limit: 200,
            listing_limit: 25,
            public_base: "https://www.reddit.com".to_string(),
            session_base: "https://old.reddit.com".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct XConfig {
    /// Where post pages are opened. x.com; elsewhere only in tests.
    pub base_url: String,
    /// X's public embed service (oEmbed), asked for a post when its page
    /// cannot be read.
    pub embed_url: String,
    /// Whether to ask the embed service at all. Without it a post is read
    /// from its page or not at all.
    pub use_embed: bool,
}

impl Default for XConfig {
    fn default() -> Self {
        Self {
            base_url: "https://x.com".to_string(),
            embed_url: "https://publish.x.com/oembed".to_string(),
            use_embed: true,
        }
    }
}

/// Defaults for the MCP server (`scrapr mcp`). Each tool call can override
/// the first two.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct McpConfig {
    /// Most characters of page content returned by one tool call. Longer
    /// content is returned in parts (`start_char`).
    pub max_chars: usize,
    /// Most links listed by one tool call.
    pub max_links: usize,
    /// Close the browser after this many seconds without use, so a long
    /// running server does not keep Chrome (and the saved profile) busy.
    pub browser_idle_secs: u64,
    /// Give up on a tool call after this many seconds and answer `timeout`,
    /// so the client gets an answer before its own time limit runs out.
    pub call_timeout_secs: u64,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            max_chars: 30_000,
            max_links: 40,
            browser_idle_secs: 30,
            call_timeout_secs: 240,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelectorConfig {
    pub css: String,
    /// Extract this attribute instead of the element text.
    #[serde(default)]
    pub attr: Option<String>,
    /// Extract the element's outer HTML instead of its text.
    #[serde(default)]
    pub html: bool,
}

impl Config {
    pub fn from_toml_str(s: &str) -> Result<Self> {
        let cfg: Config = toml::from_str(s).map_err(|e| {
            // Not the error as it prints itself: that shows the line, which
            // may hold a token. Neither the values its message can quote.
            let mut why = e.message().to_string();
            if let (Some(from), Some(to)) = (why.find('"'), why.rfind('"'))
                && from < to
            {
                why.replace_range(from + 1..to, "...");
            }
            let line = e.span().map_or(0, |at| {
                1 + s.as_bytes()[..at.start.min(s.len())]
                    .iter()
                    .filter(|b| **b == b'\n')
                    .count()
            });
            ScraprError::Config(format!("line {line}: {why}"))
        })?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn from_file(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| ScraprError::Config(format!("cannot read {}: {e}", path.display())))?;
        Self::from_toml_str(&text)
            .map_err(|e| ScraprError::Config(format!("{}: {e}", path.display())))
    }

    /// Load the config: an explicit path, else `$SCRAPR_CONFIG`, else
    /// `<home>/scrapr.toml` when it exists, else the defaults.
    ///
    /// The current directory is deliberately not searched: a `scrapr.toml`
    /// dropped into some folder must not be able to point scrapr at another
    /// executable.
    pub fn load(explicit: Option<&Path>, paths: &Paths) -> Result<LoadedConfig> {
        if let Some(p) = explicit {
            return Ok(LoadedConfig {
                config: Self::from_file(p)?,
                source: Some(p.to_path_buf()),
            });
        }
        if let Some(p) = std::env::var_os("SCRAPR_CONFIG").filter(|v| !v.is_empty()) {
            let p = PathBuf::from(p);
            return Ok(LoadedConfig {
                config: Self::from_file(&p)?,
                source: Some(p),
            });
        }
        let default_path = paths.config_file();
        if default_path.is_file() {
            return Ok(LoadedConfig {
                config: Self::from_file(&default_path)?,
                source: Some(default_path),
            });
        }
        Ok(LoadedConfig {
            config: Config::default(),
            source: None,
        })
    }

    pub fn validate(&self) -> Result<()> {
        let bad = |m: String| Err(ScraprError::Config(m));
        if self.user_agent.trim().is_empty() || !is_header_safe(&self.user_agent) {
            return bad("user_agent must be a non-empty single line".into());
        }
        if self.timeout_secs == 0 {
            return bad("timeout_secs must be greater than 0".into());
        }
        if self.max_body_bytes == 0 {
            return bad("max_body_bytes must be greater than 0".into());
        }
        if !self.rate_limit.default_rps.is_finite() || self.rate_limit.default_rps < 0.0 {
            return bad("rate_limit.default_rps must be a number >= 0".into());
        }
        for (domain, rps) in &self.rate_limit.domains {
            if !rps.is_finite() || *rps < 0.0 {
                return bad(format!(
                    "rate_limit.domains.\"{domain}\" must be a number >= 0"
                ));
            }
        }
        for (name, value) in &self.headers {
            if name.trim().is_empty() || !is_header_safe(name) || !is_header_safe(value) {
                return bad(format!("headers.\"{name}\" is not a valid header"));
            }
        }
        validate_profile_name(&self.browser.profile)?;
        if self.browser.nav_timeout_secs == 0 {
            return bad("browser.nav_timeout_secs must be greater than 0".into());
        }
        if let Some(ua) = &self.browser.user_agent
            && (ua.trim().is_empty() || !is_header_safe(ua))
        {
            return bad("browser.user_agent must be a non-empty single line".into());
        }
        if let Some(ua) = &self.reddit.user_agent
            && (ua.trim().is_empty() || !is_header_safe(ua))
        {
            return bad("reddit.user_agent must be a non-empty single line".into());
        }
        if self.youtube.timeout_secs == 0 {
            return bad("youtube.timeout_secs must be greater than 0".into());
        }
        if self.youtube.languages.iter().any(|l| !is_language_code(l)) {
            return bad(
                "youtube.languages must be language codes such as \"en\" or \"pt-BR\"".into(),
            );
        }
        for (name, base) in [
            ("reddit.public_base", &self.reddit.public_base),
            ("reddit.session_base", &self.reddit.session_base),
            ("x.base_url", &self.x.base_url),
            ("x.embed_url", &self.x.embed_url),
        ] {
            let ok = url::Url::parse(base)
                .is_ok_and(|u| matches!(u.scheme(), "http" | "https") && u.host_str().is_some());
            if !ok {
                return bad(format!("{name} must be an http(s) URL"));
            }
        }
        if self.reddit.comment_limit == 0 || self.reddit.listing_limit == 0 {
            return bad(
                "reddit.comment_limit and reddit.listing_limit must be greater than 0".into(),
            );
        }
        if self.mcp.max_chars < 200 {
            return bad("mcp.max_chars must be at least 200".into());
        }
        if self.mcp.call_timeout_secs == 0 {
            return bad("mcp.call_timeout_secs must be greater than 0".into());
        }
        if self.mcp.browser_idle_secs == 0 {
            return bad("mcp.browser_idle_secs must be greater than 0".into());
        }
        if let Some(proxy) = &self.proxy {
            let parsed = url::Url::parse(proxy)
                .map_err(|e| ScraprError::Config(format!("proxy is not a valid URL: {e}")))?;
            if !matches!(
                parsed.scheme(),
                "http" | "https" | "socks5" | "socks5h" | "socks4" | "socks4a"
            ) {
                return bad(format!(
                    "proxy scheme `{}` is not supported",
                    parsed.scheme()
                ));
            }
        }
        for (name, sel) in &self.selectors {
            if sel.css.trim().is_empty() {
                return bad(format!("selectors.{name}.css must not be empty"));
            }
        }
        Ok(())
    }

    /// A copy that is safe to print: credentials in the proxy URL and
    /// sensitive header values are replaced.
    pub fn redacted(&self) -> Config {
        let mut c = self.clone();
        if let Some(proxy) = &c.proxy {
            c.proxy = Some(redact_url(proxy));
        }
        for (name, value) in c.headers.iter_mut() {
            let n = name.to_ascii_lowercase();
            if [
                "auth", "cookie", "token", "key", "secret", "session", "password",
            ]
            .iter()
            .any(|k| n.contains(k))
            {
                *value = "<redacted>".to_string();
            }
        }
        c
    }

    pub fn to_toml_string(&self) -> Result<String> {
        toml::to_string_pretty(self).map_err(|e| ScraprError::Config(e.to_string()))
    }
}

/// A config plus the file it came from, if any.
#[derive(Debug, Clone)]
pub struct LoadedConfig {
    pub config: Config,
    pub source: Option<PathBuf>,
}

/// Hide `user:password@` in a URL so it can be logged or printed.
pub fn redact_url(raw: &str) -> String {
    match url::Url::parse(raw) {
        Ok(mut u) => {
            if !u.username().is_empty() || u.password().is_some() {
                let _ = u.set_username("redacted");
                let _ = u.set_password(None);
            }
            u.to_string()
        }
        Err(_) => "<unparseable url>".to_string(),
    }
}

fn is_header_safe(s: &str) -> bool {
    !s.chars().any(|c| c == '\r' || c == '\n' || c == '\0')
}

/// A caption language code: letters, digits and dashes (`en`, `pt-BR`).
pub fn is_language_code(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 20
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Profile names become directory names, so keep them boring.
pub fn validate_profile_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if ok {
        Ok(())
    } else {
        Err(ScraprError::Config(format!(
            "invalid profile name `{name}`: use 1-64 letters, digits, `-` or `_`"
        )))
    }
}

/// Where scrapr keeps its files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    pub home: PathBuf,
}

impl Paths {
    /// `$SCRAPR_HOME` when set, else the per-user local data directory.
    pub fn discover() -> Self {
        if let Some(h) = std::env::var_os("SCRAPR_HOME").filter(|v| !v.is_empty()) {
            return Self {
                home: PathBuf::from(h),
            };
        }
        let base = dirs::data_local_dir().unwrap_or_else(std::env::temp_dir);
        Self {
            home: base.join("scrapr"),
        }
    }

    pub fn with_home(home: impl Into<PathBuf>) -> Self {
        Self { home: home.into() }
    }

    pub fn config_file(&self) -> PathBuf {
        self.home.join("scrapr.toml")
    }

    pub fn cache_db(&self) -> PathBuf {
        self.home.join("cache.db")
    }

    /// When each site may be asked next, shared by all scrapr processes.
    pub fn rate_db(&self) -> PathBuf {
        self.home.join("rate.db")
    }

    /// The runs and jobs of `scrapr swarm`.
    pub fn swarm_db(&self) -> PathBuf {
        self.home.join("swarm.db")
    }

    /// Lock and log files of swarm runs.
    pub fn swarm_dir(&self) -> PathBuf {
        self.home.join("swarm")
    }

    pub fn profiles_dir(&self) -> PathBuf {
        self.home.join("profiles")
    }

    /// Directory of a named browser profile (not created here).
    pub fn profile_dir(&self, name: &str) -> Result<PathBuf> {
        validate_profile_name(name)?;
        Ok(self.profiles_dir().join(name))
    }

    /// Lock file guarding a named browser profile.
    pub fn profile_lock(&self, name: &str) -> Result<PathBuf> {
        validate_profile_name(name)?;
        Ok(self.profiles_dir().join(format!("{name}.lock")))
    }

    /// The list of sites a named browser profile is logged in to.
    pub fn profile_sites(&self, name: &str) -> Result<PathBuf> {
        validate_profile_name(name)?;
        Ok(self.profiles_dir().join(format!("{name}.sites")))
    }

    /// Scratch directory for short-lived files (deleted after use).
    pub fn tmp_dir(&self) -> PathBuf {
        self.home.join("tmp")
    }
}

/// Find an executable on `PATH`.
pub fn find_on_path(names: &[&str]) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        for name in names {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
            if cfg!(windows) && Path::new(name).extension().is_none() {
                let exe = dir.join(format!("{name}.exe"));
                if exe.is_file() {
                    return Some(exe);
                }
            }
        }
    }
    None
}

/// The folders programs are installed under on Windows. The environment
/// names them, but a program can be started with a pared-down environment
/// (MCP clients do this to their servers), so the usual places stand in for
/// any variable that is missing.
fn windows_program_roots() -> Vec<PathBuf> {
    let var = |name: &str| {
        std::env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let drive = var("SystemDrive").unwrap_or_else(|| PathBuf::from("C:"));
    let on_drive = |folder: &str| {
        let mut root = drive.clone().into_os_string();
        root.push("\\");
        PathBuf::from(root).join(folder)
    };
    let mut roots = vec![
        var("ProgramFiles").unwrap_or_else(|| on_drive("Program Files")),
        var("ProgramFiles(x86)").unwrap_or_else(|| on_drive("Program Files (x86)")),
    ];
    if let Some(local) = var("LOCALAPPDATA").or_else(dirs::data_local_dir) {
        roots.push(local);
    }
    roots
}

/// Locate Chrome (or Edge): the configured path, then the usual places.
pub fn find_chrome(cfg: &BrowserConfig) -> Option<PathBuf> {
    if let Some(p) = &cfg.chrome_path {
        return p.is_file().then(|| p.clone());
    }
    if let Some(p) = std::env::var_os("SCRAPR_CHROME").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if cfg!(windows) {
        let roots = windows_program_roots();
        let tails = [
            r"Google\Chrome\Application\chrome.exe",
            r"Chromium\Application\chrome.exe",
            r"Microsoft\Edge\Application\msedge.exe",
        ];
        for tail in tails {
            for root in &roots {
                candidates.push(root.join(tail));
            }
        }
    } else if cfg!(target_os = "macos") {
        candidates.push("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome".into());
        candidates.push("/Applications/Chromium.app/Contents/MacOS/Chromium".into());
        candidates.push("/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge".into());
    }
    if let Some(found) = candidates.into_iter().find(|p| p.is_file()) {
        return Some(found);
    }
    find_on_path(&[
        "chrome",
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
        "msedge",
        "microsoft-edge",
    ])
}

/// Locate yt-dlp: the configured path, then `PATH`, then common install spots.
pub fn find_yt_dlp(cfg: &YoutubeConfig) -> Option<PathBuf> {
    if let Some(p) = &cfg.yt_dlp_path {
        return p.is_file().then(|| p.clone());
    }
    if let Some(p) = std::env::var_os("SCRAPR_YT_DLP").filter(|v| !v.is_empty()) {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Some(p) = find_on_path(&["yt-dlp"]) {
        return Some(p);
    }
    let exe = if cfg!(windows) {
        "yt-dlp.exe"
    } else {
        "yt-dlp"
    };
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(home) = dirs::home_dir() {
        candidates.push(home.join(".local").join("bin").join(exe));
        candidates.push(home.join("scoop").join("shims").join(exe));
        candidates.push(home.join("bin").join(exe));
    }
    if let Some(local) = dirs::data_local_dir() {
        candidates.push(
            local
                .join("Microsoft")
                .join("WinGet")
                .join("Links")
                .join(exe),
        );
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// A commented starter config for `scrapr config init`.
pub const CONFIG_TEMPLATE: &str = r#"# scrapr configuration. Every key is optional; the values shown are the defaults.
# Location: %LOCALAPPDATA%\scrapr\scrapr.toml (or $SCRAPR_HOME\scrapr.toml).
# Do not put passwords here. scrapr never needs them.

# User-Agent for plain HTTP requests. Honest by default.
# user_agent = "scrapr/0.1.0 (personal research tool)"

# timeout_secs = 30
# max_body_bytes = 10485760
# max_redirects = 10
# retries = 2
# retry_backoff_ms = 500

# Allow localhost and private network addresses (turns the SSRF guard off).
# allow_private = false
# Or exempt only specific hosts ("host" or "host:port").
# allow_hosts = ["localhost:8080"]

# proxy = "http://127.0.0.1:8080"

# Cookie file to load on start (Netscape cookies.txt or JSON export).
# Keep it outside any git repository.
# cookie_file = 'C:\Users\you\AppData\Local\scrapr\cookies.txt'

# [headers]
# Accept-Language = "en-US,en;q=0.9"

# [rate_limit]
# default_rps = 1.0
# [rate_limit.domains]
# "reddit.com" = 0.5

# [cache]
# enabled = true
# ttl_secs = 3600

# [browser]
# chrome_path = 'C:\Program Files\Google\Chrome\Application\chrome.exe'
# profile = "default"
# headless = true
# nav_timeout_secs = 30
# settle_ms = 4000
# lock_timeout_secs = 60
# More sites to read with your saved login straight away (after `scrapr login`),
# instead of only when they show a login wall.
# login_first = ["example.org"]

# [youtube]
# yt_dlp_path = 'C:\Users\you\.local\bin\yt-dlp.exe'
# Caption languages in order of preference.
# languages = ["en"]
# Time limit for one yt-dlp run.
# timeout_secs = 120
# Extra arguments for every yt-dlp run. They go last, so they win.
# extra_args = ["--js-runtimes", "node"]

# [reddit]
# Reddit asks for a descriptive User-Agent.
# user_agent = "windows:scrapr:0.1.0 (by /u/yourname)"
# Comments asked for per thread (Reddit's maximum is 500).
# comment_limit = 200
# Posts asked for per listing (Reddit's maximum is 100).
# listing_limit = 25

# [x]
# When a post's page cannot be read (x.com turns the headless browser away),
# ask X's public embed service for the post's text, author and date.
# use_embed = true

# Defaults for the MCP server (`scrapr mcp`).
# [mcp]
# Most characters of page content per tool call (longer content is paged).
# max_chars = 30000
# Most links listed per tool call.
# max_links = 40
# Close the browser after this many idle seconds.
# browser_idle_secs = 30
# Answer `timeout` when a tool call takes longer than this many seconds.
# Keep it below the MCP client's own tool timeout.
# call_timeout_secs = 240

# Named selectors for `scrapr fetch --selector price`.
# [selectors.price]
# css = ".price"
# [selectors.image]
# css = "img.hero"
# attr = "src"
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_polite_and_safe() {
        let c = Config::default();
        assert!(c.user_agent.starts_with("scrapr/"));
        assert_eq!(c.rate_limit.default_rps, 1.0);
        assert!(!c.allow_private);
        assert!(c.cache.enabled);
        assert_eq!(c.cache.ttl_secs, 3600);
        assert!(c.browser.headless);
        assert_eq!(c.browser.profile, "default");
        assert!(c.cookie_file.is_none());
        c.validate().unwrap();
    }

    #[test]
    fn parses_a_full_config() {
        let toml = r#"
            user_agent = "my-agent/1.0"
            timeout_secs = 12
            allow_private = true
            cookie_file = 'C:\secret\cookies.txt'

            [headers]
            Accept-Language = "en-CA"

            [rate_limit]
            default_rps = 2.5
            [rate_limit.domains]
            "reddit.com" = 0.5

            [cache]
            enabled = false
            ttl_secs = 60

            [browser]
            chrome_path = 'C:\chrome.exe'
            profile = "work"
            headless = false

            [youtube]
            yt_dlp_path = 'C:\yt-dlp.exe'
            languages = ["en", "fr"]

            [reddit]
            comment_limit = 50

            [selectors.price]
            css = ".price"
            [selectors.image]
            css = "img"
            attr = "src"
        "#;
        let c = Config::from_toml_str(toml).unwrap();
        assert_eq!(c.user_agent, "my-agent/1.0");
        assert_eq!(c.timeout_secs, 12);
        assert!(c.allow_private);
        assert_eq!(c.headers["Accept-Language"], "en-CA");
        assert_eq!(c.rate_limit.default_rps, 2.5);
        assert_eq!(c.rate_limit.domains["reddit.com"], 0.5);
        assert!(!c.cache.enabled);
        assert_eq!(c.browser.profile, "work");
        assert!(!c.browser.headless);
        assert_eq!(c.youtube.languages, vec!["en", "fr"]);
        assert_eq!(c.reddit.comment_limit, 50);
        assert_eq!(c.selectors["price"].css, ".price");
        assert_eq!(c.selectors["image"].attr.as_deref(), Some("src"));
        // untouched keys keep their defaults
        assert_eq!(c.max_redirects, 10);
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let err = Config::from_toml_str("user_agnet = \"typo\"").unwrap_err();
        assert!(err.to_string().contains("user_agnet"), "{err}");
    }

    #[test]
    fn errors_name_the_line_and_do_not_show_it() {
        for broken in [
            "retries = 1\n[headers]\nAuthorization = \"Bearer SECRET",
            "retries = 1\n[headers]\nAuthorization = Bearer SECRET",
            "retries = 1\n\nheaders = \"Bearer SECRET\"",
            "retries = 1\n\nretries = \"a \\\" SECRET\"",
            "[headers]\n\nAuthorization = [\"SECRET\"]",
        ] {
            let err = Config::from_toml_str(broken).unwrap_err().to_string();
            assert!(!err.contains("SECRET"), "{err}");
            assert!(err.contains("line 3"), "{err}");
        }
    }

    #[test]
    fn invalid_values_are_rejected() {
        assert!(Config::from_toml_str("timeout_secs = 0").is_err());
        assert!(Config::from_toml_str("[rate_limit]\ndefault_rps = -1").is_err());
        assert!(Config::from_toml_str("[browser]\nprofile = \"../evil\"").is_err());
        assert!(Config::from_toml_str("proxy = \"ftp://x\"").is_err());
        assert!(Config::from_toml_str("user_agent = \"a\\nb\"").is_err());
    }

    #[test]
    fn the_template_is_valid_toml_and_parses_when_uncommented() {
        Config::from_toml_str(CONFIG_TEMPLATE).unwrap();
        let uncommented: String = CONFIG_TEMPLATE
            .lines()
            .map(|l| {
                let t = l.trim_start();
                let is_setting = t.starts_with("# ")
                    && (t[2..].starts_with('[')
                        || t[2..].starts_with('"')
                        || t[2..]
                            .split_once(" = ")
                            .is_some_and(|(k, _)| !k.contains(' ')));
                if is_setting {
                    t[2..].to_string()
                } else {
                    l.to_string()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let c = Config::from_toml_str(&uncommented).unwrap();
        assert_eq!(c.selectors["image"].attr.as_deref(), Some("src"));
        assert_eq!(c.rate_limit.domains["reddit.com"], 0.5);
        assert_eq!(c.youtube.extra_args, ["--js-runtimes", "node"]);
        // Apart from the example values, the template shows the defaults.
        let d = Config::default();
        assert_eq!(c.reddit.comment_limit, d.reddit.comment_limit);
        assert_eq!(c.reddit.listing_limit, d.reddit.listing_limit);
        assert_eq!(c.youtube.languages, d.youtube.languages);
        assert_eq!(c.youtube.timeout_secs, d.youtube.timeout_secs);
    }

    #[test]
    fn adapter_settings_are_validated() {
        assert!(Config::from_toml_str("[youtube]\nlanguages = [\"en us\"]").is_err());
        assert!(Config::from_toml_str("[youtube]\nlanguages = [\"pt-BR\", \"en\"]").is_ok());
        assert!(Config::from_toml_str("[youtube]\ntimeout_secs = 0").is_err());
        assert!(Config::from_toml_str("[reddit]\ncomment_limit = 0").is_err());
        assert!(Config::from_toml_str("[reddit]\nlisting_limit = 0").is_err());
        assert!(Config::from_toml_str("[reddit]\npublic_base = \"ftp://x\"").is_err());
        assert!(Config::from_toml_str("[reddit]\nsession_base = \"nonsense\"").is_err());
        assert!(Config::from_toml_str("[x]\nbase_url = \"nonsense\"").is_err());
        assert_eq!(Config::default().x.base_url, "https://x.com");
        assert_eq!(
            Config::default().x.embed_url,
            "https://publish.x.com/oembed"
        );
        assert!(Config::from_toml_str("[x]\nembed_url = \"nonsense\"").is_err());
        assert!(Config::default().x.use_embed);
        assert!(
            !Config::from_toml_str("[x]\nuse_embed = false")
                .unwrap()
                .x
                .use_embed
        );
        assert!(Config::from_toml_str("[mcp]\nmax_chars = 10").is_err());
        assert!(Config::from_toml_str("[mcp]\nbrowser_idle_secs = 0").is_err());
        assert!(Config::from_toml_str("[mcp]\ncall_timeout_secs = 0").is_err());
        let c = Config::from_toml_str("[mcp]\nmax_chars = 5000\nmax_links = 0").unwrap();
        assert_eq!((c.mcp.max_chars, c.mcp.max_links), (5000, 0));
        assert_eq!(c.mcp.browser_idle_secs, 30);
        assert_eq!(c.mcp.call_timeout_secs, 240);
        assert!(is_language_code("zh-Hans"));
        assert!(!is_language_code(""));
        assert!(!is_language_code("en,de"));
    }

    #[test]
    fn profile_names_cannot_escape_the_profiles_dir() {
        let p = Paths::with_home("/tmp/scrapr-home");
        assert!(p.profile_dir("default").is_ok());
        assert!(p.profile_dir("work_2-b").is_ok());
        for bad in ["", "..", "a/b", "a\\b", "a b", "c:evil", &"x".repeat(65)] {
            assert!(p.profile_dir(bad).is_err(), "{bad:?} should be rejected");
        }
        assert!(
            p.profile_dir("default")
                .unwrap()
                .starts_with(p.profiles_dir())
        );
    }

    #[test]
    fn redaction_hides_credentials() {
        let mut c = Config {
            proxy: Some("http://user:hunter2@proxy.example:8080".into()),
            ..Config::default()
        };
        c.headers
            .insert("Authorization".into(), "Bearer abc".into());
        c.headers.insert("X-Api-Key".into(), "k".into());
        c.headers.insert("Accept-Language".into(), "en".into());
        let r = c.redacted();
        let shown = r.to_toml_string().unwrap();
        assert!(!shown.contains("hunter2"), "{shown}");
        assert!(!shown.contains("Bearer abc"), "{shown}");
        assert_eq!(r.headers["X-Api-Key"], "<redacted>");
        assert_eq!(r.headers["Accept-Language"], "en");
    }

    #[test]
    fn load_prefers_explicit_then_home_then_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_home(dir.path());
        // nothing on disk: defaults
        let loaded = Config::load(None, &paths).unwrap();
        assert!(loaded.source.is_none());
        assert_eq!(loaded.config, Config::default());
        // home config
        std::fs::write(paths.config_file(), "timeout_secs = 7").unwrap();
        let loaded = Config::load(None, &paths).unwrap();
        assert_eq!(loaded.config.timeout_secs, 7);
        assert_eq!(loaded.source, Some(paths.config_file()));
        // explicit wins
        let other = dir.path().join("other.toml");
        std::fs::write(&other, "timeout_secs = 9").unwrap();
        let loaded = Config::load(Some(&other), &paths).unwrap();
        assert_eq!(loaded.config.timeout_secs, 9);
        // explicit but missing is an error, not a silent default
        assert!(Config::load(Some(&dir.path().join("nope.toml")), &paths).is_err());
    }

    #[test]
    fn configured_tool_paths_must_exist() {
        let cfg = BrowserConfig {
            chrome_path: Some("/definitely/not/here/chrome".into()),
            ..BrowserConfig::default()
        };
        assert_eq!(find_chrome(&cfg), None);
        let cfg = YoutubeConfig {
            yt_dlp_path: Some("/definitely/not/here/yt-dlp".into()),
            ..YoutubeConfig::default()
        };
        assert_eq!(find_yt_dlp(&cfg), None);
    }
}
