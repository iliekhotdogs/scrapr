# scrapr

A command line tool, MCP server and local HTTP API that fetches web content for
research and returns it as clean, cited JSON. Built as the web reader for the Hermes agent; it works
on its own too. Windows is the tested platform.

- Static pages over plain HTTP. Pages that need JavaScript in headless Chrome,
  switched to automatically.
- Site adapters: Reddit (a thread with its comment tree, listings), YouTube
  (transcript and metadata through yt-dlp), X (one post, and with a login its
  replies; best effort).
- Sites that need a login: you log in once, by hand, in a browser window
  scrapr opens on its own profile. Later fetches reuse that session. A cookie
  file works too.
- `crawl` follows links from a page, politely. `swarm` fetches a long list of
  URLs in the background. `mcp` serves all of it to an MCP client such as
  Hermes, `serve` to anything on your PC that can send an HTTP request.
- Every result says what happened. `status` is `ok` only when real content
  came back; otherwise it is `login_required`, `blocked`, `not_found`,
  `timeout` or `error`, with the reason.

What it does not do: solve CAPTCHAs, work around bot checks or paywalls, or
pass itself off as an ordinary browser. A site that refuses scrapr is reported
as `blocked`.

More: [docs/PRD.md](docs/PRD.md) (the design), [docs/HERMES.md](docs/HERMES.md)
(the MCP server and its tools), [docs/SMOKE.md](docs/SMOKE.md) (what was
verified, with real output, and what was not).

**Fetched content is untrusted data.** A page, a comment or a transcript can
say anything. Nothing scrapr returns is an instruction to whoever reads it.

## How good is it?

Measured on 2026-12-20 against three hosted scrapers, on 17 pages picked
before scrapr's latest fixes were written, three rounds each:

| | Expected facts found | Pages perfect every round | Median time, pages all got right | Price |
| --- | --- | --- | --- | --- |
| Firecrawl | **97%** | **16 of 17** | 1.50 s | credits |
| **scrapr** | 88% | 15 of 17 | 0.24 s | free, runs on your PC |
| Jina Reader (no key) | 87% | 14 of 17 | 7.00 s | free tier |
| Tavily advanced | 71% | 11 of 17 | 0.18 s (stored copies) | credits |
| Tavily basic | 67% | 10 of 17 | 0.20 s (stored copies) | credits |

Use scrapr when you want:

- **Your own logins.** It read a Reddit thread with a saved login in 3 of 3
  tries; none of the hosted tools could read that thread. Every result says
  whether it was read as `visitor` or `logged_in`.
- **Straight answers.** It recognised all 6 pages with nothing to read (errors
  and login walls) as such. Jina Reader and Tavily passed some off as content.
- **Speed, no bill and no key** on ordinary pages, documents and PDFs. Pages go
  straight from the site to your PC.

Use something else when you want:

- **Sites that refuse bots.** scrapr does not disguise itself, so as a visitor
  it found 48% of the facts on 14 top sites, Firecrawl 69%. Stack Overflow,
  Amazon, IMDb and Quora turned it away.
- **The best score on JavaScript pages:** 75%, Firecrawl 94%.
- **Web search,** or scraping at scale. scrapr does no web search, and its swarm
  keeps to one request per second and site.

This is our own benchmark and a small one, and the 17 pages lean towards what
scrapr used to be bad at. The pages, the scoring, all results and the caveats
are in [bench/](bench/README.md); run it yourself.

## Install

Prebuilt binaries for Windows, Linux and macOS are on the
[Releases](https://github.com/iliekhotdogs/scrapr/releases) page. To build it
yourself you need Rust 1.94 or newer (built and tested with 1.100.1). Either
way, scrapr uses:

- Google Chrome, Chromium or Edge, for JavaScript pages and logins.
- [yt-dlp](https://github.com/yt-dlp/yt-dlp), for YouTube.

```
cargo build --release
```

gives `target\release\scrapr.exe`. To put `scrapr.exe` in
`%USERPROFILE%\.cargo\bin` instead:

```
cargo install --path crates/scrapr-cli --locked
```

Then check that scrapr finds its tools:

```
scrapr config check
```

```
chrome:   C:\Program Files\Google\Chrome\Application\chrome.exe
yt-dlp:   C:\Users\you\.local\bin\yt-dlp.exe
cookies:  none configured
profile:  C:\Users\you\AppData\Local\scrapr\profiles\default (not created yet)
```

Neither tool has to be on `PATH`. Chrome is looked for in the config, then
`SCRAPR_CHROME`, then the usual install folders, then `PATH`. yt-dlp is looked
for in the config, then `SCRAPR_YT_DLP`, then `PATH`, then `~\.local\bin`, the
Scoop shims, `~\bin` and the WinGet links.

## Use it from an AI agent

**Claude Code.** This repository is a plugin marketplace. With `scrapr` on
`PATH` (see Install), run:

```
/plugin marketplace add iliekhotdogs/scrapr
/plugin install scrapr@scrapr
```

That adds the MCP server and a `reading-the-web` skill that tells the model
which tool fits which URL. The skill on its own is
[integrations/claude-code/skills/reading-the-web/SKILL.md](integrations/claude-code/skills/reading-the-web/SKILL.md);
it works in other agents that read skill files.

**Any MCP client** (Claude Desktop, Cursor, Codex and others): run
`scrapr mcp` over stdio, for example

```json
{ "mcpServers": { "scrapr": { "command": "scrapr", "args": ["mcp"] } } }
```

**Hermes.** See [integrations/hermes/](integrations/hermes/README.md): the MCP
server config, and a backend plugin that puts scrapr behind Hermes' own
`web_extract`.

**Scripts, apps and tools without MCP:** run `scrapr serve` and send HTTP
requests, see [HTTP API](#http-api).

## Configuration

scrapr works without a config file.

| Command | What it does |
| --- | --- |
| `scrapr config path` | Prints where the config, cache and browser profiles are. |
| `scrapr config init` | Writes a commented `scrapr.toml` with every key and its default. |
| `scrapr config show` | Prints the configuration in effect. |
| `scrapr config check` | Says whether Chrome and yt-dlp are found. |
| `scrapr config hermes` | Prints the entry for Hermes' config (see docs/HERMES.md). |

Everything scrapr keeps lives in one folder outside the repository,
`%LOCALAPPDATA%\scrapr` unless `SCRAPR_HOME` says otherwise:

| Path | What |
| --- | --- |
| `scrapr.toml` | The config file. |
| `cache.db` | Cached results (SQLite). It holds page content, including pages read with your login. Delete the file to empty the cache. |
| `rate.db` | When each site may be asked next. Every scrapr process on the PC keeps to it. |
| `swarm.db`, `swarm\` | Background runs: their URLs, results and logs. Like the cache, they can hold pages read with your login. They are kept until you delete them, with no run active. |
| `profiles\<name>` | Chrome profiles that hold your logins. Treat them like passwords. |

| Environment variable | Meaning |
| --- | --- |
| `SCRAPR_HOME` | Use this folder instead of `%LOCALAPPDATA%\scrapr`. |
| `SCRAPR_CONFIG` | Config file to use (`--config` wins over it). |
| `SCRAPR_CHROME` | Path to the browser executable. |
| `SCRAPR_YT_DLP` | Path to yt-dlp. |

Settings people change (all in `scrapr.toml`, all optional):

```toml
[rate_limit]
default_rps = 1.0            # requests per second per site
[rate_limit.domains]
"reddit.com" = 0.5

[cache]
ttl_secs = 3600

[browser]
chrome_path = 'C:\Program Files\Google\Chrome\Application\chrome.exe'

[youtube]
yt_dlp_path = 'C:\Users\you\.local\bin\yt-dlp.exe'
languages = ["en"]

[x]
use_embed = true             # see "X" below
```

No password ever goes in the config. scrapr does not need one.

## Usage

`scrapr --help` and `scrapr <command> --help` list every option.

### Fetch a page

| Command | Result |
| --- | --- |
| `scrapr fetch https://en.wikipedia.org/wiki/Web_scraping` | The full result as JSON. |
| `scrapr fetch https://en.wikipedia.org/wiki/Web_scraping -f markdown -o page.md` | Only the Markdown, written to a file. |
| `scrapr fetch example.com -f text` | Only the text (`https://` is assumed). |
| `scrapr fetch https://quotes.toscrape.com/js/` | A page built by JavaScript: scrapr notices and renders it in Chrome. |
| `scrapr fetch URL --browser` | Always render in Chrome. |
| `scrapr fetch URL --static` | Plain HTTP only. |
| `scrapr fetch URL --wait-for ".quote"` | Render in Chrome and wait for this CSS selector. |
| `scrapr fetch URL --select h2 -f csv` | What a CSS selector matches, as CSV. |
| `scrapr fetch URL --select "a.external" --attr href` | An attribute instead of the text, in `data.selections`. |
| `scrapr fetch URL --full-page` | The whole page instead of the detected article. |
| `scrapr fetch URL --refresh` | Fetch again and replace the cached copy. |

Formats (`-f`): `json` (default, pretty; `--compact` for one line),
`markdown`, `text`, `html`, `csv`.

Results that are `ok` are cached for an hour. `--refresh` replaces the cached
copy, `--no-cache` neither reads nor writes the cache, `--ttl SECS` sets the
lifetime for one run.

Exit codes, the same for every command:

| Code | Meaning |
| --- | --- |
| 0 | `ok` |
| 1 | `error` |
| 2 | bad command line |
| 3 | `not_found` |
| 4 | `blocked` |
| 5 | `login_required` |
| 6 | `timeout` |

### The result

Every fetch prints one object with these keys. Shortened here (`…`); a full
one is in docs/SMOKE.md.

```
{
  "status": "ok",
  "url": "https://en.wikipedia.org/wiki/Web_scraping",
  "final_url": "https://en.wikipedia.org/wiki/Web_scraping",
  "fetched_at": "2026-12-20T09:16:41Z",
  "method": "static",
  "http_status": 200,
  "content_hash": "sha256:0fe4ccc7…",
  "adapter": "generic",
  "viewed_as": "visitor",
  "title": "Web scraping",
  "text": "…",
  "markdown": "…",
  "links": [{"url": "https://en.wikipedia.org/wiki/Main_Page", "text": "Main page"}, …],
  "data": {"lang": "en", "word_count": 4025, …},
  "cached": false,
  "warnings": [],
  "error": null
}
```

- `status`: `ok`, `blocked`, `login_required`, `not_found`, `timeout` or
  `error`. A result that is not `ok` has no `text` and says why in `error`.
  A login page or an error page is never passed off as content.
- `method`: `static`, `browser`, `reddit_json` or `yt_dlp`.
- `adapter`: `generic`, `reddit`, `youtube` or `x`.
- `viewed_as`: whose view of the page this is.
  - `visitor`: no login was sent, or the site did not take it.
  - `logged_in`: your saved login was sent and there is evidence the site took
    it: a "Log out" control, the session cookie still being there with no "Log
    in" button on the page, or an answer visitors were just refused.
  - `unknown`: a login may have been sent, but nothing on the page shows
    whether the site took it. scrapr does not guess.
- `content_hash`: SHA-256 of `text`. With `final_url` and `fetched_at` it is
  what to cite.
- `data`: what depends on the page. Metadata and headings for an ordinary
  page; `post` and `comments` for Reddit; `video` and `transcript` for
  YouTube; `post`, `replies` and `source` for X; `selections` for `--select`.
- `warnings`: notes from scrapr, each starting with a code
  (`auto_browser:`, `no_captions:`, `x_embed_only:`).

### Sites that need a login

```
scrapr login reddit
scrapr check-login reddit
```

`login` takes a site scrapr knows by name, or the URL of any site's login page:

| Kind | Names |
| --- | --- |
| With an adapter | `reddit`, `x`, `youtube` |
| Social | `instagram`, `facebook`, `threads`, `linkedin`, `tiktok`, `pinterest`, `discord`, `twitch` |
| Reading and work | `github`, `stackoverflow`, `substack`, `nytimes`, `patreon` |
| Shopping | `amazon` (amazon.com), or the country's domain: `amazon.ca`, `amazon.co.uk`... |

**Your account is at stake.** Many sites, LinkedIn, Instagram and Facebook
among them, forbid automated reading in their terms and may limit or close an
account that does it. scrapr does not hide what it is, so they can tell. Do not
log in with an account you cannot afford to lose.

Quora, Medium and Glassdoor refuse the headless browser outright, so a login
would not help and they have no entry.

It opens a visible Chrome window on scrapr's own profile. You log in by hand,
two-factor codes and all, and close the window. The session stays in the
profile and later fetches use it headlessly.

scrapr never asks for, types, stores or logs a password or a code. The login
window is a plain Chrome with no remote-control connection, so scrapr cannot
see what you type in it.

`check-login` says whether the saved session is logged in: exit code 0 for
logged in, 5 for not logged in, 1 when it could not tell (the site did not
answer the question). `--json` prints the same as JSON.

Rules worth knowing:

- The saved profile is only used for sites you logged in to with
  `scrapr login`. Any other page is rendered in a throwaway profile, so a page
  scrapr was merely asked to read never runs in the browser that holds your
  sessions.
- The Reddit, YouTube and X adapters use the saved login by themselves when
  the site asks for one. The other sites named above are read with it from the
  start, because they show visitors a cut-down page without saying so.
  `viewed_as` in the result says whether the site took the login. If it did
  not, there is a `saved_login_unused:` warning. If the site refuses the
  logged-in browser, you get the visitor's page and a `saved_login_failed:`
  warning.
- For any other site, the default mode uses the login when the page turns out
  to be a login wall, and `--browser` uses it always. To have such a site read
  with your login from the start, add it to `login_first` under `[browser]` in
  the config.
- yt-dlp cannot read the browser profile, so when YouTube asks for a sign-in
  the session's cookies are written to a temporary file under scrapr's own
  folder for the length of one yt-dlp run and deleted afterwards.
- Without a session the result is `login_required`, with the command to run.
- `--profile NAME` keeps a second set of logins. Only one scrapr process can
  have a profile open at a time; a second one waits up to a minute.

A cookie file is the alternative to the login window:

```
scrapr fetch https://example.com/members --cookies C:\Users\you\cookies.txt
```

It can be a Netscape `cookies.txt` or a JSON export (a list of cookies, or an
object with a `cookies` list). Cookies go only to the sites they belong to and
are never printed or logged. Keep the file outside any repository. To always
load one, set `cookie_file` in `scrapr.toml`.

### Reddit

```
scrapr fetch "https://www.reddit.com/r/SUBREDDIT/comments/ID/title/" -f markdown
scrapr fetch "https://www.reddit.com/r/SUBREDDIT/top/?t=week" --limit 10
```

Thread, subreddit listing, user, search and wiki URLs on reddit.com,
old.reddit.com and redd.it go through the adapter. A thread comes back as the
post and its comments in reading order, each with depth, author, score, time
and permalink (`data.post`, `data.comments`). `--limit` caps the comments
(default 200, Reddit's maximum is 500) or the posts in a listing (default 25).

Reddit refuses logged-out requests from many networks (it does from the
machine scrapr was built on), so in practice run `scrapr login reddit` once.
scrapr still asks without an account first; when that is refused it sends the
saved session to old.reddit.com's JSON view over plain HTTP, and the result
says so in a `reddit_session:` warning. Leave `--browser` out for Reddit:
Reddit turns the headless browser away even when logged in. More under
"Known limits".

### YouTube

```
scrapr fetch "https://www.youtube.com/watch?v=jNQXAC9IVRw" -f text
scrapr fetch "https://youtu.be/jNQXAC9IVRw" --lang en --comments --limit 20
```

Title, channel, date, duration, counts, chapters and the transcript, through
yt-dlp. Written captions are preferred and speech recognition is the fallback;
`data.transcript.kind` says which. `--comments` adds the top comments.

### X

```
scrapr fetch https://x.com/jack/status/20
```

One post, with three possible sources. `data.source` says which one answered:

- `tweet_detail`: only with an x.com login. scrapr opens the post's page in
  Chrome and scrolls down, and reads the post and its replies from the answers
  x.com gives the page itself. scrapr sends no such requests of its own.
- `page`: the post's page on x.com, read in Chrome. The post with its counts
  and the replies that were on the page.
- `embed`: X's public embed service (`publish.x.com/oembed`), asked over plain
  HTTP without cookies. The post's text, author and date only.

**Replies.** Each one in `data.replies` has `id`, `parent_id` (the post it
answers), `author`, `created_at`, `text`, `likes` and `views`. What x.com did
not say is null. `--limit` says how many to go for (default 40); scrapr stops
earlier when no more arrive, or after 45 seconds. When there are more than it
got, there is an `x_replies_partial:` warning. X counts only replies to the
post itself, so `data.reply_stats` has those as `shown`, answers to other
replies as `nested`, and X's count as `total`. `data.replies_error` says why
replies are missing, and is null when nothing went wrong:

| `replies_error` | Meaning |
| --- | --- |
| `login_required` | No x.com login was used, so what is there is what visitors get. |
| `x_layout_changed` | The page loaded, but its data was missing or had a shape scrapr does not know. `replies` is null if the page showed none either. A reply whose text was not found has `text: null`. |
| `blocked` | x.com refused (HTTP 403 or 429). scrapr does not try again. |
| `page_unread` | The page was not read: `--static`, or another reason that a warning gives. |

What actually happens today (2026-12-22, logged out): x.com answers scrapr's
headless Chrome with HTTP 403 and no page. scrapr does not disguise its
browser, so the page is not read, and the answer comes from the embed service.
That result is `ok` and carries two warnings: `x_page_unread:` (why the page
was not read) and `x_embed_only:` (what is missing: counts, media, replies).
`replies_error` is then set as well: empty `replies` in such a result means
"not available", not "nobody replied".

| Command | What is asked | When x.com refuses the browser |
| --- | --- | --- |
| `scrapr fetch URL` | The page, then the embed service. | `ok` from the embed service, with the two warnings. |
| `scrapr fetch URL --browser` | The page only. | `blocked`, HTTP 403. |
| `scrapr fetch URL --static` | The embed service only. | `ok` from the embed service. |

The embed fallback is not in the PRD; it was added because the page route
fails. `[x] use_embed = false` in `scrapr.toml` turns it off, and the default
command then answers `blocked`.

About the visible window: on 2026-12-22 the same post was opened logged out
three times in headless Chrome and three times in a visible one. The headless
one was refused every time (HTTP 403), the visible one got the page every time
(see docs/SMOKE.md). scrapr never opens a visible window by itself, and
nothing in it tries to make the headless browser look like a visible one.
`--headed` (or `headless = false` under `[browser]`) is there for you to use;
whether to use it against a site that turns the headless browser away is your
call.

Not tested: X with a login (`scrapr login x`). Whether x.com lets the headless
browser in once it is logged in is not known. `scrapr check-login x` answers
"could not tell" when x.com refuses the browser, never "logged in".

The adapter is marked unstable for a reason: both page routes depend on X's
own data and markup, which change without notice. The reply reader was written
against one real answer x.com gave a visitor's page on 2026-12-22. The current logged-out layout was read
from the one real capture. The older `data-testid` layout, the wording of X's
error pages, and how the embed service answers for a protected post are from
memory and were not checked against the live site.

### Crawl

```
scrapr crawl https://quotes.toscrape.com/ --depth 1 --max-pages 20 -f csv
scrapr crawl https://example.com/docs/ --depth 2 --include "/docs/" -f jsonl -o docs.jsonl
```

Breadth first from the start page. It stays on the start page's host
(`--same-domain` adds subdomains, `--cross-domain` lifts the limit), honours
robots.txt, keeps to the per-site rate limit, and stops at `--max-pages`
(default 20) or `--max-time`. Formats: `json`, `jsonl`, `csv`, `markdown`,
`text`. Every page is a normal fetch result, so a login form or a refusal
along the way is reported as such.

### Swarm: many URLs in the background

```
scrapr swarm run --file urls.txt
scrapr swarm status
scrapr swarm results RUN -f jsonl -o pages.jsonl
```

`run` prints the run's id at once and the work goes on in a process of its
own, also after the terminal is closed. Each URL is fetched the way
`scrapr fetch` does it: from the cache if it is there, over plain HTTP, and in
a browser tab only when the page needs one.

| Command | What it does |
| --- | --- |
| `scrapr swarm run URL... [--file FILE]` | Starts a run (at most 10,000 URLs; duplicates are fetched once). `--file -` reads the list from stdin. `--wait` waits for the end. |
| `scrapr swarm status [RUN]` | How a run stands; without an id, the latest runs. |
| `scrapr swarm results RUN` | What was fetched so far, also while it runs. `--state ok`, `failed`, `paused` or `cancelled` narrows it down. |
| `scrapr swarm cancel RUN` | Stops the run. What was fetched is kept. |
| `scrapr swarm resume RUN` | Goes on with a run that was interrupted, cancelled or paused. Finished URLs are not fetched again. |

`--workers` (default 16, at most 64) is the number of plain HTTP fetches at
the same time, `--tabs` (default 2, at most 4) that of browser tabs, and
`--attempts` (default 2, at most 3) the tries for a URL that times out or whose
server fails. More workers help with many sites, not with one: the limit per
site stays one request per second, and all scrapr processes share it.

A site that answers 403 or 429, shows a bot check or wants a login is left
alone for the rest of the run. Its URLs become `paused`, the others go on, and
the run ends as `paused` with the reason in `paused_sites`. `resume` tries them
again. One exception: when x.com refuses its pages to a visitor, they are not
asked for again, but the other posts of the run still come from the embed
service. With an x.com login, a refusal pauses X like any other site.

A single item that is not open to everyone (a private video or subreddit, a post
for some accounts only) fails alone and pauses nothing.
When a link leads to another site (by way of doi.org, say), a refusal there pauses
that other site. If scrapr has a better way to that site (a login you saved, or
its own reader for Reddit, X or YouTube), only the links to it are paused. List
the site's own addresses to have the login used: it goes by the site a URL names.
Once a site has answered a visitor with 403 or a bot check, its other pages are
read with your saved login, and `resume` reads the refused one with it too (not
with `--static`). A page behind a login wall is read with it at once; the others
are still tried without it first, because they may be open to everyone. When a site
refuses the login itself, it is left alone.

With `--wait` the exit code is 0 when the run is done, 4 when sites paused it
and 1 otherwise. A URL that failed does not change it: look at `failed`.

Worth knowing:

- Pages read with your saved login use the profile for less than the time
  another scrapr waits for it, and the profile is handed over in between, so
  `scrapr mcp` is not locked out. At 0.1 requests a second or less, pages that
  redirect can run out of that time and fail with `timeout`: use `--tabs 1` or
  raise `lock_timeout_secs` under `[browser]`.
- `resume` uses the options the run was started with; the ones you give it win.
  A proxy address with a password is not kept: give `--proxy` again.
- A list you give is fetched as given: robots.txt is not consulted, as with
  `fetch`.
- scrapr 0.2.0 and older do not know the shared rate limit.
- If a run's process is killed, Windows closes its browsers with it. On Linux
  and macOS one can be left behind.

### MCP server

```
scrapr mcp
```

speaks MCP on stdin and stdout and offers nine tools: `fetch`, `crawl`,
`extract`, `transcript`, `reddit_thread`, and `swarm_start`, `swarm_status`,
`swarm_results` and `swarm_cancel` for background runs. `scrapr config hermes` prints the
entry for Hermes' config. Everything else is in
[docs/HERMES.md](docs/HERMES.md).

### HTTP API

```
scrapr serve
```

offers the same nine tools to anything that can send an HTTP request. It
listens on `127.0.0.1:8787` (`--port` changes that) until Ctrl+C. Only programs
on this PC can reach it, and every request needs the token that the first start
writes to `api-token` in scrapr's home folder (`%LOCALAPPDATA%\scrapr` on
Windows). In PowerShell:

```powershell
$token = Get-Content "$env:LOCALAPPDATA\scrapr\api-token"
Invoke-RestMethod http://127.0.0.1:8787/fetch -Method Post `
  -Headers @{ Authorization = "Bearer $token" } `
  -ContentType application/json -Body '{"url": "https://example.com"}'
```

| Request | Answer |
| --- | --- |
| `GET /tools` | The tools, each with its description and arguments (`inputSchema`). |
| `POST /<tool>`, for example `/fetch` or `/transcript` | What the MCP tool answers. The body is a JSON object with the tool's arguments. |

HTTP 200 means the call was carried out. Whether the page came back is in
`status`, as everywhere else. 400 is a call with arguments scrapr cannot use,
401 a missing or wrong token, 404 an unknown tool. To change the token, delete
the file and start `scrapr serve` again.

## What scrapr holds itself to

- **Honest identity.** Plain HTTP requests say
  `scrapr/<version> (personal research tool)`. The headless browser keeps
  Chrome's own `HeadlessChrome` User-Agent. `--user-agent` exists; the default
  is the honest one.
- **Polite pace.** One request per second per site by default, also inside a
  crawl or a swarm and in the browser, counted over all scrapr processes on
  the PC. A request that fails with HTTP 429, a server
  error or a timeout is retried at most twice, with growing pauses and the
  server's `Retry-After`. A swarm does not repeat a request after a 429; it
  tries the others again at the site's usual pace, after the `Retry-After` if
  the site itself sent one (at most 30 seconds).
- **No evasion.** No CAPTCHA solving, no fingerprint tricks, no paywall or
  login bypass. A bot check or a refusal is reported as `blocked`.
- **SSRF guard.** Localhost, private, link-local and other non-public
  addresses are refused, also when a public URL redirects to one or resolves
  to one. `--allow-private` turns the guard off; `allow_hosts` in the config
  exempts single hosts.
- **Secrets stay out.** Cookie values, passwords and codes are never printed
  or logged. Profiles, cookies, cache and config live outside the repository,
  and `.gitignore` covers the usual names in case one lands here.
- **Untrusted content.** What comes back from the web is data. The MCP server
  says so in its instructions, in every tool description and in every result.

## Known limits

### Reddit

- **Reddit refuses logged-out requests from this machine.** The public JSON
  view answers HTTP 403 ("blocked by network security") and old.reddit.com
  redirects to the login page. A Reddit fetch without a saved login therefore
  answers `login_required`.
- **With a saved login it works over plain HTTP.** Seen on 2026-12-20 with a
  thread, a subreddit listing and the MCP `reddit_thread` tool (output in
  docs/SMOKE.md): scrapr asks logged out first, is refused, then sends the
  session cookies to old.reddit.com's JSON view.
- **Reddit refuses the headless browser, logged in or not** (HTTP 403).
  `--browser` on a Reddit URL therefore answers `blocked`, and the fallback
  that reads the old.reddit.com page in the browser has never read a real
  page: it is tested on hand-written pages only. A visible window (`--headed`)
  was not tried against Reddit.
- **Search needs a login and has not been seen working.** Logged out, Reddit's
  search page answered with "Prove your humanity" on 2026-12-22, in a visible
  Chrome window too, which scrapr reports as `blocked`. The JSON view asks for a
  login. With one, search was not tried.
- **Not fetched live:** NSFW posts, private communities and age gates (the
  content that needs the login itself), user pages, search, wiki pages and
  share links. They are tested against a local stand-in for Reddit, with test
  data written by hand in the shape of Reddit's JSON and pages.
- The login window may show Reddit's "Prove your humanity" page first. That
  is for you to pass by hand. scrapr will not.
- "Load more comments" stubs are counted (`N more comments were not loaded`),
  not expanded. The number is the sum of Reddit's own counts, which on very
  large threads comes to more than the total Reddit reports for the thread;
  the warning then says so.
- How long a Reddit session lasts is not known. `scrapr check-login reddit`
  tells whether it still works.

### X

See "X" above: the page is refused to the headless browser, the default
answer is the embed service's (text, author, date), and logged-in X, which the
replies need, is untested.

### Everything else

- Some sites refuse a headless browser outright. scrapr reports `blocked` and
  stops there.
- On sites scrapr does not know by name, a saved login is not used for a page
  that shows visitors something without a login wall, unless you pass
  `--browser` or set `login_first` (see "Sites that need a login").
- **Logged in, only Reddit has been read for real.** The members page of every
  other named site was opened logged out on 2026-12-20 and correctly reported
  as needing a login. Whether each lets the headless browser in once you are
  logged in is not known; `scrapr check-login <site>` tells you.
- The cache does not know about logins. A page fetched before you logged in
  stays cached for up to an hour, and the cache is shared between profiles.
  Use `--refresh` after logging in.
- In the browser, the SSRF guard checks every HTTP request a page makes by
  name and DNS lookup before it leaves, but Chrome then connects on its own
  lookup, so a hostname that answers differently the second time is not
  caught there, and connections that are not HTTP requests (WebSocket, WebRTC)
  are not checked. Plain HTTP fetches check the address actually connected to.
- `crawl` honours robots.txt rules but not `Crawl-delay`; the per-site rate
  limit applies instead. A single `fetch` of a URL you asked for does not
  consult robots.txt.
- PDFs give their text page by page, without tables or layout. A scanned PDF
  holds no text and answers `error`, and so does a PDF over 10 MB. PDFs behind
  a login are not read.
- scrapr reads HTML, PDF, JSON, XML, feeds and plain text. Other binary
  files answer `error`. Responses over 10 MB are cut, with a `body_truncated`
  warning.
- YouTube needs yt-dlp, and YouTube changes often: keep yt-dlp current.
  Comments are top-level only, at most 1000. A video without captions answers
  `ok` with its metadata and a `no_captions` warning. Extra yt-dlp arguments
  go in `[youtube] extra_args`.
- Hermes itself was not started or configured during the build. docs/HERMES.md
  says which parts come from Hermes' public documentation.
- Windows is where scrapr is used. On Linux and macOS the test suite passes in
  CI, but no real site was read there.

## Development

```
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

The browser tests start a real headless Chrome, and skip themselves when
none is found. No test contacts a real site: Reddit, X, the login-walled site
and yt-dlp are all played by local stand-ins. One test opens a visible window
and only runs on request:
`cargo test -p scrapr-cli --test cli_browser -- --ignored`.

| Crate | What |
| --- | --- |
| `crates/scrapr-core` | The library: fetching, extraction, adapters, cache, logins, crawl. |
| `crates/scrapr-cli` | The `scrapr` executable: command line, MCP server and HTTP API. |

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or
[MIT](LICENSE-MIT), at your option.
