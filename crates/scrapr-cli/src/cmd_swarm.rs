//! `scrapr swarm ...`: many URLs at once, in a process of its own.
//!
//! `run` and `resume` start that process (this program again, as
//! `scrapr swarm work <run>`), print the run's id and return. The process
//! goes on when the terminal or the program that asked for it goes away.

use crate::cli::{Cli, GlobalArgs, SwarmCommand, SwarmFormat, SwarmResultsArgs, SwarmRunArgs};
use crate::output::{self, LineSink};
use crate::{CliError, build_selectors, fetch_options, load_context, setup};
use clap::Parser;
use scrapr_core::swarm::{JobFilter, NewRun, RunStatus};
use scrapr_core::{Config, Paths, Swarm, SwarmOptions};
use serde_json::{Value, json};
use std::ffi::OsString;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

/// Results read from the database at a time.
const BATCH: u32 = 50;
/// Results one JSON answer holds unless `--max` says otherwise.
const DEFAULT_MAX: u32 = 100;

/// How the process that does the work gets `--proxy`: other users of the
/// machine can see its command line, and the address can hold a password.
const PROXY_VAR: &str = "SCRAPR_SWARM_PROXY";

/// The global flags of this invocation, for the process that does the work;
/// without the proxy.
fn global_args(g: &GlobalArgs) -> Vec<OsString> {
    let mut args: Vec<OsString> = Vec::new();
    let absolute =
        |p: &Path| std::path::absolute(p).map_or_else(|_| p.into(), |full| full.into_os_string());
    let mut value = |flag: &str, v: OsString| {
        // One argument, so a value that starts with a dash stays a value.
        let mut arg = OsString::from(format!("--{flag}="));
        arg.push(v);
        args.push(arg);
    };
    if let Some(p) = &g.config {
        value("config", absolute(p));
    }
    if let Some(p) = &g.cookies {
        value("cookies", absolute(p));
    }
    if let Some(v) = &g.profile {
        value("profile", v.into());
    }
    if let Some(v) = &g.user_agent {
        value("user-agent", v.into());
    }
    if let Some(v) = g.ttl {
        value("ttl", v.to_string().into());
    }
    if let Some(v) = g.timeout {
        value("timeout", v.to_string().into());
    }
    if let Some(v) = g.rate {
        value("rate", v.to_string().into());
    }
    for (flag, on) in [
        ("--quiet", g.quiet),
        ("--allow-private", g.allow_private),
        ("--no-cache", g.no_cache),
        ("--headed", g.headed),
    ] {
        if on {
            args.push(flag.into());
        }
    }
    // More than -vv makes the HTTP library say what cookies it sends, and
    // here it would say so to a file.
    args.extend((0..g.verbose.min(2)).map(|_| OsString::from("-v")));
    args
}

/// The flags of a run to keep for `resume`. An address of a proxy that has a
/// password in it is not written down, only that there was one.
fn flags_to_keep(g: &GlobalArgs) -> Vec<String> {
    let mut flags: Vec<String> = global_args(g)
        .into_iter()
        .filter_map(|arg| arg.into_string().ok())
        .collect();
    flags.extend(g.proxy.as_deref().map(|proxy| {
        if proxy.contains('@') {
            "--proxy".to_string()
        } else {
            format!("--proxy={proxy}")
        }
    }));
    flags
}

/// The flags a run is resumed with: the ones given now, and of those it was
/// started with the ones not given now.
fn flags_to_resume(kept: &[String], g: &GlobalArgs) -> Result<GlobalArgs, String> {
    let name = |arg: &str| match arg.split_once('=') {
        Some((name, _)) => name.to_string(),
        // One of the two replaces the other.
        None if ["-v", "--quiet"].contains(&arg) => "-v".to_string(),
        None => arg.to_string(),
    };
    let mut given: Vec<OsString> = global_args(g);
    given.extend(g.proxy.as_ref().map(|p| format!("--proxy={p}").into()));
    let known: Vec<String> = given.iter().map(|a| name(&a.to_string_lossy())).collect();
    for flag in kept.iter().filter(|flag| !known.contains(&name(flag))) {
        if flag == "--proxy" {
            return Err(
                "the run used a proxy with a password, which scrapr does not keep: give --proxy \
                 again"
                    .to_string(),
            );
        }
        given.push(flag.into());
    }
    let argv = ["scrapr", "swarm", "status"].map(OsString::from);
    Cli::try_parse_from(argv.into_iter().chain(given))
        .map(|cli| cli.global)
        .map_err(|_| "the flags kept with the run cannot be read".to_string())
}

/// Start the process that works on `run`.
fn start_worker(swarm: &Swarm, g: &GlobalArgs, run: &str) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot tell where scrapr is: {e}"))?;
    let log = swarm.log_path(run);
    if let Some(dir) = log.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    }
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log)
        .map_err(|e| format!("cannot write {}: {e}", log.display()))?;
    let mut command = Command::new(exe);
    command
        .args(["swarm", "work", run])
        .args(global_args(g))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log);
    if let Some(proxy) = &g.proxy {
        command.env(PROXY_VAR, proxy);
    }
    scrapr_core::procguard::spawn_detached(&mut command)
        .map(|_| ())
        .map_err(|e| format!("cannot start the process for the run: {e}"))
}

/// Write down a run and start working on it.
pub(crate) async fn start(
    swarm: &Swarm,
    g: &GlobalArgs,
    config: &Config,
    urls: &[String],
    mut opts: SwarmOptions,
) -> Result<NewRun, String> {
    opts.flags = flags_to_keep(g);
    let new = swarm
        .create(config, urls, &opts)
        .await
        .map_err(|e| e.to_string())?;
    launch(swarm, g, &new.run_id).await?;
    Ok(new)
}

async fn launch(swarm: &Swarm, g: &GlobalArgs, run: &str) -> Result<(), String> {
    if let Err(e) = start_worker(swarm, g, run) {
        let _ = swarm.note_failure(run, &e).await;
        return Err(e);
    }
    Ok(())
}

/// A run's status as the answer to a question that could be answered.
pub(crate) fn status_json(status: &RunStatus) -> Value {
    let mut v = json!({"status": "ok"});
    if let (Some(v), Ok(Value::Object(fields))) = (v.as_object_mut(), serde_json::to_value(status))
    {
        v.extend(fields);
    }
    v
}

/// Lines of a URL list: one URL each; blank lines and `#` comments do not
/// count.
fn urls_in(text: &str) -> impl Iterator<Item = String> + '_ {
    text.trim_start_matches('\u{feff}')
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_string)
}

fn read_list(file: &Path) -> Result<Vec<String>, CliError> {
    let text = if file == Path::new("-") {
        let mut text = String::new();
        std::io::stdin()
            .read_to_string(&mut text)
            .map_err(|e| setup(format!("cannot read the URLs from stdin: {e}")))?;
        text
    } else {
        std::fs::read_to_string(file)
            .map_err(|e| setup(format!("cannot read {}: {e}", file.display())))?
    };
    Ok(urls_in(&text).collect())
}

/// 0: every site let the run finish. Otherwise the run ended early.
fn exit_code(status: &RunStatus) -> u8 {
    match status.state.as_str() {
        "done" | "starting" | "running" => 0,
        // As for a fetch that was refused.
        "paused" => 4,
        _ => 1,
    }
}

async fn wait_for_end(swarm: &Swarm, run: &str) -> Result<RunStatus, CliError> {
    loop {
        let status = swarm.status(run).await.map_err(setup)?;
        if !status.is_active() {
            return Ok(status);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

async fn run(
    swarm: &Swarm,
    g: &GlobalArgs,
    config: &Config,
    args: SwarmRunArgs,
) -> Result<u8, CliError> {
    let mut urls = args.urls.clone();
    if let Some(file) = &args.file {
        urls.extend(read_list(file)?);
    }
    let opts = SwarmOptions {
        workers: args.workers,
        tabs: args.tabs,
        attempts: args.attempts,
        fetch: fetch_options(g, &args.page, build_selectors(config, &args.page)?, false),
        ..SwarmOptions::default()
    };
    let new = start(swarm, g, config, &urls, opts).await.map_err(setup)?;
    if args.wait {
        let status = wait_for_end(swarm, &new.run_id).await?;
        println!("{}", output::to_json(&status_json(&status), false));
        return Ok(exit_code(&status));
    }
    println!(
        "{}",
        output::to_json(
            &json!({
                "status": "ok",
                "run_id": new.run_id,
                "total": new.total,
                "duplicates": new.duplicates,
            }),
            false
        )
    );
    Ok(0)
}

/// The next jobs after `after`, and where to go on after them (`None`: that
/// was all there is at the moment).
pub(crate) async fn page_of_results(
    swarm: &Swarm,
    run: &str,
    after: i64,
    most: u32,
    filter: JobFilter,
) -> Result<(Vec<scrapr_core::swarm::JobRecord>, Option<i64>), String> {
    let mut jobs = swarm
        .results(run, after, most.saturating_add(1), filter)
        .await
        .map_err(|e| e.to_string())?;
    let more = jobs.len() > most as usize;
    jobs.truncate(most as usize);
    let next = jobs.last().map(|j| j.seq).filter(|_| more);
    Ok((jobs, next))
}

async fn results(swarm: &Swarm, args: SwarmResultsArgs) -> Result<u8, CliError> {
    let filter = args.state.into();
    // Asked first, so an unknown run is an error before any file is made.
    let status = swarm.status(&args.run).await.map_err(setup)?;
    if args.format == SwarmFormat::Jsonl {
        let mut sink = LineSink::open(args.output.as_deref()).map_err(setup)?;
        let mut after = args.after;
        let mut left = args.max.unwrap_or(u32::MAX);
        while left > 0 {
            let (jobs, next) = page_of_results(swarm, &args.run, after, BATCH.min(left), filter)
                .await
                .map_err(setup)?;
            for job in &jobs {
                sink.line(&output::to_json(job, true));
            }
            left -= u32::try_from(jobs.len()).unwrap_or(left).min(left);
            match next {
                Some(next) => after = next,
                None => break,
            }
        }
        sink.finish().map_err(setup)?;
        return Ok(0);
    }
    let (jobs, next) = page_of_results(
        swarm,
        &args.run,
        args.after,
        args.max.unwrap_or(DEFAULT_MAX),
        filter,
    )
    .await
    .map_err(setup)?;
    let mut answer = status_json(&status);
    if let Some(v) = answer.as_object_mut() {
        v.insert("next_after".into(), json!(next));
        v.insert("results".into(), json!(jobs));
    }
    output::emit(
        &output::to_json(&answer, args.compact),
        args.output.as_deref(),
    )
    .map_err(setup)?;
    Ok(0)
}

async fn status(swarm: &Swarm, run: Option<&str>) -> Result<u8, CliError> {
    let answer = match run {
        Some(run) => status_json(&swarm.status(run).await.map_err(setup)?),
        None => recent(swarm).await.map_err(setup)?,
    };
    println!("{}", output::to_json(&answer, false));
    Ok(0)
}

/// The latest runs, newest first.
pub(crate) async fn recent(swarm: &Swarm) -> Result<Value, String> {
    let mut runs = Vec::new();
    for id in swarm.latest(10).await.map_err(|e| e.to_string())? {
        runs.push(swarm.status(&id).await.map_err(|e| e.to_string())?);
    }
    Ok(json!({"status": "ok", "runs": runs}))
}

/// Cancel a run and wait a moment for its process to stop.
pub(crate) async fn cancel(swarm: &Swarm, run: &str) -> Result<RunStatus, String> {
    swarm.cancel(run).await.map_err(|e| e.to_string())?;
    let mut status = swarm.status(run).await.map_err(|e| e.to_string())?;
    for _ in 0..40 {
        if !status.is_active() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
        status = swarm.status(run).await.map_err(|e| e.to_string())?;
    }
    Ok(status)
}

async fn command(
    swarm: &Swarm,
    g: &GlobalArgs,
    config: Config,
    command: SwarmCommand,
) -> Result<u8, CliError> {
    match command {
        SwarmCommand::Run(args) => run(swarm, g, &config, args).await,
        SwarmCommand::Status { run } => status(swarm, run.as_deref()).await,
        SwarmCommand::Cancel { run } => {
            let status = cancel(swarm, &run).await.map_err(setup)?;
            println!("{}", output::to_json(&status_json(&status), false));
            Ok(0)
        }
        SwarmCommand::Resume { run, wait } => {
            let kept = swarm.flags(&run).await.map_err(setup)?;
            let g = flags_to_resume(&kept, g).map_err(setup)?;
            let waiting = swarm.prepare_resume(&run).await.map_err(setup)?;
            if waiting > 0 {
                launch(swarm, &g, &run).await.map_err(setup)?;
            }
            let status = if wait {
                wait_for_end(swarm, &run).await?
            } else {
                swarm.status(&run).await.map_err(setup)?
            };
            println!("{}", output::to_json(&status_json(&status), false));
            Ok(if wait { exit_code(&status) } else { 0 })
        }
        SwarmCommand::Results(args) => results(swarm, args).await,
        SwarmCommand::Work { run } => {
            swarm.work(&run, config, g.ttl).await.map_err(setup)?;
            Ok(0)
        }
    }
}

pub async fn dispatch(g: &GlobalArgs, what: SwarmCommand) -> Result<u8, CliError> {
    let mut g = g.clone();
    if matches!(what, SwarmCommand::Work { .. }) {
        g.proxy = g.proxy.or_else(|| std::env::var(PROXY_VAR).ok());
    }
    let g = &g;
    let ctx = match load_context(g) {
        Ok(ctx) => ctx,
        Err(e) => {
            // Nobody watches the process that does the work: leave word.
            if let SwarmCommand::Work { run } = &what
                && let Ok(swarm) = Swarm::open(&Paths::discover()).await
            {
                // The reason can quote the config; the log has it.
                let why = "the configuration could not be read: `scrapr config check` says why";
                let _ = swarm.note_failure(run, why).await;
                swarm.close().await;
            }
            return Err(e);
        }
    };
    let swarm = Swarm::open(&ctx.paths).await.map_err(setup)?;
    let outcome = command(&swarm, g, ctx.config, what).await;
    swarm.close().await;
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Cli;
    use clap::Parser;

    #[test]
    fn the_worker_gets_the_same_global_flags() {
        let given = Cli::try_parse_from([
            "scrapr",
            "--quiet",
            "--allow-private",
            "--no-cache",
            "--headed",
            "-vv",
            "--ttl=60",
            "--timeout=9",
            "--rate=0.5",
            "--profile=spare",
            "--user-agent=-odd one",
            "--proxy=http://127.0.0.1:8080",
            "--cookies=jar.txt",
            "--config=other.toml",
            "config",
            "path",
        ])
        .unwrap()
        .global;
        let argv = ["scrapr", "swarm", "work", "r1"]
            .into_iter()
            .map(OsString::from)
            .chain(global_args(&given));
        let passed_on = Cli::try_parse_from(argv).unwrap().global;
        let paths = |g: &GlobalArgs| {
            [g.config.clone(), g.cookies.clone()].map(|p| std::path::absolute(p.unwrap()).unwrap())
        };
        assert_eq!(paths(&passed_on), paths(&given));
        assert!(passed_on.config.as_ref().unwrap().is_absolute());
        let rest = |mut g: GlobalArgs| {
            g.config = None;
            g.cookies = None;
            format!("{g:?}")
        };
        assert_eq!(passed_on.proxy, None, "not on the command line");
        let proxy = given.proxy.clone();
        assert_eq!(rest(GlobalArgs { proxy, ..passed_on }), rest(given));
        assert!(global_args(&GlobalArgs::default()).is_empty());
    }

    #[test]
    fn a_run_is_resumed_with_its_own_flags() {
        let parse = |args: &[&str]| {
            Cli::try_parse_from([&["scrapr", "swarm", "status"], args].concat())
                .unwrap()
                .global
        };
        let first = parse(&["--rate=0.2", "--profile=spare", "-v", "--allow-private"]);
        let kept = flags_to_keep(&first);
        let g = flags_to_resume(&kept, &parse(&["--rate=0.5", "--quiet"])).unwrap();
        assert_eq!((g.rate, g.profile.as_deref()), (Some(0.5), Some("spare")));
        assert!(g.allow_private && g.quiet && g.verbose == 0);

        let kept = flags_to_keep(&parse(&["--proxy=http://127.0.0.1:1"]));
        let g = flags_to_resume(&kept, &parse(&[])).unwrap();
        assert_eq!(g.proxy.as_deref(), Some("http://127.0.0.1:1"));

        let kept = flags_to_keep(&parse(&["--proxy=http://me:SECRET@127.0.0.1:1"]));
        assert!(!format!("{kept:?}").contains("SECRET"));
        assert!(flags_to_resume(&kept, &parse(&[])).is_err());
        assert!(flags_to_resume(&kept, &parse(&["--proxy=http://b:2"])).is_ok());
        assert_eq!(global_args(&parse(&["-vvv"])).len(), 2, "at most -vv");
    }

    #[test]
    fn a_url_list_may_have_comments_and_blank_lines() {
        let list = "\u{feff}https://a.example/\r\n\r\n# later\n  b.example/x#y  \n";
        assert_eq!(
            urls_in(list).collect::<Vec<_>>(),
            ["https://a.example/", "b.example/x#y"]
        );
    }
}
