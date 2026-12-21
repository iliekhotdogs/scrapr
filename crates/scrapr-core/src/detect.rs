//! Heuristics that keep scrapr honest about what it got back:
//! login walls, bot blocks, and empty JavaScript shells.
//!
//! These only *detect*. Nothing here tries to get around a wall.

use crate::result::{Status, ViewedAs};
use url::Url;

/// Facts about a fetched HTML page, gathered once during extraction.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PageFacts {
    pub title: Option<String>,
    /// Characters of visible text in the whole page.
    pub visible_text_len: usize,
    pub html_len: usize,
    pub has_password_input: bool,
    /// Executable `<script>` elements (data blocks such as JSON-LD excluded).
    pub script_count: usize,
    /// A `<noscript>` block tells the reader to enable JavaScript.
    pub noscript_js_notice: bool,
    /// A well-known single-page-app mount point exists and is empty.
    pub empty_spa_root: bool,
    pub block_markers: Vec<BlockMarker>,
    pub login_markers: Vec<&'static str>,
    /// A sign that data arrives after the page itself, with what it is.
    pub loads_later: Option<&'static str>,
    /// A link or button that says "Log in", as sites show to visitors.
    pub offers_login: bool,
    /// A link or button that says "Log out", as sites show to members.
    pub offers_logout: bool,
}

/// Does the label of a link or button offer to log in?
pub fn is_login_label(label: &str) -> bool {
    matches!(
        label.trim().to_lowercase().as_str(),
        "log in"
            | "login"
            | "sign in"
            | "signin"
            | "log in / sign up"
            | "sign in / sign up"
            | "log in or sign up"
            | "sign in or sign up"
            | "log in/sign up"
            | "sign up / log in"
    )
}

/// Does the label of a link or button offer to log out?
pub fn is_logout_label(label: &str) -> bool {
    matches!(
        label.trim().to_lowercase().as_str(),
        "log out" | "logout" | "sign out" | "signout"
    )
}

/// Was a page that was asked for *with* a login served to that login?
///
/// `session_cookie` says whether the site's session cookie was still there
/// after the page loaded, for sites whose cookie is known by name (a site
/// that rejects a session usually deletes it).
pub fn viewed_as(facts: Option<&PageFacts>, session_cookie: Option<bool>) -> ViewedAs {
    let offers = |f: fn(&PageFacts) -> bool| facts.is_some_and(f);
    if offers(|f| f.offers_logout) {
        ViewedAs::LoggedIn
    } else if offers(|f| f.offers_login || f.has_password_input) {
        ViewedAs::Visitor
    } else {
        match session_cookie {
            Some(true) => ViewedAs::LoggedIn,
            Some(false) => ViewedAs::Visitor,
            None => ViewedAs::Unknown,
        }
    }
}

/// A sign that the page is a bot-defense or block page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockMarker {
    pub name: &'static str,
    /// Strong markers identify a block page on their own. Weak ones (a
    /// CAPTCHA widget, the words "access denied") only count when the page
    /// has little other content or an error status.
    pub strong: bool,
}

const SHORT_PAGE: usize = 1500;

fn normalize(s: &str) -> String {
    s.to_lowercase().replace(['\u{2019}', '\u{2018}'], "'")
}

/// Look for bot-defense markers. `html` is the raw markup, `text` the
/// visible text, `title` the page title.
pub fn scan_block_markers(html: &str, text: &str, title: &str) -> Vec<BlockMarker> {
    let html = html[..floor_char_boundary(html, 300_000)].to_ascii_lowercase();
    let text = normalize(&text[..floor_char_boundary(text, 20_000)]);
    let title = normalize(title);
    let mut out: Vec<BlockMarker> = Vec::new();
    let mut add = |name: &'static str, strong: bool| {
        if !out.iter().any(|m| m.name == name) {
            out.push(BlockMarker { name, strong });
        }
    };

    if html.contains("cf-chl-")
        || html.contains("cf_chl_opt")
        || title.starts_with("just a moment")
        || text.contains("checking your browser before accessing")
        || text.contains("enable javascript and cookies to continue")
        || text.contains("verifying you are human")
    {
        add("cloudflare_challenge", true);
    }
    if title.contains("attention required! | cloudflare")
        || text.contains("sorry, you have been blocked")
    {
        add("cloudflare_block", true);
    }
    if text.contains("pardon our interruption") || text.contains("incapsula incident") {
        add("imperva", true);
    }
    if text.contains("unusual traffic from your computer network") {
        add("google_sorry", true);
    }
    if text.contains("whoa there, pardner")
        || text.contains("blocked due to a network policy")
        || text.contains("your request has been blocked by network security")
    {
        add("reddit_block", true);
    }
    if text.contains("to discuss automated access to amazon data") {
        add("amazon_robot_check", true);
    }
    if html.contains("px-captcha") || text.contains("press & hold to confirm you are") {
        add("perimeterx", true);
    }
    if html.contains("captcha-delivery.com") {
        add("datadome", true);
    }
    if title.contains("access denied") && text.contains("you don't have permission to access") {
        add("akamai_access_denied", true);
    }
    if html.contains("g-recaptcha")
        || html.contains("h-captcha")
        || html.contains("cf-turnstile")
        || html.contains("arkoselabs")
    {
        add("captcha", false);
    }
    if text.contains("click the button below to continue shopping") {
        add("amazon_interstitial", false);
    }
    if text.contains("access denied")
        || text.contains("are you a robot")
        || text.contains("are you a human")
        || text.contains("automated requests")
        || text.contains("bot detection")
    {
        add("generic_block_text", false);
    }
    out
}

/// Look for phrases that ask the reader to log in.
pub fn scan_login_markers(text: &str, title: &str) -> Vec<&'static str> {
    let hay = format!(
        "{}\n{}",
        normalize(title),
        normalize(&text[..floor_char_boundary(text, 20_000)])
    );
    const PHRASES: &[&str] = &[
        "sign in to continue",
        "log in to continue",
        "login to continue",
        "please log in",
        "please sign in",
        "please login",
        "you must be logged in",
        "you need to be logged in",
        "you must log in",
        "you must sign in",
        "you need to log in",
        "you need to sign in",
        "login required",
        "log in to view",
        "sign in to view",
        "log in to see",
        "sign in to see",
        "members only",
        "sign in to confirm your age",
        "log in to confirm you're over 18",
        "you must be 18+ to view this community",
        "you must be invited to visit this community",
        "this is a private community",
        "this account's posts are protected",
    ];
    PHRASES
        .iter()
        .copied()
        .filter(|p| hay.contains(p))
        .collect()
}

fn floor_char_boundary(s: &str, max: usize) -> usize {
    if s.len() <= max {
        return s.len();
    }
    let mut i = max;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Does this URL look like a login or sign-in page?
pub fn is_login_url(url: &Url) -> bool {
    let host = url.host_str().unwrap_or("").to_ascii_lowercase();
    if ["login.", "signin.", "sso.", "auth.", "accounts.", "idp."]
        .iter()
        .any(|p| host.starts_with(p))
    {
        return true;
    }
    url.path_segments().is_some_and(|segments| {
        segments.into_iter().any(|seg| {
            let seg = seg.to_ascii_lowercase();
            let stem = seg.split('.').next().unwrap_or("");
            matches!(
                stem,
                "login"
                    | "log-in"
                    | "log_in"
                    | "signin"
                    | "sign-in"
                    | "sign_in"
                    | "logon"
                    | "sso"
                    | "authwall"
                    | "authenticate"
                    | "over18"
            ) || stem.ends_with("login")
                || stem.starts_with("login")
                || stem.ends_with("signin")
        })
    })
}

fn same_page(a: &Url, b: &Url) -> bool {
    a.host_str().map(str::to_ascii_lowercase) == b.host_str().map(str::to_ascii_lowercase)
        && a.path().trim_end_matches('/') == b.path().trim_end_matches('/')
}

/// Is this response a login wall? Returns the reason when it is.
pub fn detect_login_wall(
    requested: &Url,
    final_url: &Url,
    status: Option<u16>,
    facts: Option<&PageFacts>,
) -> Option<String> {
    if status == Some(401) {
        return Some("HTTP 401 (authentication required)".into());
    }
    if !same_page(requested, final_url) && is_login_url(final_url) && !is_login_url(requested) {
        return Some(format!(
            "redirected to a login page ({}{})",
            final_url.host_str().unwrap_or(""),
            final_url.path()
        ));
    }
    let facts = facts?;
    if facts.has_password_input && facts.visible_text_len < SHORT_PAGE {
        return Some("the page is a login form with no other content".into());
    }
    if let Some(marker) = facts.login_markers.first()
        && (facts.visible_text_len < SHORT_PAGE || matches!(status, Some(401 | 403)))
    {
        return Some(format!("the page asks to log in (\"{marker}\")"));
    }
    None
}

/// Is this response a bot block or rate limit? Returns the reason when it is.
pub fn detect_block(status: Option<u16>, facts: Option<&PageFacts>) -> Option<String> {
    let markers: Vec<BlockMarker> = facts.map(|f| f.block_markers.clone()).unwrap_or_default();
    let strong = markers.iter().find(|m| m.strong).map(|m| m.name);
    let weak = markers.iter().find(|m| !m.strong).map(|m| m.name);
    let short = facts.is_none_or(|f| f.visible_text_len < SHORT_PAGE);
    let suffix = |name: Option<&str>| name.map(|n| format!(" ({n})")).unwrap_or_default();
    match status {
        Some(429) => return Some("rate limited (HTTP 429)".into()),
        // LinkedIn's own code for "no automated visitors".
        Some(999) => return Some("HTTP 999 (the site refuses automated requests)".into()),
        Some(403) => return Some(format!("HTTP 403 forbidden{}", suffix(strong.or(weak)))),
        Some(451) => return Some("HTTP 451 (unavailable for legal reasons)".into()),
        _ => {}
    }
    if let Some(name) = strong {
        return Some(format!("bot-defense page ({name})"));
    }
    if let Some(name) = weak
        && (short || status.is_some_and(|s| s >= 400))
    {
        return Some(format!("bot-defense page ({name})"));
    }
    None
}

/// Does the static HTML look like an empty shell that needs JavaScript?
pub fn detect_js_shell(facts: &PageFacts) -> Option<String> {
    if facts.script_count == 0 {
        return None;
    }
    if facts.empty_spa_root && facts.visible_text_len < 400 {
        return Some("empty single-page-app root element".into());
    }
    if facts.noscript_js_notice && facts.visible_text_len < 600 {
        return Some("the page asks for JavaScript to be enabled".into());
    }
    if facts.visible_text_len < 200 {
        return Some("almost no text in the static HTML".into());
    }
    if facts.html_len > 20_000
        && facts.visible_text_len < 1000
        && facts.visible_text_len.saturating_mul(200) < facts.html_len
    {
        return Some("tiny text-to-markup ratio".into());
    }
    // A page can have a fair amount of text of its own and still be missing
    // the part it is about.
    if let Some(sign) = facts.loads_later {
        return Some(format!("its data seems to load later: {sign}"));
    }
    None
}

/// Status for a non-success HTTP code, before looking at the page itself.
pub fn status_for_http(code: u16) -> Status {
    match code {
        200..=299 => Status::Ok,
        401 => Status::LoginRequired,
        403 | 429 | 451 | 999 => Status::Blocked,
        404 | 410 => Status::NotFound,
        _ => Status::Error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    fn facts(text_len: usize) -> PageFacts {
        PageFacts {
            visible_text_len: text_len,
            html_len: text_len * 3,
            ..PageFacts::default()
        }
    }

    #[test]
    fn refusals_in_disguise_are_blocks() {
        assert!(detect_block(Some(999), None).is_some());
        assert_eq!(status_for_http(999), Status::Blocked);
        let words = "Amazon.com Click the button below to continue shopping";
        let page = PageFacts {
            block_markers: scan_block_markers("", words, "Amazon.com"),
            ..facts(words.len())
        };
        assert!(detect_block(Some(200), Some(&page)).is_some());
    }

    #[test]
    fn who_a_page_was_served_to_takes_evidence() {
        let page = |offers_login, offers_logout| PageFacts {
            offers_login,
            offers_logout,
            ..facts(5000)
        };
        let plain = page(false, false);
        // What the page shows counts for more than the cookie.
        assert_eq!(
            viewed_as(Some(&page(false, true)), Some(false)),
            ViewedAs::LoggedIn
        );
        assert_eq!(
            viewed_as(Some(&page(true, false)), Some(true)),
            ViewedAs::Visitor
        );
        assert_eq!(viewed_as(Some(&plain), Some(true)), ViewedAs::LoggedIn);
        assert_eq!(viewed_as(Some(&plain), Some(false)), ViewedAs::Visitor);
        // No evidence either way is said, not guessed.
        assert_eq!(viewed_as(Some(&plain), None), ViewedAs::Unknown);
        assert_eq!(viewed_as(None, None), ViewedAs::Unknown);

        assert!(is_login_label(" Log in "));
        assert!(!is_login_label("How to log in"));
        assert!(is_logout_label("Sign Out"));
    }

    #[test]
    fn login_urls_are_recognised() {
        for url in [
            "https://example.com/login",
            "https://example.com/login/",
            "https://example.com/login.php?next=/x",
            "https://example.com/wp-login.php",
            "https://example.com/users/sign_in",
            "https://example.com/accounts/login/?next=/p/abc",
            "https://example.com/account/signin",
            "https://x.com/i/flow/login",
            "https://www.linkedin.com/authwall?trk=x",
            "https://accounts.google.com/ServiceLogin?continue=x",
            "https://login.microsoftonline.com/common/oauth2",
            "https://www.reddit.com/login/?dest=https%3A%2F%2Fwww.reddit.com%2F",
            "https://old.reddit.com/over18?dest=x",
            "https://example.com/sso/start",
        ] {
            assert!(is_login_url(&u(url)), "{url}");
        }
        for url in [
            "https://example.com/",
            "https://example.com/blog/how-to-login-securely-guide",
            "https://example.com/catalogue/page-2.html",
            "https://example.com/authors/jane",
            "https://example.com/r/rust/comments/abc/title/",
            "https://example.com/blogging",
        ] {
            assert!(!is_login_url(&u(url)), "{url}");
        }
    }

    #[test]
    fn redirect_to_login_is_a_wall() {
        let reason = detect_login_wall(
            &u("https://example.com/private"),
            &u("https://example.com/login?next=/private"),
            Some(200),
            None,
        );
        assert!(reason.unwrap().contains("redirected to a login page"));
    }

    #[test]
    fn asking_for_the_login_page_itself_is_not_a_redirect_wall() {
        // No redirect happened; only the form heuristic may apply.
        assert_eq!(
            detect_login_wall(
                &u("https://example.com/login"),
                &u("https://example.com/login"),
                Some(200),
                Some(&facts(5000)),
            ),
            None
        );
    }

    #[test]
    fn http_401_is_a_wall() {
        assert!(
            detect_login_wall(
                &u("https://e.com/a"),
                &u("https://e.com/a"),
                Some(401),
                None
            )
            .is_some()
        );
    }

    #[test]
    fn bare_login_form_is_a_wall_but_a_rich_page_with_a_form_is_not() {
        let mut f = facts(300);
        f.has_password_input = true;
        assert!(
            detect_login_wall(
                &u("https://e.com/a"),
                &u("https://e.com/a"),
                Some(200),
                Some(&f)
            )
            .is_some()
        );
        let mut rich = facts(8000);
        rich.has_password_input = true;
        assert_eq!(
            detect_login_wall(
                &u("https://e.com/a"),
                &u("https://e.com/a"),
                Some(200),
                Some(&rich)
            ),
            None
        );
    }

    #[test]
    fn login_phrases_count_only_on_short_pages() {
        let markers = scan_login_markers("Welcome. Please log in to continue reading.", "");
        assert!(!markers.is_empty());
        let mut short = facts(200);
        short.login_markers = markers.clone();
        assert!(
            detect_login_wall(
                &u("https://e.com/a"),
                &u("https://e.com/a"),
                Some(200),
                Some(&short)
            )
            .is_some()
        );
        let mut long = facts(9000);
        long.login_markers = markers;
        assert_eq!(
            detect_login_wall(
                &u("https://e.com/a"),
                &u("https://e.com/a"),
                Some(200),
                Some(&long)
            ),
            None
        );
    }

    #[test]
    fn curly_apostrophes_are_normalised() {
        assert!(!scan_login_markers("Log in to confirm you\u{2019}re over 18", "").is_empty());
    }

    #[test]
    fn cloudflare_challenge_is_a_block() {
        let html = "<html><head><title>Just a moment...</title></head><body>\
            <script src=\"/cdn-cgi/challenge-platform/h/g/orchestrate/chl_page/v1\"></script>\
            <div class=\"cf-chl-widget\"></div>Verifying you are human.</body></html>";
        let markers = scan_block_markers(html, "Verifying you are human.", "Just a moment...");
        assert!(
            markers
                .iter()
                .any(|m| m.name == "cloudflare_challenge" && m.strong)
        );
        let mut f = facts(30);
        f.block_markers = markers;
        assert!(
            detect_block(Some(403), Some(&f))
                .unwrap()
                .contains("cloudflare")
        );
        assert!(
            detect_block(Some(200), Some(&f))
                .unwrap()
                .contains("cloudflare")
        );
        assert!(detect_block(Some(503), Some(&f)).is_some());
    }

    #[test]
    fn status_alone_can_mean_blocked() {
        assert!(detect_block(Some(429), None).unwrap().contains("429"));
        assert!(detect_block(Some(403), None).is_some());
        assert!(detect_block(Some(451), None).is_some());
        assert_eq!(detect_block(Some(200), None), None);
        assert_eq!(detect_block(Some(500), None), None);
        assert_eq!(detect_block(Some(404), None), None);
    }

    #[test]
    fn a_captcha_widget_on_a_real_article_is_not_a_block() {
        let html =
            "<html><body><article>long</article><div class=\"g-recaptcha\"></div></body></html>";
        let markers = scan_block_markers(
            html,
            "A long article about access denied errors.",
            "Article",
        );
        let mut f = facts(12_000);
        f.block_markers = markers.clone();
        assert_eq!(detect_block(Some(200), Some(&f)), None);
        // ...but the same widget on a nearly empty page is.
        let mut short = facts(60);
        short.block_markers = markers;
        assert!(detect_block(Some(200), Some(&short)).is_some());
    }

    #[test]
    fn reddit_block_page_is_detected() {
        let markers = scan_block_markers(
            "<html><body>whoa there, pardner!</body></html>",
            "whoa there, pardner! Your request has been blocked due to a network policy.",
            "Blocked",
        );
        assert!(markers.iter().any(|m| m.name == "reddit_block"));
    }

    #[test]
    fn js_shell_detection() {
        // empty SPA root
        let spa = PageFacts {
            visible_text_len: 10,
            html_len: 900,
            script_count: 2,
            empty_spa_root: true,
            ..PageFacts::default()
        };
        assert!(detect_js_shell(&spa).is_some());
        // noscript notice
        let ns = PageFacts {
            visible_text_len: 450,
            html_len: 5000,
            script_count: 1,
            noscript_js_notice: true,
            ..PageFacts::default()
        };
        assert!(detect_js_shell(&ns).unwrap().contains("JavaScript"));
        // tiny text with scripts
        let tiny = PageFacts {
            visible_text_len: 80,
            html_len: 3000,
            script_count: 3,
            ..PageFacts::default()
        };
        assert!(detect_js_shell(&tiny).is_some());
        // big markup, little text
        let ratio = PageFacts {
            visible_text_len: 600,
            html_len: 400_000,
            script_count: 20,
            ..PageFacts::default()
        };
        assert!(detect_js_shell(&ratio).unwrap().contains("ratio"));
    }

    #[test]
    fn real_pages_are_not_js_shells() {
        // a short page with no scripts at all (example.com)
        let plain = PageFacts {
            visible_text_len: 130,
            html_len: 1200,
            script_count: 0,
            ..PageFacts::default()
        };
        assert_eq!(detect_js_shell(&plain), None);
        // a normal article with scripts
        let article = PageFacts {
            visible_text_len: 9000,
            html_len: 120_000,
            script_count: 15,
            noscript_js_notice: true,
            ..PageFacts::default()
        };
        assert_eq!(detect_js_shell(&article), None);
    }

    #[test]
    fn http_codes_map_to_statuses() {
        assert_eq!(status_for_http(200), Status::Ok);
        assert_eq!(status_for_http(204), Status::Ok);
        assert_eq!(status_for_http(401), Status::LoginRequired);
        assert_eq!(status_for_http(403), Status::Blocked);
        assert_eq!(status_for_http(429), Status::Blocked);
        assert_eq!(status_for_http(451), Status::Blocked);
        assert_eq!(status_for_http(404), Status::NotFound);
        assert_eq!(status_for_http(410), Status::NotFound);
        assert_eq!(status_for_http(500), Status::Error);
        assert_eq!(status_for_http(503), Status::Error);
        assert_eq!(status_for_http(400), Status::Error);
    }

    #[test]
    fn scanning_handles_multibyte_text_at_the_cut() {
        let text = "é".repeat(30_000);
        let _ = scan_block_markers(&text, &text, "t");
        let _ = scan_login_markers(&text, "t");
    }
}
