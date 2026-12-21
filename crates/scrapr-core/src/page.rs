//! Turn one fetched page (static response or rendered DOM) into a
//! [`FetchResult`], deciding honestly whether real content came back.

use crate::detect::{PageFacts, detect_block, detect_js_shell, detect_login_wall, status_for_http};
use crate::extract::{ExtractOptions, clean_text, extract_html};
use crate::http::{ContentKind, content_kind, decode_text};
use crate::pdf::pdf_pages;
use crate::result::{AdapterKind, FetchResult, Method, Status};
use serde_json::{Value, json};
use url::Url;

/// Largest JSON body that is also returned parsed in `data.json`.
const MAX_STRUCTURED_JSON_BYTES: usize = 2 * 1024 * 1024;

/// The raw material for one page.
#[derive(Debug, Clone)]
pub struct PageInput {
    pub requested: Url,
    pub final_url: Url,
    pub http_status: Option<u16>,
    pub method: Method,
    pub body: PageBody,
    pub truncated: bool,
    pub redirects: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum PageBody {
    /// A static response body with its Content-Type header.
    Bytes {
        bytes: Vec<u8>,
        content_type: Option<String>,
    },
    /// A DOM rendered by the browser.
    Html(String),
}

/// A result plus what the engine needs to decide on a browser retry.
#[derive(Debug, Clone)]
pub struct Analysis {
    pub result: FetchResult,
    /// Why the static HTML looks like an empty JavaScript shell, if it does.
    pub js_shell: Option<String>,
    pub facts: Option<PageFacts>,
}

fn mime_of(content_type: Option<&str>) -> Option<String> {
    content_type.map(|ct| {
        ct.split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase()
    })
}

/// Analyze a page. Synchronous and CPU-bound: call it from a blocking task.
pub fn analyze_page(
    input: PageInput,
    extract: &ExtractOptions,
    include_html: bool,
    adapter: AdapterKind,
) -> Analysis {
    let mut result = FetchResult::new(input.requested.as_str(), input.method, adapter);
    result.final_url = input.final_url.to_string();
    result.http_status = input.http_status;
    if input.truncated {
        result.warn("body_truncated: the response was larger than max_body_bytes");
    }
    if !input.redirects.is_empty() {
        result.set_data("redirects", json!(input.redirects));
    }
    let code = input.http_status.unwrap_or(200);

    let mut pdf = None;
    let (kind, html, text_body, mime) = match input.body {
        PageBody::Html(html) => (
            ContentKind::Html,
            Some(html),
            None,
            Some("text/html".to_string()),
        ),
        PageBody::Bytes {
            bytes,
            content_type,
        } => {
            let mime = mime_of(content_type.as_deref());
            let kind = content_kind(mime.as_deref(), &bytes);
            match kind {
                ContentKind::Binary(_) => (kind, None, None, mime),
                ContentKind::Pdf => {
                    pdf = Some(bytes);
                    (kind, None, None, mime)
                }
                ContentKind::Html => {
                    let html = decode_text(&bytes, content_type.as_deref());
                    (kind, Some(html), None, mime)
                }
                _ => {
                    let text = decode_text(&bytes, content_type.as_deref());
                    (kind, None, Some(text), mime)
                }
            }
        }
    };
    if let Some(m) = &mime {
        result.set_data("content_type", json!(m));
    }

    match kind {
        ContentKind::Html => {
            let html = html.unwrap_or_default();
            let extracted = match extract_html(&html, &input.final_url, extract) {
                Ok(e) => e,
                Err(e) => {
                    result.status = Status::Error;
                    result.error = Some(e.to_string());
                    return Analysis {
                        result,
                        js_shell: None,
                        facts: None,
                    };
                }
            };
            let facts = extracted.facts.clone();
            result.title = extracted.title.clone();
            for w in &extracted.warnings {
                result.warn(w.clone());
            }

            let login = detect_login_wall(
                &input.requested,
                &input.final_url,
                input.http_status,
                Some(&facts),
            );
            let block = detect_block(input.http_status, Some(&facts));
            let verdict: (Status, Option<String>) = if matches!(code, 404 | 410) {
                (Status::NotFound, Some(format!("HTTP {code}")))
            } else if let Some(reason) = login {
                (Status::LoginRequired, Some(reason))
            } else if let Some(reason) = block {
                (Status::Blocked, Some(reason))
            } else if !(200..300).contains(&code) {
                (status_for_http(code), Some(format!("HTTP {code}")))
            } else {
                (Status::Ok, None)
            };

            let mut js_shell = None;
            match verdict {
                (Status::Ok, _) => {
                    if input.method == Method::Static {
                        js_shell = detect_js_shell(&facts);
                    }
                    let has_selection_hits = extracted
                        .data
                        .get("selections")
                        .and_then(Value::as_array)
                        .is_some_and(|a| {
                            a.iter().any(|s| s["count"].as_u64().is_some_and(|c| c > 0))
                        });
                    result.text = extracted.text;
                    result.markdown = extracted.markdown;
                    result.links = extracted.links;
                    for (k, v) in extracted.data {
                        result.set_data(&k, v);
                    }
                    if result.text.trim().is_empty() && !has_selection_hits {
                        // Nothing readable came back: do not dress up a bare
                        // title or a list of links as content.
                        result.text.clear();
                        result.markdown.clear();
                        result.links.clear();
                        result.status = Status::Error;
                        result.error = Some(match &js_shell {
                            Some(reason) => format!(
                                "no readable text in the page ({reason}); it probably needs \
                                 JavaScript, try browser mode"
                            ),
                            None => "no readable text in the page".to_string(),
                        });
                    } else {
                        result.status = Status::Ok;
                    }
                    if include_html {
                        result.html = Some(html);
                    }
                }
                (status, reason) => {
                    // A wall or error page is not the content that was asked
                    // for, so it is not passed off as such.
                    result.status = status;
                    result.error = reason;
                }
            }
            Analysis {
                result,
                js_shell,
                facts: Some(facts),
            }
        }
        ContentKind::Pdf => {
            if !(200..300).contains(&code) {
                result.status = status_for_http(code);
                result.error = Some(format!("HTTP {code}"));
            } else if input.truncated {
                // The index of a PDF is at its end: a cut file is no file.
                result.status = Status::Error;
                result.error = Some("the PDF is larger than max_body_bytes".into());
            } else {
                match pdf_pages(&pdf.unwrap_or_default()) {
                    Ok(pages) => {
                        result.set_data("pages", json!(pages.len()));
                        result.text = pages.join("\n\n").trim().to_string();
                        result.markdown = result.text.clone();
                        result.status = Status::Ok;
                    }
                    Err(reason) => {
                        result.status = Status::Error;
                        result.error = Some(reason);
                    }
                }
            }
            Analysis {
                result,
                js_shell: None,
                facts: None,
            }
        }
        ContentKind::Binary(m) => {
            if (200..300).contains(&code) {
                result.status = Status::Error;
                result.error = Some(format!(
                    "unsupported content type `{m}` (scrapr reads HTML, PDF, JSON, XML and text)"
                ));
            } else {
                result.status = status_for_http(code);
                result.error = Some(format!("HTTP {code}"));
            }
            Analysis {
                result,
                js_shell: None,
                facts: None,
            }
        }
        ContentKind::Json | ContentKind::Xml | ContentKind::Text => {
            let raw = text_body.unwrap_or_default();
            if !(200..300).contains(&code) {
                result.status = status_for_http(code);
                result.error = Some(format!("HTTP {code}"));
                return Analysis {
                    result,
                    js_shell: None,
                    facts: None,
                };
            }
            match kind {
                ContentKind::Json => match serde_json::from_str::<Value>(&raw) {
                    Ok(value) => {
                        let pretty =
                            serde_json::to_string_pretty(&value).unwrap_or_else(|_| raw.clone());
                        if raw.len() <= MAX_STRUCTURED_JSON_BYTES {
                            result.set_data("json", value);
                        } else {
                            result.warn("json_not_structured: body too large for data.json");
                        }
                        result.markdown = format!("```json\n{pretty}\n```");
                        result.text = pretty;
                    }
                    Err(_) => {
                        result.warn("invalid_json: the body is labelled JSON but does not parse");
                        result.markdown = raw.clone();
                        result.text = raw;
                    }
                },
                ContentKind::Xml => {
                    result.markdown = format!("```xml\n{}\n```", raw.trim());
                    result.text = raw;
                }
                _ => {
                    let cleaned = if mime.as_deref() == Some("text/markdown") {
                        raw.clone()
                    } else {
                        clean_text(&raw)
                    };
                    result.markdown = raw;
                    result.text = cleaned;
                }
            }
            if result.text.trim().is_empty() {
                result.status = Status::Error;
                result.error = Some("the response body is empty".into());
            } else {
                result.status = Status::Ok;
            }
            Analysis {
                result,
                js_shell: None,
                facts: None,
            }
        }
    }
}
