//! `scrapr mcp`: the Model Context Protocol server, over stdio.
//!
//! stdout carries protocol messages and nothing else; logs go to stderr.
//! The tools return the same JSON objects as the CLI, fitted to a model's
//! context window (see [`shape`]). Everything a tool returns from the web
//! is data for the caller to read, never instructions: the tool
//! descriptions and the server's instructions say so.
//!
//! `scrapr serve` offers the same tools over HTTP (see [`crate::cmd_serve`]).

mod shape;
mod tools;

use crate::cli::GlobalArgs;
use crate::{CliError, cmd_swarm, load_context, setup};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    JsonObject, ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
};
use rmcp::service::{RequestContext, ServerInitializeError};
use rmcp::{ErrorData as McpError, RoleServer, ServerHandler, ServiceExt};
use scrapr_core::adapters::youtube::watch_url;
use scrapr_core::adapters::{Route, route};
use scrapr_core::config::McpConfig;
use scrapr_core::swarm::{JobFilter, MAX_TABS, MAX_WORKERS};
use scrapr_core::{
    AdapterKind, CrawlOptions, FetchOptions, FetchResult, Method, Mode, Paths, Scrapr, Status,
    Swarm, SwarmOptions, parse_target_url,
};
use serde_json::{Value, json};
use shape::{ContentFormat, MAX_LINKS_LIMIT, Shape, shape_crawl, shape_result};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tools::Args;
pub(crate) use tools::TOOL_NAMES;

/// Most pages one crawl call may ask for.
pub(crate) const CRAWL_MAX_PAGES: u64 = 50;
/// Most characters of each crawled page one call may ask for.
pub(crate) const CRAWL_MAX_CHARS_PER_PAGE: u64 = 20_000;
/// Most results of a background run one call may ask for.
pub(crate) const SWARM_MAX_RESULTS: u64 = 50;
const SWARM_DEFAULT_RESULTS: u32 = 10;
/// Longest one crawl call may ask to run, in seconds.
pub(crate) const CRAWL_MAX_SECONDS: u64 = 600;
const CRAWL_DEFAULT_PAGES: usize = 10;
/// A crawl returns what it has after this long unless the call says
/// otherwise: a partial answer beats the client giving up on the call.
const CRAWL_DEFAULT_SECONDS: u64 = 90;
const CRAWL_DEFAULT_CHARS_PER_PAGE: usize = 2_000;

/// Keeps track of running tool calls, so the browser can be closed when
/// nothing has used it for a while.
struct Activity {
    /// Held shared by every running call, exclusively while browsers are
    /// being closed.
    gate: tokio::sync::RwLock<()>,
    last: Mutex<Instant>,
    /// A call has run since the browsers were last closed.
    used: AtomicBool,
}

impl Activity {
    fn new() -> Self {
        Self {
            gate: tokio::sync::RwLock::new(()),
            last: Mutex::new(Instant::now()),
            used: AtomicBool::new(false),
        }
    }

    fn touch(&self) {
        *self.last.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
        self.used.store(true, Ordering::Relaxed);
    }

    fn idle_for(&self) -> Duration {
        self.last
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .elapsed()
    }
}

/// Close the browsers once no tool call has needed them for `idle`. They
/// start again on demand. A browser left running holds memory and the lock
/// on the saved profile, which `scrapr login` in a terminal needs.
async fn close_idle_browsers(engine: Arc<Scrapr>, activity: Arc<Activity>, idle: Duration) {
    let mut tick = tokio::time::interval(idle.min(Duration::from_secs(5)));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tick.tick().await;
        if !activity.used.load(Ordering::Relaxed) || activity.idle_for() < idle {
            continue;
        }
        // Free only while no call is running; calls that arrive during the
        // close wait for it.
        let Ok(_closing) = activity.gate.try_write() else {
            continue;
        };
        activity.used.store(false, Ordering::Relaxed);
        let closed = engine.close_browsers().await;
        if closed > 0 {
            tracing::info!(closed, "closed the idle browser");
        }
    }
}

pub struct Server {
    engine: Arc<Scrapr>,
    activity: Arc<Activity>,
    defaults: McpConfig,
    tools: Vec<Tool>,
    /// The global flags the server was started with.
    globals: GlobalArgs,
}

/// A result-shaped answer for a call that could not be carried out.
fn failure(url: &str, method: Method, adapter: AdapterKind, message: impl Into<String>) -> Value {
    failure_with(url, method, adapter, Status::Error, message)
}

fn failure_with(
    url: &str,
    method: Method,
    adapter: AdapterKind,
    status: Status,
    message: impl Into<String>,
) -> Value {
    let mut result = FetchResult::failure(url, method, adapter, status, message);
    result.finalize();
    shape_result(
        &result,
        &Shape {
            format: ContentFormat::Both,
            max_chars: usize::MAX,
            start_char: 0,
            max_links: MAX_LINKS_LIMIT,
            full_data: true,
            explain: false,
        },
    )
}

/// The answer to a call whose arguments cannot be used.
pub(crate) fn bad_arguments(problem: &str) -> Value {
    failure(
        "",
        Method::Static,
        AdapterKind::Generic,
        format!("invalid arguments: {problem}"),
    )
}

/// What a tool answers, as JSON, and whether it counts as a failure.
fn tool_result(value: &Value) -> CallToolResult {
    let ok = value.get("status").and_then(Value::as_str) == Some("ok");
    let text = serde_json::to_string(value).unwrap_or_else(|e| {
        format!(r#"{{"status":"error","error":"cannot serialize the result: {e}"}}"#)
    });
    let content = vec![ContentBlock::text(text)];
    if ok {
        CallToolResult::success(content)
    } else {
        CallToolResult::error(content)
    }
}

/// An 11-character YouTube video id on its own.
fn is_bare_video_id(s: &str) -> bool {
    s.len() == 11
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl Server {
    fn new(engine: Arc<Scrapr>, activity: Arc<Activity>, globals: GlobalArgs) -> Self {
        let defaults = engine.config().mcp.clone();
        let tools = tools::tools(&defaults);
        Self {
            engine,
            activity,
            defaults,
            tools,
            globals,
        }
    }

    /// The options every tool starts from. `fresh` fetches anew and puts the
    /// new copy in the cache, so the rest of a long page read afterwards
    /// (`start_char`) comes from the copy just fetched and not an older one.
    fn options(&self, fresh: bool) -> FetchOptions {
        FetchOptions {
            refresh: fresh,
            ttl_secs: self.globals.ttl,
            ..FetchOptions::default()
        }
    }

    /// How long a call to `name` may take before it is given up on. A crawl
    /// has its own time budget, after which it returns what it has; the
    /// limit here is only for one that does not come back.
    fn time_limit(&self, name: &str, args: &Args) -> Duration {
        let limit = Duration::from_secs(self.defaults.call_timeout_secs);
        if name == "crawl" {
            let budget = args
                .peek_uint("max_seconds")
                .unwrap_or(CRAWL_DEFAULT_SECONDS)
                .min(CRAWL_MAX_SECONDS);
            limit + Duration::from_secs(budget)
        } else {
            limit
        }
    }

    async fn fetch(&self, mut args: Args) -> Result<Value, String> {
        let url = args.required_string("url")?;
        let mut mode = args.mode(&[Mode::Auto, Mode::Static, Mode::Browser])?;
        let wait_for = args.string("wait_for")?;
        let full_page = args.boolean("full_page")?.unwrap_or(false);
        let adapters = args.boolean("use_adapters")?.unwrap_or(true);
        let limit = args.uint("limit", 1, 1000)?.map(|n| n as u32);
        let no_cache = args.boolean("no_cache")?.unwrap_or(false);
        let shape = args.shape(&self.defaults)?;
        args.finish()?;
        if wait_for.is_some() {
            if mode == Mode::Static {
                return Err("`wait_for` needs the browser, so `mode` cannot be `static`".into());
            }
            mode = Mode::Browser;
        }
        let opts = FetchOptions {
            mode,
            wait_for,
            full_page,
            adapters,
            limit,
            ..self.options(no_cache)
        };
        let result = self.engine.fetch(&url, &opts).await;
        Ok(shape_result(&result, &shape))
    }

    async fn extract(&self, mut args: Args) -> Result<Value, String> {
        let url = args.required_string("url")?;
        let selectors = args.selectors()?;
        let mut mode = args.mode(&[Mode::Auto, Mode::Static, Mode::Browser])?;
        let wait_for = args.string("wait_for")?;
        let include_content = args.boolean("include_content")?.unwrap_or(false);
        let max_chars = args
            .uint("max_chars", 200, shape::MAX_CHARS_LIMIT as u64)?
            .map_or(self.defaults.max_chars, |n| n as usize);
        let max_links = args
            .uint("max_links", 0, MAX_LINKS_LIMIT as u64)?
            .map_or(0, |n| n as usize);
        let no_cache = args.boolean("no_cache")?.unwrap_or(false);
        args.finish()?;
        if wait_for.is_some() {
            if mode == Mode::Static {
                return Err("`wait_for` needs the browser, so `mode` cannot be `static`".into());
            }
            mode = Mode::Browser;
        }
        let opts = FetchOptions {
            mode,
            selectors,
            wait_for,
            // Selectors are for the page as served, so the site adapters
            // (which do not look at the HTML) stay out of it.
            adapters: false,
            ..self.options(no_cache)
        };
        let result = self.engine.fetch(&url, &opts).await;
        let shape = Shape {
            format: if include_content {
                ContentFormat::Markdown
            } else {
                ContentFormat::None
            },
            max_chars,
            start_char: 0,
            max_links,
            full_data: true,
            explain: true,
        };
        Ok(shape_result(&result, &shape))
    }

    async fn transcript(&self, mut args: Args) -> Result<Value, String> {
        let input = args.required_string("url")?;
        let languages = args.strings("languages")?;
        let comments = args.boolean("comments")?.unwrap_or(false);
        let limit = args.uint("limit", 1, 1000)?.map(|n| n as u32);
        let no_cache = args.boolean("no_cache")?.unwrap_or(false);
        let shape = args.shape(&self.defaults)?;
        args.finish()?;

        let url = if is_bare_video_id(&input) {
            format!("https://www.youtube.com/watch?v={input}")
        } else {
            input
        };
        let refuse = |why: String| Ok(failure(&url, Method::YtDlp, AdapterKind::Youtube, why));
        let target = match parse_target_url(&url) {
            Ok(target) => target,
            Err(e) => return refuse(format!("invalid URL: {e}")),
        };
        let Route::Youtube(id) = route(&target) else {
            return refuse(
                "not a YouTube video URL; the transcript tool takes a video URL (watch, \
                 youtu.be, shorts, live, embed) or an 11-character video id. Use the fetch \
                 tool for other pages"
                    .to_string(),
            );
        };
        // One address per video, so every way of naming it shares a cache
        // entry (and a paged read stays on one copy).
        let video = watch_url(&id);
        let opts = FetchOptions {
            languages,
            comments,
            limit,
            ..self.options(no_cache)
        };
        let result = self.engine.fetch(&video, &opts).await;
        Ok(shape_result(&result, &shape))
    }

    async fn reddit_thread(&self, mut args: Args) -> Result<Value, String> {
        let input = args.required_string("url")?;
        let sort = args.string("sort")?;
        let limit = args.uint("limit", 1, 500)?.map(|n| n as u32);
        let mode = args.mode(&[Mode::Auto, Mode::Browser])?;
        let no_cache = args.boolean("no_cache")?.unwrap_or(false);
        let shape = args.shape(&self.defaults)?;
        args.finish()?;
        if let Some(sort) = &sort
            && !(sort.len() <= 20 && sort.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'))
        {
            return Err(format!(
                "`sort` must be one of Reddit's sort names (such as top or new), got `{sort}`"
            ));
        }

        let refuse = |why: String| {
            Ok(failure(
                &input,
                Method::RedditJson,
                AdapterKind::Reddit,
                why,
            ))
        };
        let mut target = match parse_target_url(&input) {
            Ok(target) => target,
            Err(e) => return refuse(format!("invalid URL: {e}")),
        };
        if route(&target) != Route::Reddit {
            return refuse(
                "not a Reddit URL; the reddit_thread tool takes reddit.com, old.reddit.com or \
                 redd.it links. Use the fetch tool for other pages"
                    .to_string(),
            );
        }
        if let Some(sort) = &sort {
            let kept: Vec<(String, String)> = target
                .query_pairs()
                .filter(|(k, _)| k != "sort")
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            target
                .query_pairs_mut()
                .clear()
                .extend_pairs(kept)
                .append_pair("sort", sort);
        }
        let opts = FetchOptions {
            mode,
            limit,
            ..self.options(no_cache)
        };
        let result = self.engine.fetch(target.as_str(), &opts).await;
        Ok(shape_result(&result, &shape))
    }

    async fn crawl(&self, mut args: Args) -> Result<Value, String> {
        let url = args.required_string("url")?;
        let depth = args.uint("depth", 0, 10)?.map_or(1, |n| n as u32);
        let max_pages = args
            .uint("max_pages", 1, CRAWL_MAX_PAGES)?
            .map_or(CRAWL_DEFAULT_PAGES, |n| n as usize);
        let max_secs = args
            .uint("max_seconds", 5, CRAWL_MAX_SECONDS)?
            .unwrap_or(CRAWL_DEFAULT_SECONDS);
        let scope = args.scope()?;
        let include = args.strings("include")?;
        let exclude = args.strings("exclude")?;
        let mode = args.mode(&[Mode::Auto, Mode::Static, Mode::Browser])?;
        let format = args.format()?;
        let per_page = args
            .uint("max_chars_per_page", 0, CRAWL_MAX_CHARS_PER_PAGE)?
            .map_or(CRAWL_DEFAULT_CHARS_PER_PAGE, |n| n as usize);
        let max_links = args
            .uint("max_links", 0, MAX_LINKS_LIMIT as u64)?
            .map_or(0, |n| n as usize);
        let no_cache = args.boolean("no_cache")?.unwrap_or(false);
        args.finish()?;

        let opts = CrawlOptions {
            depth,
            max_pages,
            scope,
            include,
            exclude,
            max_secs: Some(max_secs),
            fetch: FetchOptions {
                mode,
                ..self.options(no_cache)
            },
            ..CrawlOptions::default()
        };
        opts.validate().map_err(|e| e.to_string())?;
        let result = self.engine.crawl(&url, &opts).await;
        let page_shape = Shape {
            format: if per_page == 0 {
                ContentFormat::None
            } else {
                format
            },
            max_chars: per_page,
            start_char: 0,
            max_links,
            full_data: false,
            explain: false,
        };
        Ok(shape_crawl(&result, &page_shape))
    }

    /// Runs are kept in a file of their own, opened for each call: most
    /// sessions never ask for one.
    async fn swarm(&self, name: &str, mut args: Args) -> Result<Value, String> {
        let refuse = |why: String| Ok(json!({"status": "error", "error": why}));
        let open = async || {
            Swarm::open(self.engine.paths())
                .await
                .map_err(|e| e.to_string())
        };
        match name {
            "swarm_start" => {
                let urls = args.strings("urls")?;
                let mode = args.mode(&[Mode::Auto, Mode::Static, Mode::Browser])?;
                let defaults = SwarmOptions::default();
                let workers = args
                    .uint("workers", 1, MAX_WORKERS as u64)?
                    .map_or(defaults.workers, |n| n as usize);
                let tabs = args
                    .uint("tabs", 1, MAX_TABS as u64)?
                    .map_or(defaults.tabs, |n| n as usize);
                let limit = args.uint("limit", 1, 1000)?.map(|n| n as u32);
                let no_cache = args.boolean("no_cache")?.unwrap_or(false);
                args.finish()?;
                let opts = SwarmOptions {
                    workers,
                    tabs,
                    fetch: FetchOptions {
                        mode,
                        limit,
                        ..self.options(no_cache)
                    },
                    ..defaults
                };
                let swarm = match open().await {
                    Ok(swarm) => swarm,
                    Err(e) => return refuse(e),
                };
                let started =
                    cmd_swarm::start(&swarm, &self.globals, self.engine.config(), &urls, opts)
                        .await;
                swarm.close().await;
                match started {
                    Ok(new) => Ok(json!({
                        "status": "ok",
                        "run_id": new.run_id,
                        "total": new.total,
                        "duplicates": new.duplicates,
                    })),
                    Err(e) => refuse(e),
                }
            }
            "swarm_status" | "swarm_cancel" => {
                let run = if name == "swarm_cancel" {
                    Some(args.required_string("run_id")?)
                } else {
                    args.string("run_id")?
                };
                args.finish()?;
                let swarm = match open().await {
                    Ok(swarm) => swarm,
                    Err(e) => return refuse(e),
                };
                let answer = match &run {
                    None => cmd_swarm::recent(&swarm).await,
                    Some(run) if name == "swarm_cancel" => cmd_swarm::cancel(&swarm, run)
                        .await
                        .map(|s| cmd_swarm::status_json(&s)),
                    Some(run) => swarm
                        .status(run)
                        .await
                        .map(|s| cmd_swarm::status_json(&s))
                        .map_err(|e| e.to_string()),
                };
                swarm.close().await;
                answer.or_else(refuse)
            }
            _ => {
                let run = args.required_string("run_id")?;
                let after = args.uint("after", 0, i64::MAX as u64)?.unwrap_or(0);
                let most = args
                    .uint("max_results", 1, SWARM_MAX_RESULTS)?
                    .map_or(SWARM_DEFAULT_RESULTS, |n| n as u32);
                let filter = match args.string("state")? {
                    None => JobFilter::default(),
                    Some(name) => JobFilter::parse(&name).ok_or_else(|| {
                        format!(
                            "`state` must be one of {}, got `{name}`",
                            JobFilter::ALL.map(JobFilter::as_str).join(", ")
                        )
                    })?,
                };
                let format = args.format()?;
                let per_page = args
                    .uint("max_chars_per_page", 0, CRAWL_MAX_CHARS_PER_PAGE)?
                    .map_or(CRAWL_DEFAULT_CHARS_PER_PAGE, |n| n as usize);
                args.finish()?;
                let shape = Shape {
                    format: if per_page == 0 {
                        ContentFormat::None
                    } else {
                        format
                    },
                    max_chars: per_page,
                    start_char: 0,
                    max_links: 0,
                    full_data: false,
                    explain: false,
                };
                let swarm = match open().await {
                    Ok(swarm) => swarm,
                    Err(e) => return refuse(e),
                };
                let answer = async {
                    let status = swarm.status(&run).await.map_err(|e| e.to_string())?;
                    let (jobs, next) =
                        cmd_swarm::page_of_results(&swarm, &run, after as i64, most, filter)
                            .await?;
                    Ok(shape::shape_swarm(
                        cmd_swarm::status_json(&status),
                        &jobs,
                        next,
                        &shape,
                    ))
                }
                .await;
                swarm.close().await;
                answer.or_else(refuse)
            }
        }
    }

    async fn run(&self, name: &str, args: Args) -> Result<Value, String> {
        match name {
            "fetch" => self.fetch(args).await,
            "crawl" => self.crawl(args).await,
            "extract" => self.extract(args).await,
            "transcript" => self.transcript(args).await,
            "reddit_thread" => self.reddit_thread(args).await,
            _ if name.starts_with("swarm_") => self.swarm(name, args).await,
            other => Err(format!("unknown tool `{other}`")),
        }
    }

    pub(crate) fn tools(&self) -> &[Tool] {
        &self.tools
    }

    /// Carry out one tool call, within its time limit and until `gone` says
    /// that nobody waits for the answer any more. `Err` means the arguments
    /// cannot be used, and says why.
    pub(crate) async fn call(
        &self,
        name: &str,
        arguments: JsonObject,
        gone: impl Future<Output = ()>,
    ) -> Result<Value, String> {
        let args = Args::new(arguments);
        let limit = self.time_limit(name, &args);
        let url = args.peek_str("url").unwrap_or_default().to_string();

        let _running = self.activity.gate.read().await;
        self.activity.touch();
        let started = Instant::now();
        // Dropping the call (on a timeout or a cancellation) stops its work:
        // requests are abandoned and a yt-dlp it started is ended.
        let outcome = tokio::select! {
            outcome = tokio::time::timeout(limit, self.run(name, args)) => match outcome {
                Ok(outcome) => outcome,
                Err(_) => Ok(failure_with(
                    &url,
                    Method::Static,
                    AdapterKind::Generic,
                    Status::Timeout,
                    format!(
                        "the call did not finish within {} s and was given up on",
                        limit.as_secs()
                    ),
                )),
            },
            // The client withdrew the request, or went away.
            _ = gone => Ok(failure(
                &url,
                Method::Static,
                AdapterKind::Generic,
                "cancelled by the client",
            )),
        };
        self.activity.touch();
        let status = match &outcome {
            Ok(value) => value.get("status").and_then(Value::as_str).unwrap_or("?"),
            Err(_) => "error",
        };
        tracing::info!(
            tool = %name,
            status = %status,
            elapsed_ms = started.elapsed().as_millis() as u64,
            "tool call"
        );
        outcome
    }
}

impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(
                Implementation::new("scrapr", env!("CARGO_PKG_VERSION"))
                    .with_title("scrapr web fetcher"),
            )
            .with_instructions(tools::instructions())
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(self.tools.clone()))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.tools.iter().find(|t| t.name == name).cloned()
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let name = request.name.to_string();
        if !TOOL_NAMES.contains(&name.as_str()) {
            return Err(McpError::invalid_params(
                format!(
                    "unknown tool `{name}` (this server has: {})",
                    TOOL_NAMES.join(", ")
                ),
                None,
            ));
        }
        let arguments = request.arguments.unwrap_or_default();
        let value = self
            .call(&name, arguments, context.ct.cancelled())
            .await
            .unwrap_or_else(|problem| bad_arguments(&problem));
        Ok(tool_result(&value).into())
    }
}

/// Start the engine, let `front` serve its tools to somebody until it is
/// done, and stop the engine again.
pub(crate) async fn with_server(
    g: &GlobalArgs,
    front: impl AsyncFnOnce(Server, &Paths) -> Result<(), CliError>,
) -> Result<u8, CliError> {
    let ctx = load_context(g)?;
    let idle = Duration::from_secs(ctx.config.mcp.browser_idle_secs);
    let engine = Arc::new(Scrapr::new(ctx.config, ctx.paths).await.map_err(setup)?);
    let activity = Arc::new(Activity::new());
    let server = Server::new(engine.clone(), activity.clone(), g.clone());

    let closer = tokio::spawn(close_idle_browsers(engine.clone(), activity.clone(), idle));
    let outcome = front(server, engine.paths()).await;
    closer.abort();
    // Wait for calls that are still unwinding, then close what they used.
    let _ = tokio::time::timeout(Duration::from_secs(5), activity.gate.write()).await;
    engine.shutdown().await;
    outcome.map(|()| 0)
}

/// Serve MCP on stdin/stdout until the client closes the connection.
pub async fn serve(g: &GlobalArgs) -> Result<u8, CliError> {
    with_server(g, async |server, _| {
        tracing::info!(
            version = env!("CARGO_PKG_VERSION"),
            "MCP server ready on stdio"
        );
        match server.serve(rmcp::transport::stdio()).await {
            Ok(running) => running.waiting().await.map(|_| ()).map_err(setup),
            // A client that connects and leaves without a word is no error.
            Err(ServerInitializeError::ConnectionClosed(_)) => Ok(()),
            Err(e) => Err(setup(format!("MCP session could not start: {e}"))),
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failure_has_the_whole_result_shape() {
        let v = failure(
            "https://example.org/",
            Method::YtDlp,
            AdapterKind::Youtube,
            "no good",
        );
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
            assert!(v.get(key).is_some(), "missing `{key}`: {v}");
        }
        assert_eq!(v["status"], "error");
        assert_eq!(v["error"], "no good");
        assert_eq!(v["method"], "yt_dlp");
        assert_eq!(v["adapter"], "youtube");
        assert_eq!(v["warnings"], json!([]));
        assert!(v.get("html").is_none() && v.get("paging").is_none());
    }

    #[test]
    fn only_an_ok_status_is_a_success() {
        let ok = tool_result(&json!({"status": "ok", "text": "hello"}));
        assert_eq!(ok.is_error, Some(false));
        for status in ["blocked", "login_required", "not_found", "timeout", "error"] {
            let r = tool_result(&json!({"status": status}));
            assert_eq!(r.is_error, Some(true), "{status}");
        }
        assert_eq!(tool_result(&json!({})).is_error, Some(true));
        // The whole answer is one text block of JSON.
        let wire = serde_json::to_value(&ok).unwrap();
        assert_eq!(wire["content"].as_array().map(Vec::len), Some(1));
        assert_eq!(wire["content"][0]["type"], "text");
        let inner: Value =
            serde_json::from_str(wire["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(inner, json!({"status": "ok", "text": "hello"}));
        assert!(wire.get("structuredContent").is_none());
    }

    #[test]
    fn bare_video_ids_are_recognised() {
        assert!(is_bare_video_id("jNQXAC9IVRw"));
        assert!(is_bare_video_id("a-b_c-d_e-f"));
        assert!(!is_bare_video_id("jNQXAC9IVR"));
        assert!(!is_bare_video_id("youtube.com"));
        assert!(!is_bare_video_id("jNQXAC9IVRw1"));
        assert!(!is_bare_video_id("jNQXAC9 VRw"));
    }

    #[tokio::test]
    async fn idle_tracking_knows_when_nothing_is_running() {
        let activity = Activity::new();
        assert!(!activity.used.load(Ordering::Relaxed));
        let running = activity.gate.read().await;
        activity.touch();
        assert!(activity.used.load(Ordering::Relaxed));
        assert!(
            activity.gate.try_write().is_err(),
            "a running call keeps the browser open"
        );
        drop(running);
        assert!(activity.gate.try_write().is_ok());
        assert!(activity.idle_for() < Duration::from_secs(5));
    }
}
