//! `scrapr crawl ...`

use crate::cli::{CrawlArgs, CrawlFormat, GlobalArgs};
use crate::output::{self, LineSink};
use crate::{CliError, build_selectors, fetch_options, load_context, setup};
use scrapr_core::{CrawlOptions, CrawlPage, CrawlResult, Scope, Scrapr, Status};

const CSV_HEADER: [&str; 9] = [
    "depth",
    "status",
    "http_status",
    "method",
    "url",
    "final_url",
    "title",
    "words",
    "error",
];

fn csv_row(page: &CrawlPage) -> Vec<String> {
    let r = &page.result;
    vec![
        page.depth.to_string(),
        r.status.as_str().to_string(),
        r.http_status.map(|s| s.to_string()).unwrap_or_default(),
        r.method.as_str().to_string(),
        r.url.clone(),
        r.final_url.clone(),
        r.title.clone().unwrap_or_default(),
        r.text.split_whitespace().count().to_string(),
        r.error.clone().unwrap_or_default(),
    ]
}

/// Everything except JSON Lines, which is streamed while the crawl runs.
fn render(result: &CrawlResult, format: CrawlFormat, compact: bool) -> Result<String, String> {
    let ok_pages = || result.pages.iter().filter(|p| p.result.is_ok());
    Ok(match format {
        CrawlFormat::Json => output::to_json(result, compact),
        CrawlFormat::Jsonl => result
            .pages
            .iter()
            .map(|p| output::to_json(p, true))
            .collect::<Vec<_>>()
            .join("\n"),
        CrawlFormat::Csv => {
            let rows: Vec<Vec<String>> = result.pages.iter().map(csv_row).collect();
            output::csv_text(&CSV_HEADER, &rows)?
        }
        CrawlFormat::Markdown => ok_pages()
            .map(|p| format!("Source: {}\n\n{}\n", p.result.final_url, p.result.markdown))
            .collect::<Vec<_>>()
            .join("\n---\n\n"),
        CrawlFormat::Text => ok_pages()
            .map(|p| format!("=== {} ===\n{}\n", p.result.final_url, p.result.text))
            .collect::<Vec<_>>()
            .join("\n"),
    })
}

/// What happened, for people: JSON output carries all of this already.
fn report(result: &CrawlResult) {
    let s = &result.stats;
    eprintln!(
        "scrapr: crawled {} page(s): {} ok, {} failed, in {:.1} s",
        s.pages_fetched,
        s.pages_ok,
        s.pages_failed,
        s.elapsed_ms as f64 / 1000.0
    );
    if s.skipped_robots > 0 {
        eprintln!(
            "scrapr: {} page(s) skipped because robots.txt disallows them",
            s.skipped_robots
        );
    }
    for p in result.pages.iter().filter(|p| !p.result.is_ok()) {
        eprintln!(
            "scrapr: {}: {}: {}",
            p.result.status.as_str(),
            p.result.url,
            p.result.error.as_deref().unwrap_or("no details")
        );
    }
    for w in &result.warnings {
        eprintln!("scrapr: warning: {w}");
    }
    if result.status != Status::Ok
        && let Some(e) = &result.error
    {
        eprintln!("scrapr: {}: {e}", result.status.as_str());
    }
}

pub async fn run(g: &GlobalArgs, args: CrawlArgs) -> Result<u8, CliError> {
    let ctx = load_context(g)?;
    let selectors = build_selectors(&ctx.config, &args.page)?;
    let opts = CrawlOptions {
        depth: args.depth,
        max_pages: args.max_pages,
        scope: if args.cross_domain {
            Scope::Any
        } else if args.same_domain {
            Scope::Domain
        } else {
            Scope::Host
        },
        include: args.include.clone(),
        exclude: args.exclude.clone(),
        ignore_robots: args.ignore_robots,
        concurrency: args.concurrency,
        max_secs: args.max_time,
        fetch: fetch_options(g, &args.page, selectors, false),
    };
    opts.validate()
        .map_err(|e| CliError::Usage(e.to_string()))?;

    let engine = Scrapr::new(ctx.config, ctx.paths).await.map_err(setup)?;
    let result = if args.format == CrawlFormat::Jsonl {
        // One page per line, as soon as each page is done.
        let mut sink = LineSink::open(args.output.as_deref()).map_err(setup)?;
        let result = engine
            .crawl_with(&args.url, &opts, |page| {
                sink.line(&output::to_json(page, true))
            })
            .await;
        engine.shutdown().await;
        sink.finish().map_err(setup)?;
        result
    } else {
        let result = engine.crawl(&args.url, &opts).await;
        engine.shutdown().await;
        let text = render(&result, args.format, args.compact).map_err(setup)?;
        if !text.is_empty() {
            output::emit(&text, args.output.as_deref()).map_err(setup)?;
        }
        result
    };

    if args.format != CrawlFormat::Json && !g.quiet {
        report(&result);
    }
    Ok(result.status.exit_code() as u8)
}

#[cfg(test)]
mod tests {
    use super::*;
    use scrapr_core::{AdapterKind, FetchOptions, FetchResult, Method};

    fn page(url: &str, depth: u32, ok: bool) -> CrawlPage {
        let mut r = FetchResult::new(url, Method::Static, AdapterKind::Generic);
        if ok {
            r.status = Status::Ok;
            r.http_status = Some(200);
            r.title = Some("=Title, with comma".into());
            r.text = "three little words".into();
            r.markdown = "# Heading\n\nthree little words".into();
        } else {
            r.status = Status::NotFound;
            r.http_status = Some(404);
            r.error = Some("HTTP 404".into());
        }
        r.finalize();
        CrawlPage {
            depth,
            parent: (depth > 0).then(|| "https://example.com/".to_string()),
            result: r,
        }
    }

    fn sample() -> CrawlResult {
        // Build through serde-independent means: run no crawl, fill by hand.
        let opts = CrawlOptions {
            fetch: FetchOptions::default(),
            ..CrawlOptions::default()
        };
        let pages = vec![
            page("https://example.com/", 0, true),
            page("https://example.com/missing", 1, false),
            page("https://example.com/b", 1, true),
        ];
        CrawlResult {
            status: Status::Ok,
            url: "https://example.com/".into(),
            started_at: "2026-01-01T00:00:00Z".into(),
            finished_at: "2026-01-01T00:00:03Z".into(),
            depth: opts.depth,
            max_pages: opts.max_pages,
            scope: opts.scope,
            stats: Default::default(),
            robots_disallowed: Vec::new(),
            warnings: Vec::new(),
            error: None,
            pages,
        }
    }

    #[test]
    fn csv_has_one_row_per_page_and_neutralises_formulas() {
        let out = render(&sample(), CrawlFormat::Csv, false).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(
            lines[0],
            "depth,status,http_status,method,url,final_url,title,words,error"
        );
        assert_eq!(lines.len(), 4);
        assert_eq!(
            lines[1],
            "0,ok,200,static,https://example.com/,https://example.com/,\"'=Title, with comma\",3,"
        );
        assert!(lines[2].starts_with("1,not_found,404,static,https://example.com/missing,"));
        assert!(lines[2].ends_with(",0,HTTP 404"));
    }

    #[test]
    fn markdown_and_text_hold_only_pages_that_were_fetched() {
        let md = render(&sample(), CrawlFormat::Markdown, false).unwrap();
        assert_eq!(md.matches("Source: ").count(), 2);
        assert!(md.contains("Source: https://example.com/\n\n# Heading"));
        assert!(md.contains("\n---\n\nSource: https://example.com/b\n"));
        assert!(!md.contains("missing"));

        let txt = render(&sample(), CrawlFormat::Text, false).unwrap();
        assert!(txt.starts_with("=== https://example.com/ ===\nthree little words\n"));
        assert!(!txt.contains("missing"));
    }

    #[test]
    fn jsonl_is_one_page_per_line() {
        let out = render(&sample(), CrawlFormat::Jsonl, false).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 3);
        for line in lines {
            let v: serde_json::Value = serde_json::from_str(line).unwrap();
            assert!(v["depth"].is_number() && v["status"].is_string());
        }
    }
}
