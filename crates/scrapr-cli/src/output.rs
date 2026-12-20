//! Rendering results for the terminal or a file.

use crate::cli::Format;
use scrapr_core::FetchResult;
use serde_json::Value;
use std::io::Write;
use std::path::Path;

/// Serialize any result object as JSON.
pub fn to_json<T: serde::Serialize>(value: &T, compact: bool) -> String {
    let out = if compact {
        serde_json::to_string(value)
    } else {
        serde_json::to_string_pretty(value)
    };
    out.unwrap_or_else(|e| format!("{{\"status\":\"error\",\"error\":\"cannot serialize: {e}\"}}"))
}

/// Spreadsheets run cells that start with these characters as formulas.
/// Scraped text is untrusted, so such cells get a leading apostrophe.
pub fn csv_safe(cell: &str) -> String {
    match cell.chars().next() {
        Some('=' | '+' | '-' | '@' | '\t' | '\r') => format!("'{cell}"),
        _ => cell.to_string(),
    }
}

/// Write rows as CSV text.
pub fn csv_text(header: &[&str], rows: &[Vec<String>]) -> Result<String, String> {
    let mut w = csv::Writer::from_writer(Vec::new());
    w.write_record(header).map_err(|e| e.to_string())?;
    for row in rows {
        let safe: Vec<String> = row.iter().map(|c| csv_safe(c)).collect();
        w.write_record(&safe).map_err(|e| e.to_string())?;
    }
    let bytes = w.into_inner().map_err(|e| e.to_string())?;
    String::from_utf8(bytes).map_err(|e| e.to_string())
}

fn fetch_csv(result: &FetchResult) -> Result<String, String> {
    if let Some(selections) = result.data.get("selections").and_then(Value::as_array) {
        let mut rows: Vec<Vec<String>> = Vec::new();
        for s in selections {
            let name = s["name"].as_str().unwrap_or("").to_string();
            for (i, m) in s["matches"].as_array().into_iter().flatten().enumerate() {
                rows.push(vec![
                    name.clone(),
                    i.to_string(),
                    m.as_str().unwrap_or("").to_string(),
                ]);
            }
        }
        csv_text(&["selector", "index", "value"], &rows)
    } else {
        let rows: Vec<Vec<String>> = result
            .links
            .iter()
            .map(|l| vec![l.url.clone(), l.text.clone()])
            .collect();
        csv_text(&["url", "text"], &rows)
    }
}

/// The text to print for one fetch result.
///
/// JSON always renders, whatever the status, so the caller can read the
/// status and error. The content-only formats render nothing unless the
/// fetch succeeded: a failed fetch must not look like an empty page.
pub fn render_fetch(
    result: &FetchResult,
    format: Format,
    compact: bool,
) -> Result<Option<String>, String> {
    if format == Format::Json {
        return Ok(Some(to_json(result, compact)));
    }
    if !result.is_ok() {
        return Ok(None);
    }
    Ok(Some(match format {
        Format::Json => unreachable!("handled above"),
        Format::Markdown => result.markdown.clone(),
        Format::Text => result.text.clone(),
        Format::Html => match &result.html {
            Some(h) => h.clone(),
            None => {
                return Err(
                    "no HTML is available for this result (the response was not an HTML page); \
                     use --format json or text"
                        .into(),
                );
            }
        },
        Format::Csv => fetch_csv(result)?,
    }))
}

/// Where streamed output goes, one line at a time: stdout or a file.
pub struct LineSink {
    out: Box<dyn Write>,
    failed: Option<String>,
}

impl LineSink {
    pub fn open(path: Option<&Path>) -> Result<Self, String> {
        let out: Box<dyn Write> = match path {
            Some(p) => {
                if let Some(parent) = p.parent().filter(|d| !d.as_os_str().is_empty()) {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
                }
                let file = std::fs::File::create(p)
                    .map_err(|e| format!("cannot write {}: {e}", p.display()))?;
                Box::new(std::io::BufWriter::new(file))
            }
            None => Box::new(std::io::stdout()),
        };
        Ok(Self { out, failed: None })
    }

    /// Write one line. After a failure (a closed pipe, a full disk) further
    /// lines are dropped and the failure is reported by [`LineSink::finish`].
    pub fn line(&mut self, text: &str) {
        if self.failed.is_some() {
            return;
        }
        let res = self
            .out
            .write_all(text.as_bytes())
            .and_then(|()| self.out.write_all(b"\n"))
            .and_then(|()| self.out.flush());
        if let Err(e) = res {
            self.failed = Some(if e.kind() == std::io::ErrorKind::BrokenPipe {
                String::new()
            } else {
                format!("cannot write the output: {e}")
            });
        }
    }

    /// A closed pipe is not an error; anything else is.
    pub fn finish(mut self) -> Result<(), String> {
        let _ = self.out.flush();
        match self.failed {
            Some(msg) if !msg.is_empty() => Err(msg),
            _ => Ok(()),
        }
    }
}

/// Print to stdout or write to `path`. A closed pipe is not an error.
pub fn emit(text: &str, path: Option<&Path>) -> Result<(), String> {
    match path {
        Some(p) => {
            if let Some(parent) = p.parent().filter(|d| !d.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
            }
            let mut body = text.to_string();
            if !body.ends_with('\n') {
                body.push('\n');
            }
            std::fs::write(p, body).map_err(|e| format!("cannot write {}: {e}", p.display()))
        }
        None => {
            let stdout = std::io::stdout();
            let mut lock = stdout.lock();
            let res = lock
                .write_all(text.as_bytes())
                .and_then(|()| {
                    if text.ends_with('\n') {
                        Ok(())
                    } else {
                        lock.write_all(b"\n")
                    }
                })
                .and_then(|()| lock.flush());
            match res {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
                Err(e) => Err(format!("cannot write to stdout: {e}")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scrapr_core::{AdapterKind, Link, Method, Status};
    use serde_json::json;

    fn ok_result() -> FetchResult {
        let mut r = FetchResult::new("https://example.com/", Method::Static, AdapterKind::Generic);
        r.status = Status::Ok;
        r.text = "Hello world".into();
        r.markdown = "# Hello\n\nworld".into();
        r.links = vec![Link {
            url: "https://example.com/a".into(),
            text: "A, with comma".into(),
        }];
        r.finalize();
        r
    }

    #[test]
    fn json_renders_for_any_status() {
        let mut r = ok_result();
        r.status = Status::Blocked;
        let s = render_fetch(&r, Format::Json, true).unwrap().unwrap();
        assert!(s.contains("\"status\":\"blocked\""));
        assert!(!s.contains('\n'));
        let pretty = render_fetch(&r, Format::Json, false).unwrap().unwrap();
        assert!(pretty.contains('\n'));
    }

    #[test]
    fn content_formats_render_only_real_content() {
        let r = ok_result();
        assert_eq!(
            render_fetch(&r, Format::Text, false).unwrap().as_deref(),
            Some("Hello world")
        );
        assert_eq!(
            render_fetch(&r, Format::Markdown, false)
                .unwrap()
                .as_deref(),
            Some("# Hello\n\nworld")
        );
        let mut failed = ok_result();
        failed.status = Status::LoginRequired;
        for f in [Format::Text, Format::Markdown, Format::Html, Format::Csv] {
            assert_eq!(render_fetch(&failed, f, false).unwrap(), None);
        }
    }

    #[test]
    fn html_format_needs_html() {
        let mut r = ok_result();
        assert!(render_fetch(&r, Format::Html, false).is_err());
        r.html = Some("<p>x</p>".into());
        assert_eq!(
            render_fetch(&r, Format::Html, false).unwrap().as_deref(),
            Some("<p>x</p>")
        );
    }

    #[test]
    fn csv_lists_links_or_selections() {
        let mut r = ok_result();
        let links = render_fetch(&r, Format::Csv, false).unwrap().unwrap();
        assert_eq!(links, "url,text\nhttps://example.com/a,\"A, with comma\"\n");
        r.set_data(
            "selections",
            json!([{"name": ".price", "css": ".price", "attr": null, "count": 2,
                    "matches": ["$1", "=cmd()"], "truncated": false}]),
        );
        let sel = render_fetch(&r, Format::Csv, false).unwrap().unwrap();
        assert_eq!(sel, "selector,index,value\n.price,0,$1\n.price,1,'=cmd()\n");
    }

    #[test]
    fn formula_cells_are_neutralised() {
        assert_eq!(csv_safe("=1+1"), "'=1+1");
        assert_eq!(csv_safe("@SUM(A1)"), "'@SUM(A1)");
        assert_eq!(csv_safe("+1"), "'+1");
        assert_eq!(csv_safe("-1"), "'-1");
        assert_eq!(csv_safe("plain"), "plain");
        assert_eq!(csv_safe(""), "");
    }
}
