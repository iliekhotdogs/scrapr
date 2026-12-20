//! Cookie import: Netscape `cookies.txt` and JSON exports.
//!
//! Cookies are session secrets. They are read from a file the user points
//! at, kept in memory, and never logged: the `Debug` output of
//! [`ImportedCookie`] hides the value, and error messages never include it.

use crate::error::{Result, ScraprError};
use serde_json::Value;
use std::fmt;
use std::path::Path;
use url::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SameSite {
    Strict,
    Lax,
    None,
}

#[derive(Clone, PartialEq, Eq)]
pub struct ImportedCookie {
    pub name: String,
    pub value: String,
    /// Lowercase host, without a leading dot.
    pub domain: String,
    /// Whether the cookie also applies to subdomains of `domain`.
    pub include_subdomains: bool,
    pub path: String,
    pub secure: bool,
    pub http_only: bool,
    /// Expiry as unix seconds. `None` is a session cookie.
    pub expires: Option<i64>,
    pub same_site: Option<SameSite>,
}

impl fmt::Debug for ImportedCookie {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImportedCookie")
            .field("name", &self.name)
            .field("value", &"<redacted>")
            .field("domain", &self.domain)
            .field("include_subdomains", &self.include_subdomains)
            .field("path", &self.path)
            .field("secure", &self.secure)
            .field("http_only", &self.http_only)
            .field("expires", &self.expires)
            .finish()
    }
}

impl ImportedCookie {
    pub fn is_expired(&self, now: i64) -> bool {
        self.expires.is_some_and(|e| e <= now)
    }

    pub fn matches_host(&self, host: &str) -> bool {
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        host == self.domain
            || (self.include_subdomains && host.ends_with(&format!(".{}", self.domain)))
    }

    /// The origin this cookie belongs to, used to file it in a cookie jar.
    pub fn origin_url(&self) -> Option<Url> {
        let scheme = if self.secure { "https" } else { "http" };
        let host = if self.domain.contains(':') && !self.domain.starts_with('[') {
            format!("[{}]", self.domain)
        } else {
            self.domain.clone()
        };
        Url::parse(&format!("{scheme}://{host}/")).ok()
    }

    /// A `Set-Cookie` header value equivalent to this cookie at time `now`.
    pub fn set_cookie_header(&self, now: i64) -> String {
        let mut s = format!("{}={}; Path={}", self.name, self.value, self.path);
        if self.include_subdomains {
            s.push_str(&format!("; Domain={}", self.domain));
        }
        if self.secure {
            s.push_str("; Secure");
        }
        if self.http_only {
            s.push_str("; HttpOnly");
        }
        if let Some(exp) = self.expires {
            s.push_str(&format!("; Max-Age={}", exp.saturating_sub(now)));
        }
        match self.same_site {
            Some(SameSite::Strict) => s.push_str("; SameSite=Strict"),
            Some(SameSite::Lax) => s.push_str("; SameSite=Lax"),
            Some(SameSite::None) => s.push_str("; SameSite=None"),
            None => {}
        }
        s
    }
}

/// The `Cookie` request header for `url` from a set of cookies, or `None`
/// when none of them apply. The value is a secret: never log it.
pub fn cookie_header(cookies: &[ImportedCookie], url: &Url, now: i64) -> Option<String> {
    let host = url.host_str()?;
    let path = url.path();
    let https = url.scheme() == "https";
    let mut applicable: Vec<&ImportedCookie> = cookies
        .iter()
        .filter(|c| !c.is_expired(now) && c.matches_host(host) && (https || !c.secure))
        .filter(|c| {
            let p = c.path.as_str();
            p == "/"
                || path == p
                || (path.starts_with(p) && (p.ends_with('/') || path[p.len()..].starts_with('/')))
        })
        .collect();
    if applicable.is_empty() {
        return None;
    }
    // More specific paths first, as browsers do.
    applicable.sort_by_key(|c| std::cmp::Reverse(c.path.len()));
    Some(
        applicable
            .iter()
            .map(|c| format!("{}={}", c.name, c.value))
            .collect::<Vec<_>>()
            .join("; "),
    )
}

/// Read and parse a cookie file (format auto-detected).
pub fn load_cookie_file(path: &Path) -> Result<Vec<ImportedCookie>> {
    let content = std::fs::read_to_string(path)
        .map_err(|e| ScraprError::Cookies(format!("cannot read {}: {e}", path.display())))?;
    parse_cookies(&content).map_err(|e| match e {
        ScraprError::Cookies(m) => ScraprError::Cookies(format!("{}: {m}", path.display())),
        other => other,
    })
}

/// Parse cookie file content: JSON when it starts with `[` or `{`,
/// Netscape `cookies.txt` otherwise.
pub fn parse_cookies(content: &str) -> Result<Vec<ImportedCookie>> {
    let trimmed = content.trim_start_matches('\u{feff}').trim_start();
    let cookies = if trimmed.starts_with('[') || trimmed.starts_with('{') {
        parse_json(trimmed)?
    } else {
        parse_netscape(trimmed)?
    };
    if cookies.is_empty() {
        return Err(ScraprError::Cookies("no cookies found".into()));
    }
    Ok(cookies)
}

fn normalize_domain(raw: &str) -> (String, bool) {
    let raw = raw.trim();
    let dotted = raw.starts_with('.');
    (
        raw.trim_start_matches('.')
            .trim_end_matches('.')
            .to_ascii_lowercase(),
        dotted,
    )
}

fn parse_bool_flag(s: &str) -> bool {
    matches!(s.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes")
}

fn parse_netscape(content: &str) -> Result<Vec<ImportedCookie>> {
    let mut out = Vec::new();
    for (idx, raw_line) in content.lines().enumerate() {
        let mut line = raw_line.trim_end_matches(['\r', '\n']);
        if line.trim().is_empty() {
            continue;
        }
        let mut http_only = false;
        if let Some(rest) = line.strip_prefix("#HttpOnly_") {
            http_only = true;
            line = rest;
        } else if line.trim_start().starts_with('#') {
            continue;
        }
        let mut fields: Vec<&str> = line.split('\t').collect();
        if fields.len() < 6 {
            // Some tools write spaces instead of tabs.
            fields = line.split_whitespace().collect();
        }
        if fields.len() < 6 {
            return Err(ScraprError::Cookies(format!(
                "line {}: expected 7 tab-separated fields, found {}",
                idx + 1,
                fields.len()
            )));
        }
        let (domain, dotted) = normalize_domain(fields[0]);
        if domain.is_empty() {
            return Err(ScraprError::Cookies(format!(
                "line {}: empty domain",
                idx + 1
            )));
        }
        let expires_raw = fields[4].trim();
        let expires = expires_raw
            .parse::<i64>()
            .ok()
            .or_else(|| expires_raw.parse::<f64>().ok().map(|f| f as i64))
            .filter(|e| *e > 0);
        let name = fields[5].to_string();
        if name.is_empty() {
            return Err(ScraprError::Cookies(format!(
                "line {}: empty cookie name",
                idx + 1
            )));
        }
        let value = if fields.len() > 7 {
            fields[6..].join("\t")
        } else {
            fields.get(6).copied().unwrap_or("").to_string()
        };
        out.push(ImportedCookie {
            name,
            value,
            domain,
            include_subdomains: dotted || parse_bool_flag(fields[1]),
            path: if fields[2].is_empty() {
                "/".into()
            } else {
                fields[2].to_string()
            },
            secure: parse_bool_flag(fields[3]),
            http_only,
            expires,
            same_site: None,
        });
    }
    Ok(out)
}

fn json_bool(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<bool> {
    keys.iter()
        .find_map(|k| obj.get(*k).and_then(Value::as_bool))
}

fn parse_json(content: &str) -> Result<Vec<ImportedCookie>> {
    // Never echo serde's message verbatim: it can quote file content.
    let root: Value = serde_json::from_str(content).map_err(|e| {
        ScraprError::Cookies(format!(
            "invalid JSON at line {} column {}",
            e.line(),
            e.column()
        ))
    })?;
    let items: &Vec<Value> = match &root {
        Value::Array(a) => a,
        Value::Object(o) => match o.get("cookies") {
            Some(Value::Array(a)) => a,
            _ => {
                return Err(ScraprError::Cookies(
                    "expected a JSON array of cookies or an object with a `cookies` array".into(),
                ));
            }
        },
        _ => {
            return Err(ScraprError::Cookies(
                "expected a JSON array of cookies".into(),
            ));
        }
    };
    let mut out = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            return Err(ScraprError::Cookies(format!(
                "cookie #{}: not an object",
                idx + 1
            )));
        };
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .filter(|n| !n.is_empty())
            .ok_or_else(|| ScraprError::Cookies(format!("cookie #{}: missing `name`", idx + 1)))?
            .to_string();
        let value = match obj.get("value") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            Some(Value::Bool(b)) => b.to_string(),
            _ => String::new(),
        };
        let from_url = obj
            .get("url")
            .and_then(Value::as_str)
            .and_then(|u| Url::parse(u).ok());
        let (domain, dotted) = match obj.get("domain").and_then(Value::as_str) {
            Some(d) if !d.trim().is_empty() => normalize_domain(d),
            _ => match from_url.as_ref().and_then(|u| u.host_str()) {
                Some(h) => (h.to_ascii_lowercase(), false),
                None => {
                    return Err(ScraprError::Cookies(format!(
                        "cookie #{} (`{name}`): missing `domain`",
                        idx + 1
                    )));
                }
            },
        };
        let include_subdomains = match json_bool(obj, &["hostOnly", "host_only"]) {
            Some(host_only) => !host_only,
            None => dotted,
        };
        let session = json_bool(obj, &["session"]).unwrap_or(false);
        let expires = if session {
            None
        } else {
            ["expirationDate", "expires", "expiry", "expiration"]
                .iter()
                .find_map(|k| obj.get(*k).and_then(Value::as_f64))
                .map(|f| if f > 1.0e11 { f / 1000.0 } else { f })
                .map(|f| f as i64)
                .filter(|e| *e > 0)
        };
        let same_site = obj
            .get("sameSite")
            .or_else(|| obj.get("same_site"))
            .and_then(Value::as_str)
            .and_then(|s| match s.to_ascii_lowercase().as_str() {
                "strict" => Some(SameSite::Strict),
                "lax" => Some(SameSite::Lax),
                "none" | "no_restriction" => Some(SameSite::None),
                _ => None,
            });
        let secure = json_bool(obj, &["secure"])
            .unwrap_or_else(|| from_url.as_ref().is_some_and(|u| u.scheme() == "https"));
        out.push(ImportedCookie {
            name,
            value,
            domain,
            include_subdomains,
            path: obj
                .get("path")
                .and_then(Value::as_str)
                .filter(|p| !p.is_empty())
                .unwrap_or("/")
                .to_string(),
            secure,
            http_only: json_bool(obj, &["httpOnly", "httponly", "http_only"]).unwrap_or(false),
            expires,
            same_site,
        });
    }
    Ok(out)
}

/// Build a cookie jar for the HTTP client from imported cookies.
/// Expired cookies are skipped. Returns the jar and how many were loaded.
pub fn build_jar(cookies: &[ImportedCookie], now: i64) -> (reqwest::cookie::Jar, usize) {
    let jar = reqwest::cookie::Jar::default();
    let mut loaded = 0;
    for c in cookies {
        if c.is_expired(now) {
            continue;
        }
        if let Some(url) = c.origin_url() {
            jar.add_cookie_str(&c.set_cookie_header(now), &url);
            loaded += 1;
        }
    }
    (jar, loaded)
}

/// Serialize cookies in Netscape `cookies.txt` form (what yt-dlp reads).
pub fn to_netscape(cookies: &[ImportedCookie]) -> String {
    let mut s = String::from("# Netscape HTTP Cookie File\n");
    for c in cookies {
        let flag = |b: bool| if b { "TRUE" } else { "FALSE" };
        let domain = if c.include_subdomains {
            format!(".{}", c.domain)
        } else {
            c.domain.clone()
        };
        let prefix = if c.http_only { "#HttpOnly_" } else { "" };
        s.push_str(&format!(
            "{prefix}{domain}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            flag(c.include_subdomains),
            c.path,
            flag(c.secure),
            c.expires.unwrap_or(0),
            c.name,
            c.value
        ));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::cookie::CookieStore;

    const NETSCAPE: &str = "# Netscape HTTP Cookie File\n\
# This is a generated file! Do not edit.\n\
\n\
.example.com\tTRUE\t/\tTRUE\t4102444800\tsession\tabc123\n\
#HttpOnly_.example.com\tTRUE\t/\tTRUE\t4102444800\thttponly_cookie\tsecret-value\n\
www.example.org\tFALSE\t/app\tFALSE\t0\ttemp\tsession only\n\
127.0.0.1\tFALSE\t/\tFALSE\t4102444800\tlocal\t1\n";

    #[test]
    fn parses_netscape_cookies_txt() {
        let cookies = parse_cookies(NETSCAPE).unwrap();
        assert_eq!(cookies.len(), 4);
        let c = &cookies[0];
        assert_eq!(c.name, "session");
        assert_eq!(c.value, "abc123");
        assert_eq!(c.domain, "example.com");
        assert!(c.include_subdomains);
        assert!(c.secure);
        assert!(!c.http_only);
        assert_eq!(c.expires, Some(4102444800));
        assert!(cookies[1].http_only);
        assert_eq!(cookies[1].name, "httponly_cookie");
        let t = &cookies[2];
        assert_eq!(t.domain, "www.example.org");
        assert!(!t.include_subdomains);
        assert_eq!(t.path, "/app");
        assert_eq!(t.expires, None);
        assert_eq!(t.value, "session only");
        assert_eq!(cookies[3].domain, "127.0.0.1");
    }

    #[test]
    fn parses_browser_extension_json() {
        let json = r#"[
          {"domain": ".reddit.com", "expirationDate": 4102444800.5, "hostOnly": false,
           "httpOnly": true, "name": "reddit_session", "path": "/", "sameSite": "no_restriction",
           "secure": true, "session": false, "value": "tok"},
          {"domain": "old.reddit.com", "hostOnly": true, "httpOnly": false, "name": "pref",
           "path": "/", "sameSite": "lax", "secure": false, "session": true, "value": "x"}
        ]"#;
        let cookies = parse_cookies(json).unwrap();
        assert_eq!(cookies.len(), 2);
        assert_eq!(cookies[0].domain, "reddit.com");
        assert!(cookies[0].include_subdomains);
        assert!(cookies[0].http_only);
        assert_eq!(cookies[0].expires, Some(4102444800));
        assert_eq!(cookies[0].same_site, Some(SameSite::None));
        assert_eq!(cookies[1].domain, "old.reddit.com");
        assert!(!cookies[1].include_subdomains);
        assert_eq!(cookies[1].expires, None);
        assert_eq!(cookies[1].same_site, Some(SameSite::Lax));
    }

    #[test]
    fn parses_playwright_storage_state_and_url_only_cookies() {
        let json = r#"{"cookies": [
            {"name": "a", "value": "1", "domain": ".x.com", "path": "/", "expires": -1,
             "httpOnly": true, "secure": true, "sameSite": "None"},
            {"name": "b", "value": 2, "url": "https://sub.example.com/path", "expires": 4102444800000}
          ], "origins": []}"#;
        let cookies = parse_cookies(json).unwrap();
        assert_eq!(cookies.len(), 2);
        assert_eq!(cookies[0].domain, "x.com");
        assert_eq!(cookies[0].expires, None);
        assert_eq!(cookies[1].domain, "sub.example.com");
        assert_eq!(cookies[1].value, "2");
        assert!(cookies[1].secure);
        // millisecond timestamps are converted to seconds
        assert_eq!(cookies[1].expires, Some(4102444800));
    }

    #[test]
    fn rejects_empty_and_malformed_files_without_leaking_values() {
        assert!(parse_cookies("").is_err());
        assert!(parse_cookies("# only a comment\n").is_err());
        assert!(parse_cookies("[]").is_err());
        let err = parse_cookies("example.com\tTRUE\tsupersecretvalue\n").unwrap_err();
        assert!(!err.to_string().contains("supersecretvalue"), "{err}");
        let err = parse_cookies(r#"[{"name": "a", "value": "supersecretvalue"}]"#).unwrap_err();
        assert!(!err.to_string().contains("supersecretvalue"), "{err}");
        let err = parse_cookies(r#"[{"name": "a", "value": "supersecretvalue" "#).unwrap_err();
        assert!(!err.to_string().contains("supersecretvalue"), "{err}");
    }

    #[test]
    fn debug_output_never_shows_the_value() {
        let cookies = parse_cookies(NETSCAPE).unwrap();
        let dbg = format!("{cookies:?}");
        assert!(!dbg.contains("abc123"), "{dbg}");
        assert!(!dbg.contains("secret-value"), "{dbg}");
        assert!(dbg.contains("<redacted>"));
    }

    #[test]
    fn jar_sends_cookies_only_where_they_belong() {
        let cookies = parse_cookies(NETSCAPE).unwrap();
        let (jar, loaded) = build_jar(&cookies, 1_700_000_000);
        assert_eq!(loaded, 4);
        let header = |u: &str| {
            jar.cookies(&Url::parse(u).unwrap())
                .map(|h| h.to_str().unwrap().to_string())
                .unwrap_or_default()
        };
        let sub = header("https://sub.example.com/page");
        assert!(sub.contains("session=abc123"), "{sub}");
        assert!(sub.contains("httponly_cookie=secret-value"), "{sub}");
        // Secure cookies are not sent over plain http.
        assert_eq!(header("http://sub.example.com/page"), "");
        // Host-only cookie with a path.
        assert!(header("http://www.example.org/app/x").contains("temp=session only"));
        assert_eq!(header("http://www.example.org/other"), "");
        assert_eq!(header("http://sub.www.example.org/app"), "");
        // IP host, any port.
        assert_eq!(header("http://127.0.0.1:4567/"), "local=1");
        assert_eq!(header("https://unrelated.test/"), "");
    }

    #[test]
    fn expired_cookies_are_not_loaded() {
        let cookies = parse_cookies("example.com\tFALSE\t/\tFALSE\t1000\told\tv\n").unwrap();
        assert!(cookies[0].is_expired(2000));
        let (jar, loaded) = build_jar(&cookies, 2000);
        assert_eq!(loaded, 0);
        assert!(
            jar.cookies(&Url::parse("http://example.com/").unwrap())
                .is_none()
        );
    }

    #[test]
    fn netscape_output_round_trips() {
        let cookies = parse_cookies(NETSCAPE).unwrap();
        let text = to_netscape(&cookies);
        assert_eq!(parse_cookies(&text).unwrap(), cookies);
    }

    #[test]
    fn host_matching_respects_subdomain_flag() {
        let cookies = parse_cookies(NETSCAPE).unwrap();
        assert!(cookies[0].matches_host("example.com"));
        assert!(cookies[0].matches_host("a.b.example.com"));
        assert!(!cookies[0].matches_host("notexample.com"));
        assert!(cookies[2].matches_host("www.example.org"));
        assert!(!cookies[2].matches_host("x.www.example.org"));
    }
}
