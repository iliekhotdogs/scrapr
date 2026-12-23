//! `scrapr`: command line front end for scrapr-core.
//!
//! Results go to stdout, everything else (logs, warnings, errors) to
//! stderr. Exit codes are stable:
//! 0 ok, 1 error, 2 usage, 3 not_found, 4 blocked, 5 login_required,
//! 6 timeout.

mod cli;
mod cmd_config;
mod cmd_crawl;
mod cmd_login;
mod cmd_serve;
mod cmd_swarm;
mod mcp;
mod output;

use clap::Parser;
use cli::{Cli, Command, FetchArgs, Format, GlobalArgs, PageArgs};
use scrapr_core::{Config, FetchOptions, Mode, Paths, Scrapr, SelectorSpec};
use std::io::IsTerminal;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

const EXIT_ERROR: u8 = 1;
const EXIT_USAGE: u8 = 2;

/// A problem that stops a command before it produces a result.
#[derive(Debug)]
pub(crate) enum CliError {
    /// The command line asked for something that does not exist.
    Usage(String),
    /// scrapr could not be set up (config, cookie file, output file, ...).
    Setup(String),
}

pub(crate) fn setup(e: impl std::fmt::Display) -> CliError {
    CliError::Setup(e.to_string())
}

/// Paths and the effective configuration for one invocation.
pub(crate) struct Context {
    pub paths: Paths,
    pub config: Config,
    /// The config file that was loaded, if any.
    pub source: Option<PathBuf>,
}

fn init_logging(verbose: u8, quiet: bool) {
    let level = if quiet {
        "error"
    } else {
        match verbose {
            0 => "warn",
            1 => "info",
            2 => "debug",
            _ => "trace",
        }
    };
    // Dependencies stay quiet until -vvv. The browser driver warns about
    // every DevTools message newer than it knows, which is only noise.
    let directives = if verbose >= 3 {
        "trace".to_string()
    } else {
        let driver = if verbose >= 2 { "warn" } else { "error" };
        format!("warn,chromiumoxide={driver},scrapr={level},scrapr_core={level}")
    };
    let filter = tracing_subscriber::EnvFilter::try_new(&directives)
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
    // stderr only: stdout carries results (and the MCP protocol).
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        // Colour only for a person at a terminal, not for a log file or a
        // program reading the stream.
        .with_ansi(std::io::stderr().is_terminal())
        .with_target(false)
        .try_init();
}

pub(crate) fn load_context(g: &GlobalArgs) -> Result<Context, CliError> {
    let paths = Paths::discover();
    let loaded = Config::load(g.config.as_deref(), &paths).map_err(setup)?;
    let mut config = loaded.config;
    if g.allow_private {
        config.allow_private = true;
    }
    if g.no_cache {
        config.cache.enabled = false;
    }
    if let Some(p) = &g.cookies {
        config.cookie_file = Some(p.clone());
    }
    if let Some(name) = &g.profile {
        config.browser.profile = name.clone();
    }
    if g.headed {
        config.browser.headless = false;
    }
    if let Some(ua) = &g.user_agent {
        config.user_agent = ua.clone();
        config.browser.user_agent = Some(ua.clone());
        config.reddit.user_agent = Some(ua.clone());
    }
    if let Some(t) = g.timeout {
        config.timeout_secs = t;
    }
    if let Some(p) = &g.proxy {
        config.proxy = Some(p.clone());
    }
    if let Some(r) = g.rate {
        config.rate_limit.default_rps = r;
    }
    config.validate().map_err(setup)?;
    Ok(Context {
        paths,
        config,
        source: loaded.source,
    })
}

pub(crate) fn build_selectors(
    config: &Config,
    args: &PageArgs,
) -> Result<Vec<SelectorSpec>, CliError> {
    let mut out = Vec::new();
    for css in &args.select {
        out.push(SelectorSpec {
            name: css.clone(),
            css: css.clone(),
            attr: args.attr.clone(),
            html: args.outer_html,
        });
    }
    for name in &args.named_selectors {
        let Some(sel) = config.selectors.get(name) else {
            let known: Vec<&str> = config.selectors.keys().map(String::as_str).collect();
            return Err(CliError::Usage(format!(
                "no selector named `{name}` in the config file (known: {})",
                if known.is_empty() {
                    "none".to_string()
                } else {
                    known.join(", ")
                }
            )));
        };
        out.push(SelectorSpec {
            name: name.clone(),
            css: sel.css.clone(),
            attr: sel.attr.clone(),
            html: sel.html,
        });
    }
    for s in &out {
        s.validate().map_err(|e| CliError::Usage(e.to_string()))?;
    }
    Ok(out)
}

/// The fetch options the command line asks for.
pub(crate) fn fetch_options(
    g: &GlobalArgs,
    page: &PageArgs,
    selectors: Vec<SelectorSpec>,
    include_html: bool,
) -> FetchOptions {
    FetchOptions {
        mode: if page.static_only {
            Mode::Static
        } else if page.browser || page.wait_for.is_some() {
            Mode::Browser
        } else {
            Mode::Auto
        },
        selectors,
        full_page: page.full_page,
        include_html,
        use_cache: !g.no_cache,
        refresh: page.refresh,
        ttl_secs: g.ttl,
        wait_for: page.wait_for.clone(),
        adapters: !page.no_adapter,
        limit: page.limit,
        languages: page.languages.clone(),
        comments: page.comments,
    }
}

async fn cmd_fetch(g: &GlobalArgs, args: FetchArgs) -> Result<u8, CliError> {
    let ctx = load_context(g)?;
    let selectors = build_selectors(&ctx.config, &args.page)?;
    let opts = fetch_options(
        g,
        &args.page,
        selectors,
        args.include_html || args.format == Format::Html,
    );
    let engine = Scrapr::new(ctx.config, ctx.paths).await.map_err(setup)?;
    let result = engine.fetch(&args.url, &opts).await;
    engine.shutdown().await;

    let rendered = output::render_fetch(&result, args.format, args.compact).map_err(setup)?;
    if let Some(text) = &rendered {
        output::emit(text, args.output.as_deref()).map_err(setup)?;
    }
    if args.format != Format::Json && !g.quiet {
        // The content-only formats have no place for these, so they go to
        // stderr. In JSON they are part of the result.
        if !result.is_ok() {
            eprintln!(
                "scrapr: {}: {}",
                result.status.as_str(),
                result.error.as_deref().unwrap_or("no details")
            );
        }
        for w in &result.warnings {
            eprintln!("scrapr: warning: {w}");
        }
    }
    Ok(result.status.exit_code() as u8)
}

async fn dispatch(cli: Cli) -> Result<u8, CliError> {
    match cli.command {
        Command::Fetch(args) => cmd_fetch(&cli.global, args).await,
        Command::Crawl(args) => cmd_crawl::run(&cli.global, args).await,
        Command::Swarm { action } => cmd_swarm::dispatch(&cli.global, action).await,
        Command::Login(args) => cmd_login::login(&cli.global, args).await,
        Command::CheckLogin(args) => cmd_login::check(&cli.global, args).await,
        Command::Mcp => mcp::serve(&cli.global).await,
        Command::Serve(args) => cmd_serve::run(&cli.global, args).await,
        Command::Config { action } => {
            let ctx = load_context(&cli.global)?;
            cmd_config::run(&ctx, &action)
        }
    }
}

fn main() -> ExitCode {
    // A program that starts scrapr (an MCP client, say) may pass on only a
    // few environment variables. Put back the ones Windows networking and
    // yt-dlp cannot do without.
    for (name, value) in scrapr_core::sysenv::missing() {
        // SAFETY: this is the first thing the process does; no other thread
        // exists yet, so nothing can read the environment while it changes.
        unsafe { std::env::set_var(name, value) };
    }
    let cli = Cli::parse();
    init_logging(cli.global.verbose, cli.global.quiet);
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("scrapr: error: cannot start the async runtime: {e}");
            return ExitCode::from(EXIT_ERROR);
        }
    };
    let code = match runtime.block_on(dispatch(cli)) {
        Ok(code) => code,
        Err(CliError::Usage(m)) => {
            eprintln!("scrapr: {m}");
            EXIT_USAGE
        }
        Err(CliError::Setup(m)) => {
            eprintln!("scrapr: error: {m}");
            EXIT_ERROR
        }
    };
    // Do not let a stuck background task keep the process alive.
    runtime.shutdown_timeout(Duration::from_secs(2));
    ExitCode::from(code)
}
