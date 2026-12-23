//! The result schema shared by the CLI, the library and the MCP server.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

/// Outcome of a fetch. `Ok` is only used when real content came back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Ok,
    Blocked,
    LoginRequired,
    NotFound,
    Timeout,
    Error,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Ok => "ok",
            Status::Blocked => "blocked",
            Status::LoginRequired => "login_required",
            Status::NotFound => "not_found",
            Status::Timeout => "timeout",
            Status::Error => "error",
        }
    }

    /// Stable process exit code for the CLI.
    pub fn exit_code(self) -> i32 {
        match self {
            Status::Ok => 0,
            Status::Error => 1,
            // 2 is reserved for command line usage errors.
            Status::NotFound => 3,
            Status::Blocked => 4,
            Status::LoginRequired => 5,
            Status::Timeout => 6,
        }
    }
}

/// How the content was obtained.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Method {
    Static,
    Browser,
    RedditJson,
    YtDlp,
}

impl Method {
    pub fn as_str(self) -> &'static str {
        match self {
            Method::Static => "static",
            Method::Browser => "browser",
            Method::RedditJson => "reddit_json",
            Method::YtDlp => "yt_dlp",
        }
    }
}

/// Who the site took scrapr for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewedAs {
    /// Nobody in particular: no login was sent, or the site ignored it.
    #[default]
    Visitor,
    /// The user's saved login, and there is evidence the site accepted it.
    LoggedIn,
    /// A login may have been sent, but nothing shows how the site took it.
    Unknown,
}

/// Which adapter produced the result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdapterKind {
    Generic,
    Reddit,
    Youtube,
    X,
}

impl AdapterKind {
    pub fn as_str(self) -> &'static str {
        match self {
            AdapterKind::Generic => "generic",
            AdapterKind::Reddit => "reddit",
            AdapterKind::Youtube => "youtube",
            AdapterKind::X => "x",
        }
    }
}

/// A hyperlink found in the content.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    pub url: String,
    pub text: String,
}

/// One fetched resource. Every key is always present in the JSON form so
/// consumers can rely on the shape; only `html` is optional.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FetchResult {
    pub status: Status,
    /// The URL that was asked for.
    pub url: String,
    /// The URL the content actually came from (after redirects).
    pub final_url: String,
    /// RFC 3339 UTC timestamp of the fetch.
    pub fetched_at: String,
    pub method: Method,
    pub http_status: Option<u16>,
    /// `sha256:<hex>` of the UTF-8 `text` field (before any truncation).
    pub content_hash: Option<String>,
    pub adapter: AdapterKind,
    /// Whether this is what a visitor sees or what the user's login sees.
    #[serde(default)]
    pub viewed_as: ViewedAs,
    pub title: Option<String>,
    pub text: String,
    pub markdown: String,
    pub links: Vec<Link>,
    /// Adapter-specific structured data. Always a JSON object.
    pub data: Value,
    pub cached: bool,
    pub warnings: Vec<String>,
    pub error: Option<String>,
    /// Raw HTML (static body or rendered DOM). Only present when asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub html: Option<String>,
    /// A stand-in for what a later fetch may get in full (a post without
    /// its replies, say): returned, but not kept in the cache. Not part of
    /// the JSON form.
    #[serde(skip)]
    pub stand_in: bool,
    /// The better source failed for a passing reason, so a swarm run with
    /// tries left asks again instead of settling for this. Not part of the
    /// JSON form.
    #[serde(skip)]
    pub try_again: bool,
    /// The site refused or wants a login, and what it said, even if there is
    /// something to show. A swarm run leaves the site alone then. Not part
    /// of the JSON form.
    #[serde(skip)]
    pub refused: Option<String>,
    /// Where that was, if it was not at `final_url`. Not part of the JSON
    /// form.
    #[serde(skip)]
    pub refused_at: Option<String>,
    /// X refused to show a visitor the post's page, and what it said. The
    /// posts still come from the embed service. Not part of the JSON form.
    #[serde(skip)]
    pub visitors_refused: Option<String>,
}

impl FetchResult {
    /// Was a request for this not made, because the site had refused another
    /// one of the same run?
    pub(crate) fn was_held_back(&self) -> bool {
        let says = |s: &String| s.contains(crate::rate::SITE_STOPPED);
        self.error.iter().any(says) || self.warnings.iter().any(says)
    }

    /// A blank result for `url`. The status starts as `Error` so that a
    /// result is never accidentally reported as `ok`.
    pub fn new(url: &str, method: Method, adapter: AdapterKind) -> Self {
        Self {
            status: Status::Error,
            url: url.to_string(),
            final_url: url.to_string(),
            fetched_at: now_rfc3339(),
            method,
            http_status: None,
            content_hash: None,
            adapter,
            viewed_as: ViewedAs::Visitor,
            title: None,
            text: String::new(),
            markdown: String::new(),
            links: Vec::new(),
            data: Value::Object(Map::new()),
            cached: false,
            warnings: Vec::new(),
            error: None,
            html: None,
            stand_in: false,
            try_again: false,
            refused: None,
            refused_at: None,
            visitors_refused: None,
        }
    }

    /// A failed result with the given status and message.
    pub fn failure(
        url: &str,
        method: Method,
        adapter: AdapterKind,
        status: Status,
        error: impl Into<String>,
    ) -> Self {
        let mut r = Self::new(url, method, adapter);
        r.status = status;
        r.error = Some(error.into());
        r
    }

    pub fn is_ok(&self) -> bool {
        self.status == Status::Ok
    }

    pub fn warn(&mut self, warning: impl Into<String>) {
        let w = warning.into();
        if !self.warnings.contains(&w) {
            self.warnings.push(w);
        }
    }

    /// Insert a key into `data`.
    pub fn set_data(&mut self, key: &str, value: Value) {
        if !self.data.is_object() {
            self.data = Value::Object(Map::new());
        }
        if let Some(map) = self.data.as_object_mut() {
            map.insert(key.to_string(), value);
        }
    }

    /// Fill in derived fields. Call once the content is final.
    pub fn finalize(&mut self) {
        if !self.data.is_object() {
            self.data = Value::Object(Map::new());
        }
        self.content_hash = if self.text.is_empty() {
            None
        } else {
            Some(sha256_tagged(self.text.as_bytes()))
        };
    }
}

/// `sha256:<lowercase hex>` of `bytes`.
pub fn sha256_tagged(bytes: &[u8]) -> String {
    format!("sha256:{}", sha256_hex(bytes))
}

/// Lowercase hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest.iter() {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Current time as an RFC 3339 UTC timestamp with second precision.
pub fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Current unix time in seconds.
pub fn now_unix() -> i64 {
    chrono::Utc::now().timestamp()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_serializes_snake_case() {
        assert_eq!(
            serde_json::to_string(&Status::LoginRequired).unwrap(),
            "\"login_required\""
        );
        assert_eq!(
            serde_json::to_string(&Method::RedditJson).unwrap(),
            "\"reddit_json\""
        );
        assert_eq!(serde_json::to_string(&Method::YtDlp).unwrap(), "\"yt_dlp\"");
        assert_eq!(
            serde_json::to_string(&AdapterKind::Youtube).unwrap(),
            "\"youtube\""
        );
    }

    #[test]
    fn every_schema_key_is_present_even_when_empty() {
        let r = FetchResult::new("https://example.com/", Method::Static, AdapterKind::Generic);
        let v = serde_json::to_value(&r).unwrap();
        let obj = v.as_object().unwrap();
        for key in [
            "status",
            "url",
            "final_url",
            "fetched_at",
            "method",
            "http_status",
            "content_hash",
            "adapter",
            "title",
            "text",
            "markdown",
            "links",
            "data",
            "cached",
            "warnings",
            "error",
        ] {
            assert!(obj.contains_key(key), "missing key {key}");
        }
        assert!(!obj.contains_key("html"));
        assert_eq!(obj["status"], "error");
        assert!(obj["data"].is_object());
        assert!(obj["http_status"].is_null());
    }

    #[test]
    fn a_new_result_is_never_ok_by_accident() {
        let r = FetchResult::new("https://example.com/", Method::Static, AdapterKind::Generic);
        assert!(!r.is_ok());
    }

    #[test]
    fn content_hash_is_sha256_of_text() {
        let mut r = FetchResult::new("https://example.com/", Method::Static, AdapterKind::Generic);
        r.text = "hello".into();
        r.finalize();
        assert_eq!(
            r.content_hash.as_deref(),
            Some("sha256:2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824")
        );
        r.text.clear();
        r.finalize();
        assert_eq!(r.content_hash, None);
    }

    #[test]
    fn round_trips_through_json() {
        let mut r = FetchResult::new(
            "https://example.com/",
            Method::Browser,
            AdapterKind::Generic,
        );
        r.status = Status::Ok;
        r.text = "body".into();
        r.links.push(Link {
            url: "https://example.com/a".into(),
            text: "A".into(),
        });
        r.set_data("k", serde_json::json!(1));
        r.finalize();
        let json = serde_json::to_string(&r).unwrap();
        let back: FetchResult = serde_json::from_str(&json).unwrap();
        assert_eq!(r, back);
    }

    #[test]
    fn exit_codes_are_stable() {
        assert_eq!(Status::Ok.exit_code(), 0);
        assert_eq!(Status::Error.exit_code(), 1);
        assert_eq!(Status::NotFound.exit_code(), 3);
        assert_eq!(Status::Blocked.exit_code(), 4);
        assert_eq!(Status::LoginRequired.exit_code(), 5);
        assert_eq!(Status::Timeout.exit_code(), 6);
    }

    #[test]
    fn warnings_are_deduplicated() {
        let mut r = FetchResult::new("https://example.com/", Method::Static, AdapterKind::Generic);
        r.warn("a");
        r.warn("a");
        r.warn("b");
        assert_eq!(r.warnings, vec!["a", "b"]);
    }
}
