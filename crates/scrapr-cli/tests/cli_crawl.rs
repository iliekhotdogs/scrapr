//! End-to-end tests of `scrapr crawl`: the real binary against a local
//! mock server.

mod common;

use common::{Sandbox, assert_schema, code, json, stderr, stdout};
use wiremock::matchers::path;
use wiremock::{Mock, MockServer, ResponseTemplate};

fn page(title: &str, links: &[&str]) -> ResponseTemplate {
    let anchors: String = links
        .iter()
        .map(|l| format!(r#"<li><a href="{l}">Go to {l}</a></li>"#))
        .collect();
    let body = format!(
        r#"<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8"><title>{title}</title></head>
<body><article>
<h1>{title}</h1>
<p>{title} is a page of the crawl test site. It has several sentences of ordinary prose so
that the readability pass accepts it as real content rather than boilerplate or navigation.</p>
<p>The second paragraph adds more words about nothing in particular, which is exactly what a
test fixture needs in order to look like a normal web page with something to say.</p>
<ul>{anchors}</ul>
</article></body></html>"#
    );
    ResponseTemplate::new(200).set_body_raw(body, "text/html; charset=utf-8")
}

async fn mount(server: &MockServer, at: &str, response: ResponseTemplate) {
    Mock::given(path(at))
        .respond_with(response)
        .mount(server)
        .await;
}

/// `/` -> `/docs`, `/blog`, `/gone`; `/docs` -> `/docs/deep`.
async fn site() -> MockServer {
    let server = MockServer::start().await;
    mount(&server, "/", page("Home", &["/docs", "/blog", "/gone"])).await;
    mount(&server, "/docs", page("Docs", &["/docs/deep"])).await;
    mount(&server, "/blog", page("Blog", &[])).await;
    mount(&server, "/docs/deep", page("Deep", &[])).await;
    server
}

#[tokio::test(flavor = "multi_thread")]
async fn crawl_prints_one_object_with_every_page() {
    let server = site().await;
    let sb = Sandbox::new();
    let start = format!("{}/", server.uri());
    let out = sb
        .run(&["crawl", &start, "--depth", "2", "--allow-private"])
        .await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let v = json(&out);
    assert_eq!(v["status"], "ok");
    assert_eq!(v["url"], start);
    assert_eq!(v["depth"], 2);
    assert_eq!(v["max_pages"], 20);
    assert_eq!(v["scope"], "host");
    assert_eq!(v["stats"]["pages_fetched"], 5);
    assert_eq!(v["stats"]["pages_ok"], 4);
    assert_eq!(v["stats"]["pages_failed"], 1);
    let pages = v["pages"].as_array().unwrap();
    assert_eq!(pages.len(), 5);
    for p in pages {
        assert_schema(p);
        assert!(p["depth"].is_number());
    }
    let titles: Vec<&str> = pages
        .iter()
        .map(|p| p["title"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(titles, ["Home", "Docs", "Blog", "", "Deep"]);
    assert_eq!(pages[3]["status"], "not_found");
    assert_eq!(pages[4]["depth"], 2);
    assert_eq!(pages[4]["parent"], format!("{}/docs", server.uri()));
}

#[tokio::test(flavor = "multi_thread")]
async fn crawl_output_formats() {
    let server = site().await;
    let sb = Sandbox::new();
    let start = format!("{}/", server.uri());

    let out = sb
        .run(&["crawl", &start, "--allow-private", "-f", "jsonl"])
        .await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    let text = stdout(&out);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 4, "{text}");
    for line in &lines {
        let v: serde_json::Value = serde_json::from_str(line).expect("each line is JSON");
        assert_schema(&v);
    }
    // The summary and the failed page are reported on stderr, not mixed in.
    let err = stderr(&out);
    assert!(err.contains("crawled 4 page(s): 3 ok, 1 failed"), "{err}");
    assert!(err.contains("not_found"), "{err}");

    let out = sb
        .run(&["crawl", &start, "--allow-private", "-f", "csv"])
        .await;
    assert_eq!(code(&out), 0);
    let text = stdout(&out);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines[0],
        "depth,status,http_status,method,url,final_url,title,words,error"
    );
    assert_eq!(lines.len(), 5);
    assert!(
        lines[1].starts_with(&format!("0,ok,200,static,{start},{start},Home,")),
        "{}",
        lines[1]
    );
    assert!(
        lines[4].starts_with("1,not_found,404,static,"),
        "{}",
        lines[4]
    );

    let out = sb
        .run(&["crawl", &start, "--allow-private", "-f", "md"])
        .await;
    assert_eq!(code(&out), 0);
    let text = stdout(&out);
    assert_eq!(text.matches("Source: http://").count(), 3, "{text}");
    assert!(text.contains(&format!("Source: {}/docs\n", server.uri())));
    assert!(text.contains("\n---\n"));
    // The page that failed has no section of its own.
    assert!(!text.contains(&format!("Source: {}/gone", server.uri())));

    let out = sb
        .run(&["crawl", &start, "--allow-private", "-f", "text", "-q"])
        .await;
    assert_eq!(code(&out), 0);
    let text = stdout(&out);
    assert!(text.starts_with(&format!("=== {start} ===\n")), "{text}");
    assert!(text.contains("crawl test site"));
    assert_eq!(stderr(&out), "", "--quiet leaves stderr empty");
}

#[tokio::test(flavor = "multi_thread")]
async fn crawl_limits_and_filters() {
    let server = site().await;
    let sb = Sandbox::new();
    let start = format!("{}/", server.uri());

    let out = sb
        .run(&["crawl", &start, "--allow-private", "--max-pages", "2"])
        .await;
    assert_eq!(code(&out), 0);
    let v = json(&out);
    assert_eq!(v["pages"].as_array().unwrap().len(), 2);
    assert_eq!(v["stats"]["not_fetched_page_limit"], 2);
    assert!(
        v["warnings"][0]
            .as_str()
            .unwrap()
            .starts_with("page_limit:")
    );

    let out = sb
        .run(&[
            "crawl",
            &start,
            "--allow-private",
            "--depth",
            "3",
            "--include",
            "/docs",
            "--exclude",
            "deep$",
        ])
        .await;
    assert_eq!(code(&out), 0);
    let v = json(&out);
    let urls: Vec<&str> = v["pages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["url"].as_str().unwrap())
        .collect();
    assert_eq!(urls, [start.clone(), format!("{}/docs", server.uri())]);

    let out = sb
        .run(&["crawl", &start, "--allow-private", "--depth", "0"])
        .await;
    assert_eq!(json(&out)["pages"].as_array().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn crawl_respects_robots_txt_unless_told_not_to() {
    let server = site().await;
    mount(
        &server,
        "/robots.txt",
        ResponseTemplate::new(200).set_body_raw("User-agent: *\nDisallow: /docs\n", "text/plain"),
    )
    .await;
    let sb = Sandbox::new();
    let start = format!("{}/", server.uri());

    let out = sb
        .run(&["crawl", &start, "--allow-private", "--depth", "2"])
        .await;
    assert_eq!(code(&out), 0);
    let v = json(&out);
    assert_eq!(v["stats"]["skipped_robots"], 1);
    assert_eq!(v["robots_disallowed"][0], format!("{}/docs", server.uri()));
    assert_eq!(v["pages"].as_array().unwrap().len(), 3);

    let out = sb
        .run(&[
            "crawl",
            &start,
            "--allow-private",
            "--depth",
            "2",
            "--ignore-robots",
        ])
        .await;
    assert_eq!(code(&out), 0);
    let v = json(&out);
    assert_eq!(v["pages"].as_array().unwrap().len(), 5);
    assert!(
        v["warnings"][0]
            .as_str()
            .unwrap()
            .starts_with("robots_ignored:")
    );
    // Ignoring robots.txt is logged even without -v.
    assert!(
        stderr(&out).contains("robots.txt is being ignored"),
        "{}",
        stderr(&out)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_site_closed_by_robots_txt_is_reported_as_blocked() {
    let server = site().await;
    mount(
        &server,
        "/robots.txt",
        ResponseTemplate::new(200).set_body_raw("User-agent: *\nDisallow: /\n", "text/plain"),
    )
    .await;
    let sb = Sandbox::new();
    let start = format!("{}/", server.uri());
    let out = sb.run(&["crawl", &start, "--allow-private"]).await;
    assert_eq!(code(&out), 4, "{}", stderr(&out));
    let v = json(&out);
    assert_eq!(v["status"], "blocked");
    assert!(v["pages"].as_array().unwrap().is_empty());
    assert!(v["error"].as_str().unwrap().contains("robots.txt"));

    // In a content format nothing is printed, and stderr says why.
    let out = sb
        .run(&["crawl", &start, "--allow-private", "-f", "md"])
        .await;
    assert_eq!(code(&out), 4);
    assert_eq!(stdout(&out), "");
    assert!(stderr(&out).contains("blocked"), "{}", stderr(&out));
}

#[tokio::test(flavor = "multi_thread")]
async fn crawl_scope_flags() {
    let other = MockServer::start().await;
    mount(&other, "/landing", page("Other server", &[])).await;
    let server = MockServer::start().await;
    let elsewhere = format!("{}/landing", other.uri());
    mount(&server, "/", page("Home", &["/in", &elsewhere])).await;
    mount(&server, "/in", page("In", &[])).await;
    let sb = Sandbox::new();
    let start = format!("{}/", server.uri());

    let out = sb.run(&["crawl", &start, "--allow-private"]).await;
    let v = json(&out);
    assert_eq!(v["scope"], "host");
    assert_eq!(v["pages"].as_array().unwrap().len(), 2);
    assert_eq!(v["stats"]["skipped_scope"], 1);

    // The other mock server is on the same address, another port.
    let out = sb
        .run(&["crawl", &start, "--allow-private", "--same-domain"])
        .await;
    let v = json(&out);
    assert_eq!(v["scope"], "domain");
    assert_eq!(v["pages"].as_array().unwrap().len(), 3);

    let out = sb
        .run(&["crawl", &start, "--allow-private", "--cross-domain"])
        .await;
    let v = json(&out);
    assert_eq!(v["scope"], "any");
    assert_eq!(v["pages"].as_array().unwrap().len(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn crawl_can_write_to_a_file() {
    let server = site().await;
    let sb = Sandbox::new();
    let start = format!("{}/", server.uri());
    let target = sb.path("out/crawl.jsonl");
    let out = sb
        .run(&[
            "crawl",
            &start,
            "--allow-private",
            "-f",
            "jsonl",
            "-o",
            target.to_str().unwrap(),
        ])
        .await;
    assert_eq!(code(&out), 0, "{}", stderr(&out));
    assert_eq!(stdout(&out), "");
    let written = std::fs::read_to_string(&target).unwrap();
    assert_eq!(written.lines().count(), 4);

    let target = sb.path("crawl.json");
    let out = sb
        .run(&[
            "crawl",
            &start,
            "--allow-private",
            "--compact",
            "-o",
            target.to_str().unwrap(),
        ])
        .await;
    assert_eq!(code(&out), 0);
    let written = std::fs::read_to_string(&target).unwrap();
    assert_eq!(written.lines().count(), 1);
    let v: serde_json::Value = serde_json::from_str(&written).unwrap();
    assert_eq!(v["status"], "ok");
}

#[tokio::test(flavor = "multi_thread")]
async fn crawl_refuses_bad_input_before_fetching() {
    let server = site().await;
    let sb = Sandbox::new();
    let start = format!("{}/", server.uri());

    let out = sb
        .run(&["crawl", &start, "--allow-private", "--include", "(unclosed"])
        .await;
    assert_eq!(code(&out), 2, "{}", stderr(&out));
    assert!(stderr(&out).contains("(unclosed"), "{}", stderr(&out));

    let out = sb
        .run(&["crawl", &start, "--allow-private", "--max-pages", "0"])
        .await;
    assert_eq!(code(&out), 2);

    let out = sb
        .run(&["crawl", &start, "--allow-private", "--concurrency", "500"])
        .await;
    assert_eq!(code(&out), 2);

    let out = sb
        .run(&[
            "crawl",
            &start,
            "--allow-private",
            "--same-domain",
            "--cross-domain",
        ])
        .await;
    assert_eq!(code(&out), 2);
    assert!(server.received_requests().await.unwrap().is_empty());

    // Without --allow-private the start page is refused by the SSRF guard.
    let out = sb.run(&["crawl", &start]).await;
    assert_eq!(code(&out), 1, "{}", stderr(&out));
    let v = json(&out);
    assert_eq!(v["status"], "error");
    assert!(
        v["error"].as_str().unwrap().contains("SSRF guard"),
        "{}",
        v["error"]
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}
