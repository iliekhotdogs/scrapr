//! Static HTTP fetcher.
//!
//! One GET goes through, in order: the SSRF guard, the per-domain rate
//! limiter, the request itself, and manual redirect handling (so every hop
//! is guarded and rate limited too). Transient failures (network errors,
//! 429, 5xx) are retried with exponential backoff and jitter. Bodies are
//! read up to a size cap.

use crate::error::{Result, ScraprError};
use crate::guard::{GuardedResolver, SsrfBlocked, SsrfGuard, find_ssrf_block};
use crate::rate::{RateLimiter, SITE_STOPPED};
use reqwest::header::{ACCEPT, ACCEPT_LANGUAGE, HeaderMap, HeaderName, HeaderValue, LOCATION};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use url::Url;

/// Longest `Retry-After` we are willing to sit through before giving up.
pub(crate) const MAX_RETRY_AFTER: Duration = Duration::from_secs(30);
const MAX_BACKOFF: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
pub struct HttpSettings {
    pub user_agent: String,
    pub headers: BTreeMap<String, String>,
    pub proxy: Option<String>,
    pub timeout: Duration,
    pub max_body_bytes: u64,
    pub max_redirects: u32,
    pub retries: u32,
    /// First retry delay; doubles on each further retry.
    pub backoff_base: Duration,
    /// Try again after HTTP 429. Off for swarm runs, which leave the whole
    /// site alone instead.
    pub retry_rate_limited: bool,
}

/// Per-request overrides.
#[derive(Debug, Clone, Default)]
pub struct RequestOptions {
    pub headers: Vec<(String, String)>,
    pub user_agent: Option<String>,
    pub max_body_bytes: Option<u64>,
    pub retries: Option<u32>,
    /// Send no stored cookies and keep none from the response: the request
    /// is made as a visitor without any session.
    pub anonymous: bool,
    /// A page of a site with an adapter, asked for without it and without a
    /// login: not asked for once the site is closed to links.
    pub visitor: bool,
    /// The way into a site that an adapter takes with this request: not made
    /// once another one was turned away on it ([`RateLimiter::close_way`]).
    pub way_in: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    /// URL of the response that was read (after redirects).
    pub final_url: Url,
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
    /// The body was cut at the size cap.
    pub truncated: bool,
    /// URLs visited before `final_url`.
    pub redirects: Vec<String>,
    /// Number of attempts made (1 = no retry).
    pub attempts: u32,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }

    /// The media type without parameters, lowercased.
    pub fn mime(&self) -> Option<String> {
        self.header("content-type").map(|ct| {
            ct.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
    }

    pub fn content_kind(&self) -> ContentKind {
        content_kind(self.mime().as_deref(), &self.body)
    }

    /// The body decoded to text using the declared or sniffed charset.
    pub fn text(&self) -> String {
        decode_text(&self.body, self.header("content-type"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HttpError {
    #[error("{0}")]
    Blocked(SsrfBlocked),
    #[error("request timed out")]
    Timeout,
    #[error("too many redirects (limit {0})")]
    TooManyRedirects(u32),
    #[error("redirect to an invalid or unsupported location: {0}")]
    BadRedirect(String),
    #[error("connection failed: {0}")]
    Connect(String),
    #[error("request failed: {0}")]
    Other(String),
    #[error("{SITE_STOPPED}")]
    SiteStopped,
    #[error("{WAY_CLOSED}")]
    WayClosed,
}

/// The error of a request that was not made because of
/// [`RateLimiter::close_way`].
pub(crate) const WAY_CLOSED: &str =
    "not requested: another request of this run was refused in the same way";

impl HttpError {
    pub(crate) fn is_retryable(&self) -> bool {
        matches!(self, HttpError::Timeout | HttpError::Connect(_))
    }
}

fn describe(err: &reqwest::Error) -> String {
    // The URL is left out on purpose: it may carry credentials or tokens.
    let mut parts: Vec<String> = Vec::new();
    let mut current: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(err);
    while let Some(e) = current {
        let s = e.to_string();
        if !s.is_empty() && !parts.contains(&s) {
            parts.push(s);
        }
        current = e.source();
    }
    if parts.is_empty() {
        if err.is_connect() {
            "could not connect".into()
        } else if err.is_body() || err.is_decode() {
            "error while reading the response body".into()
        } else {
            "unknown error".into()
        }
    } else {
        parts.join(": ")
    }
}

fn map_reqwest_error(err: reqwest::Error) -> HttpError {
    if let Some(blocked) = find_ssrf_block(&err) {
        return HttpError::Blocked(blocked.clone());
    }
    if err.is_timeout() {
        return HttpError::Timeout;
    }
    if err.is_connect() {
        return HttpError::Connect(describe(&err));
    }
    HttpError::Other(describe(&err))
}

/// Does this status tell of a trouble that may be over in a moment? (429 is
/// not one, but a request to stay away.)
pub(crate) fn is_passing_status(status: u16) -> bool {
    status >= 500 || matches!(status, 408 | 425)
}

pub(crate) fn is_retryable_status(status: u16) -> bool {
    matches!(status, 408 | 425 | 429 | 500 | 502 | 503 | 504)
}

fn is_sensitive_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "authorization" | "cookie" | "proxy-authorization" | "x-api-key" | "x-auth-token"
    )
}

/// Parse a `Retry-After` header: delay in seconds, or an HTTP date.
pub fn parse_retry_after(value: &str, now: chrono::DateTime<chrono::Utc>) -> Option<Duration> {
    let v = value.trim();
    if let Ok(secs) = v.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    let when = chrono::DateTime::parse_from_rfc2822(v).ok()?;
    let delta = when.with_timezone(&chrono::Utc) - now;
    Some(Duration::from_secs(delta.num_seconds().max(0) as u64))
}

pub struct HttpClient {
    client: reqwest::Client,
    /// The same client without the cookie jar.
    anonymous: reqwest::Client,
    guard: Arc<SsrfGuard>,
    limiter: Arc<RateLimiter>,
    settings: HttpSettings,
}

impl std::fmt::Debug for HttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpClient")
            .field("user_agent", &self.settings.user_agent)
            .finish_non_exhaustive()
    }
}

impl HttpClient {
    pub fn new(
        settings: HttpSettings,
        guard: Arc<SsrfGuard>,
        limiter: Arc<RateLimiter>,
        jar: Option<Arc<reqwest::cookie::Jar>>,
    ) -> Result<Self> {
        let mut defaults = HeaderMap::new();
        defaults.insert(
            ACCEPT,
            HeaderValue::from_static(
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            ),
        );
        defaults.insert(ACCEPT_LANGUAGE, HeaderValue::from_static("en-US,en;q=0.9"));

        let proxy_host = settings
            .proxy
            .as_deref()
            .and_then(|p| Url::parse(p).ok())
            .and_then(|u| u.host_str().map(str::to_owned));

        let build = |jar: Option<Arc<reqwest::cookie::Jar>>| -> Result<reqwest::Client> {
            let mut builder = reqwest::Client::builder()
                .user_agent(settings.user_agent.clone())
                .default_headers(defaults.clone())
                .redirect(reqwest::redirect::Policy::none())
                .referer(false)
                .timeout(settings.timeout)
                .connect_timeout(settings.timeout.min(Duration::from_secs(15)))
                .dns_resolver(Arc::new(GuardedResolver::new(
                    guard.clone(),
                    proxy_host.clone(),
                )));
            if let Some(jar) = jar {
                builder = builder.cookie_provider(jar);
            }
            builder = match &settings.proxy {
                Some(p) => builder.proxy(
                    reqwest::Proxy::all(p)
                        .map_err(|e| ScraprError::Config(format!("invalid proxy: {e}")))?,
                ),
                None => builder.no_proxy(),
            };
            builder
                .build()
                .map_err(|e| ScraprError::Other(format!("cannot build HTTP client: {e}")))
        };
        let client = build(Some(jar.unwrap_or_default()))?;
        let anonymous = build(None)?;
        Ok(Self {
            client,
            anonymous,
            guard,
            limiter,
            settings,
        })
    }

    pub fn settings(&self) -> &HttpSettings {
        &self.settings
    }

    fn backoff(&self, attempt: u32) -> Duration {
        let exp = attempt.saturating_sub(1).min(10);
        let base = self.settings.backoff_base.saturating_mul(1u32 << exp);
        let jitter_ms = fastrand::u64(0..=(base.as_millis() as u64 / 2).max(1));
        (base + Duration::from_millis(jitter_ms)).min(MAX_BACKOFF)
    }

    /// GET `url`, following redirects and retrying transient failures.
    ///
    /// An HTTP error status is still an `Ok` response: the caller decides
    /// what a 404 or 403 means.
    pub async fn get(
        &self,
        url: &Url,
        opts: &RequestOptions,
    ) -> std::result::Result<HttpResponse, HttpError> {
        let retries = opts.retries.unwrap_or(self.settings.retries);
        let mut attempt: u32 = 0;
        loop {
            attempt += 1;
            let outcome = self.get_once(url, opts).await;
            // None = final; Some(hint) = retryable, with the server's delay hint.
            let hint = |resp: &HttpResponse| {
                resp.header("retry-after")
                    .and_then(|v| parse_retry_after(v, chrono::Utc::now()))
            };
            if let Ok(resp) = &outcome
                && let Some(host) = resp.final_url.host_str()
            {
                if resp.status == 429 {
                    self.limiter.pause(host, hint(resp)).await;
                } else if !self.settings.retry_rate_limited
                    && is_retryable_status(resp.status)
                    && let Some(asked) = hint(resp)
                {
                    // Whoever tries again (a swarm run) does so after that.
                    let pause = Some(asked.min(MAX_RETRY_AFTER));
                    self.limiter.pause(host, pause).await;
                }
            }
            let retry: Option<Option<Duration>> = match &outcome {
                Ok(resp) if resp.status == 429 && !self.settings.retry_rate_limited => None,
                Ok(resp) if is_retryable_status(resp.status) => Some(hint(resp)),
                Err(e) if e.is_retryable() => Some(None),
                _ => None,
            };
            let delay = match retry {
                Some(hint) if attempt <= retries => match hint {
                    Some(d) if d > MAX_RETRY_AFTER => None,
                    Some(d) => Some(d.max(self.settings.backoff_base)),
                    None => Some(self.backoff(attempt)),
                },
                _ => None,
            };
            match delay {
                Some(d) => {
                    tracing::debug!(
                        host = url.host_str().unwrap_or(""),
                        attempt,
                        delay_ms = d.as_millis() as u64,
                        "retrying request"
                    );
                    tokio::time::sleep(d).await;
                }
                None => {
                    return outcome.map(|mut r| {
                        r.attempts = attempt;
                        r
                    });
                }
            }
        }
    }

    async fn get_once(
        &self,
        url: &Url,
        opts: &RequestOptions,
    ) -> std::result::Result<HttpResponse, HttpError> {
        let origin = (
            url.host_str().map(str::to_owned),
            url.port_or_known_default(),
        );
        let mut current = url.clone();
        let mut chain: Vec<String> = Vec::new();

        for _hop in 0..=self.settings.max_redirects {
            self.guard
                .check_url(&current)
                .await
                .map_err(HttpError::Blocked)?;
            let is_closed = || {
                let way = opts.way_in.as_deref();
                way.is_some_and(|way| self.limiter.is_way_closed(way))
            };
            if is_closed() {
                return Err(HttpError::WayClosed);
            }
            if let Some(host) = current.host_str() {
                self.limiter.acquire(host).await;
                if is_closed() {
                    return Err(HttpError::WayClosed);
                }
                let from = origin.0.as_deref().unwrap_or(host);
                if self.limiter.is_off_limits(host, from, opts.visitor) {
                    return Err(HttpError::SiteStopped);
                }
            }

            let same_host = current.host_str() == origin.0.as_deref()
                && current.port_or_known_default() == origin.1;
            let client = if opts.anonymous {
                &self.anonymous
            } else {
                &self.client
            };
            let mut req = client.get(current.clone());
            if let Some(ua) = &opts.user_agent {
                req = req.header(reqwest::header::USER_AGENT, ua);
            }
            let configured = self
                .settings
                .headers
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()));
            let per_request = opts.headers.iter().map(|(k, v)| (k.as_str(), v.as_str()));
            for (name, value) in configured.chain(per_request) {
                // Credentials are never forwarded to another host on redirect.
                if !same_host && is_sensitive_header(name) {
                    continue;
                }
                let (Ok(n), Ok(v)) = (
                    HeaderName::from_bytes(name.as_bytes()),
                    HeaderValue::from_str(value),
                ) else {
                    continue;
                };
                req = req.header(n, v);
            }

            let mut resp = req.send().await.map_err(map_reqwest_error)?;
            let status = resp.status();

            if status.is_redirection()
                && let Some(location) = resp.headers().get(LOCATION)
            {
                let location = location
                    .to_str()
                    .map_err(|_| HttpError::BadRedirect("non-ASCII Location header".into()))?;
                let next = current
                    .join(location)
                    .map_err(|e| HttpError::BadRedirect(e.to_string()))?;
                if !matches!(next.scheme(), "http" | "https") {
                    return Err(HttpError::BadRedirect(format!(
                        "scheme `{}` is not allowed",
                        next.scheme()
                    )));
                }
                chain.push(current.to_string());
                current = next;
                continue;
            }

            let cap = usize::try_from(opts.max_body_bytes.unwrap_or(self.settings.max_body_bytes))
                .unwrap_or(usize::MAX);
            let headers = resp.headers().clone();
            let mut body: Vec<u8> = Vec::new();
            let mut truncated = false;
            loop {
                match resp.chunk().await {
                    Ok(Some(chunk)) => {
                        let room = cap.saturating_sub(body.len());
                        if chunk.len() > room {
                            body.extend_from_slice(&chunk[..room]);
                            truncated = true;
                            break;
                        }
                        body.extend_from_slice(&chunk);
                    }
                    Ok(None) => break,
                    Err(e) => return Err(map_reqwest_error(e)),
                }
            }

            return Ok(HttpResponse {
                final_url: current,
                status: status.as_u16(),
                headers,
                body,
                truncated,
                redirects: chain,
                attempts: 1,
            });
        }
        Err(HttpError::TooManyRedirects(self.settings.max_redirects))
    }
}

/// Broad class of a response body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentKind {
    Html,
    Json,
    Xml,
    Text,
    Pdf,
    /// Something scrapr does not read (images, archives, ...).
    Binary(String),
}

/// Classify a body from its media type, sniffing when the type is missing
/// or generic.
pub fn content_kind(mime: Option<&str>, body: &[u8]) -> ContentKind {
    let mime = mime.unwrap_or("").trim().to_ascii_lowercase();
    match mime.as_str() {
        "text/html" | "application/xhtml+xml" => return ContentKind::Html,
        "application/json" | "text/json" | "application/x-ndjson" | "application/ld+json" => {
            return ContentKind::Json;
        }
        "text/xml" | "application/xml" => return ContentKind::Xml,
        "application/pdf" | "application/x-pdf" => return ContentKind::Pdf,
        "application/javascript"
        | "application/x-javascript"
        | "application/yaml"
        | "application/x-yaml"
        | "application/toml"
        | "application/csv"
        | "application/x-sh" => return ContentKind::Text,
        _ => {}
    }
    if mime.ends_with("+json") {
        return ContentKind::Json;
    }
    if mime.ends_with("+xml") {
        return ContentKind::Xml;
    }
    if mime.starts_with("text/") {
        return ContentKind::Text;
    }
    let generic = mime.is_empty()
        || mime == "application/octet-stream"
        || mime == "binary/octet-stream"
        || mime == "unknown/unknown";
    if !generic {
        return ContentKind::Binary(mime);
    }
    // Sniff.
    if body.starts_with(b"%PDF-") {
        return ContentKind::Pdf;
    }
    let head = &body[..body.len().min(2048)];
    if head.contains(&0) {
        return ContentKind::Binary("application/octet-stream".into());
    }
    let text = String::from_utf8_lossy(head);
    let start = text
        .trim_start_matches('\u{feff}')
        .trim_start()
        .to_ascii_lowercase();
    if start.starts_with("<!doctype html")
        || start.starts_with("<html")
        || start.starts_with("<head")
        || start.starts_with("<body")
    {
        return ContentKind::Html;
    }
    if start.starts_with("<?xml") || start.starts_with("<rss") || start.starts_with("<feed") {
        return if start.contains("<html") {
            ContentKind::Html
        } else {
            ContentKind::Xml
        };
    }
    if (start.starts_with('{') || start.starts_with('['))
        && serde_json::from_slice::<serde_json::Value>(body).is_ok()
    {
        return ContentKind::Json;
    }
    if start.starts_with('<') && start.contains("</") {
        return ContentKind::Html;
    }
    ContentKind::Text
}

fn charset_from_content_type(content_type: &str) -> Option<&'static encoding_rs::Encoding> {
    content_type.split(';').skip(1).find_map(|param| {
        let (k, v) = param.split_once('=')?;
        if k.trim().eq_ignore_ascii_case("charset") {
            encoding_rs::Encoding::for_label(v.trim().trim_matches(['"', '\'']).as_bytes())
        } else {
            None
        }
    })
}

fn charset_from_meta(body: &[u8]) -> Option<&'static encoding_rs::Encoding> {
    let head = String::from_utf8_lossy(&body[..body.len().min(4096)]).to_ascii_lowercase();
    let idx = head.find("charset")?;
    let rest = head[idx + "charset".len()..].trim_start();
    let rest = rest.strip_prefix('=')?.trim_start();
    let rest = rest.trim_start_matches(['"', '\'']);
    let label: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.'))
        .collect();
    encoding_rs::Encoding::for_label(label.as_bytes())
}

/// Decode a body to text: charset from the Content-Type header, else a BOM,
/// else a `<meta charset>` declaration, else UTF-8.
pub fn decode_text(body: &[u8], content_type: Option<&str>) -> String {
    let encoding = content_type
        .and_then(charset_from_content_type)
        .or_else(|| encoding_rs::Encoding::for_bom(body).map(|(e, _)| e))
        .or_else(|| charset_from_meta(body))
        .unwrap_or(encoding_rs::UTF_8);
    let (text, _, _) = encoding.decode(body);
    text.into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_accepts_seconds_and_dates() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        assert_eq!(parse_retry_after("5", now), Some(Duration::from_secs(5)));
        assert_eq!(
            parse_retry_after(" 120 ", now),
            Some(Duration::from_secs(120))
        );
        assert_eq!(
            parse_retry_after("Thu, 01 Jan 2026 00:00:30 GMT", now),
            Some(Duration::from_secs(30))
        );
        // a date in the past means "now"
        assert_eq!(
            parse_retry_after("Wed, 31 Dec 2025 23:59:00 GMT", now),
            Some(Duration::ZERO)
        );
        assert_eq!(parse_retry_after("soon", now), None);
    }

    #[test]
    fn content_kind_from_media_type() {
        assert_eq!(content_kind(Some("text/html"), b""), ContentKind::Html);
        assert_eq!(
            content_kind(Some("application/xhtml+xml"), b""),
            ContentKind::Html
        );
        assert_eq!(
            content_kind(Some("application/json"), b""),
            ContentKind::Json
        );
        assert_eq!(
            content_kind(Some("application/problem+json"), b""),
            ContentKind::Json
        );
        assert_eq!(
            content_kind(Some("application/rss+xml"), b""),
            ContentKind::Xml
        );
        assert_eq!(content_kind(Some("text/plain"), b""), ContentKind::Text);
        assert_eq!(content_kind(Some("text/markdown"), b""), ContentKind::Text);
        assert_eq!(
            content_kind(Some("application/pdf"), b"%PDF-1.7"),
            ContentKind::Pdf
        );
        assert_eq!(
            content_kind(Some("image/png"), b""),
            ContentKind::Binary("image/png".into())
        );
    }

    #[test]
    fn content_kind_is_sniffed_when_type_is_missing() {
        assert_eq!(
            content_kind(None, b"  <!DOCTYPE html><html><body>x</body></html>"),
            ContentKind::Html
        );
        assert_eq!(content_kind(None, b"{\"a\": 1}"), ContentKind::Json);
        assert_eq!(content_kind(None, b"[1, 2]"), ContentKind::Json);
        assert_eq!(content_kind(None, b"{not json"), ContentKind::Text);
        assert_eq!(
            content_kind(None, b"<?xml version=\"1.0\"?><rss></rss>"),
            ContentKind::Xml
        );
        assert_eq!(content_kind(None, b"plain words"), ContentKind::Text);
        assert_eq!(
            content_kind(Some("application/octet-stream"), b"\x00\x01\x02binary"),
            ContentKind::Binary("application/octet-stream".into())
        );
        assert_eq!(
            content_kind(Some("application/octet-stream"), b"<div><p>hi</p></div>"),
            ContentKind::Html
        );
    }

    #[test]
    fn decodes_using_header_charset() {
        // "café" in ISO-8859-1
        let body = b"caf\xe9";
        assert_eq!(
            decode_text(body, Some("text/html; charset=ISO-8859-1")),
            "café"
        );
        assert_eq!(
            decode_text(body, Some("text/html; charset=\"latin1\"")),
            "café"
        );
    }

    #[test]
    fn decodes_using_meta_charset_when_header_is_silent() {
        let mut body = b"<html><head><meta charset=\"windows-1252\"></head><body>caf".to_vec();
        body.push(0xe9);
        body.extend_from_slice(b"</body></html>");
        assert!(decode_text(&body, Some("text/html")).contains("café"));

        let mut body =
            b"<meta http-equiv=\"Content-Type\" content=\"text/html; charset=iso-8859-1\">caf"
                .to_vec();
        body.push(0xe9);
        assert!(decode_text(&body, None).contains("café"));
    }

    #[test]
    fn defaults_to_utf8_and_honours_a_bom() {
        assert_eq!(decode_text("naïve ☃".as_bytes(), None), "naïve ☃");
        let mut bom = vec![0xef, 0xbb, 0xbf];
        bom.extend_from_slice("héllo".as_bytes());
        // As in browsers, a BOM outranks the declared charset.
        assert_eq!(
            decode_text(&bom, Some("text/plain; charset=iso-8859-1")),
            "héllo"
        );
        assert_eq!(decode_text(&bom, None), "héllo");
        // invalid UTF-8 never panics
        assert!(!decode_text(b"\xff\xfe\xfd", Some("text/plain; charset=utf-8")).is_empty());
    }

    #[test]
    fn sensitive_headers_are_recognised() {
        assert!(is_sensitive_header("Authorization"));
        assert!(is_sensitive_header("cookie"));
        assert!(is_sensitive_header("X-API-Key"));
        assert!(!is_sensitive_header("Accept-Language"));
    }
}
