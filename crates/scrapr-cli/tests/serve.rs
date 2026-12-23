//! `scrapr serve` end to end: the real binary, asked over HTTP. A local
//! server plays the web, so nothing here touches the network.

mod common;

use common::{Sandbox, article_html, assert_schema};
use reqwest::{Client, RequestBuilder};
use serde_json::{Value, json};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Child;
use wiremock::matchers::path;
use wiremock::{Mock, MockServer, ResponseTemplate};

struct Api {
    _child: Child,
    base: String,
    token: String,
    client: Client,
}

impl Api {
    async fn start(sb: &Sandbox, flags: &[&str]) -> Self {
        let mut child = sb
            .command()
            .args(["serve", "--port", "0"])
            .args(flags)
            .stderr(Stdio::piped())
            .spawn()
            .expect("scrapr serve starts");
        let mut lines = BufReader::new(child.stderr.take().expect("stderr")).lines();
        let first = tokio::time::timeout(Duration::from_secs(30), lines.next_line())
            .await
            .expect("scrapr serve says where it listens")
            .expect("read stderr")
            .expect("a line");
        let base = first
            .split_whitespace()
            .find(|w| w.starts_with("http://127.0.0.1:"))
            .unwrap_or_else(|| panic!("no address in: {first}"))
            .to_string();
        // Keep reading, so the server never writes to a closed pipe.
        tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
        let token = std::fs::read_to_string(sb.path("api-token")).expect("token file");
        Self {
            _child: child,
            base,
            token,
            client: Client::builder().no_proxy().build().expect("client"),
        }
    }

    fn post(&self, tool: &str, body: impl Into<String>) -> RequestBuilder {
        self.client
            .post(format!("{}/{tool}", self.base))
            .header("content-type", "application/json")
            .body(body.into())
    }

    async fn call(&self, tool: &str, body: impl Into<String>) -> (u16, Value) {
        send(self.post(tool, body).bearer_auth(&self.token)).await
    }
}

async fn send(request: RequestBuilder) -> (u16, Value) {
    let answer = request.send().await.expect("an answer");
    let code = answer.status().as_u16();
    let text = answer.text().await.expect("a body");
    let body = serde_json::from_str(&text).unwrap_or_else(|e| panic!("not JSON ({e}): {text}"));
    (code, body)
}

#[tokio::test]
async fn nothing_is_served_without_the_token() {
    let web = MockServer::start().await;
    let sb = Sandbox::new();
    let api = Api::start(&sb, &["--allow-private"]).await;
    let fetch = json!({"url": web.uri()}).to_string();

    let tools = api.client.get(format!("{}/tools", api.base));
    let wrong = "0".repeat(api.token.len());
    for request in [
        api.post("fetch", fetch.clone()),
        api.post("fetch", fetch.clone()).bearer_auth(wrong),
        api.post("fetch", fetch.clone()).bearer_auth(""),
        api.post("fetch", fetch).header("authorization", &api.token),
        tools,
    ] {
        let (code, body) = send(request).await;
        assert_eq!(code, 401, "{body}");
        assert_eq!(body["status"], "error");
        assert!(!body.to_string().contains(&api.token));
    }
    assert!(web.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn tools_are_listed_and_fetch_answers_like_the_mcp_tool() {
    let web = MockServer::start().await;
    Mock::given(path("/a"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(article_html("Local", "MARKER"), "text/html; charset=utf-8"),
        )
        .mount(&web)
        .await;
    let sb = Sandbox::new();
    let api = Api::start(&sb, &["--allow-private", "--rate", "100"]).await;

    let (code, listed) = send(
        api.client
            .get(format!("{}/tools", api.base))
            .bearer_auth(&api.token),
    )
    .await;
    assert_eq!(code, 200);
    let tools = listed["tools"].as_array().expect("tools");
    assert_eq!(tools.len(), 9);
    assert!(tools.iter().all(|t| t["inputSchema"]["type"] == "object"));

    let page = json!({"url": format!("{}/a", web.uri())}).to_string();
    let (code, page) = api.call("fetch", page).await;
    assert_eq!(code, 200);
    assert_schema(&page);
    assert_eq!(page["status"], "ok", "{page}");
    assert!(page["markdown"].as_str().unwrap().contains("MARKER"));
    assert!(page["_notice"].as_str().unwrap().contains("untrusted data"));

    // A page that is not there is an answer, not a failed request.
    let gone = json!({"url": format!("{}/gone", web.uri())}).to_string();
    let (code, gone) = api.call("fetch", gone).await;
    assert_eq!((code, &gone["status"]), (200, &json!("not_found")));

    let (code, runs) = api.call("swarm_status", "{}").await;
    assert_eq!((code, &runs["status"]), (200, &json!("ok")), "{runs}");
}

#[tokio::test]
async fn bad_requests_are_explained_and_private_addresses_refused() {
    let web = MockServer::start().await;
    let sb = Sandbox::new();
    let api = Api::start(&sb, &[]).await;

    for (tool, body, code, why) in [
        ("fetch", "{}", 400, "url"),
        ("fetch", r#"{"url": "x.com", "colour": 1}"#, 400, "colour"),
        ("fetch", "{nope", 400, "JSON"),
        ("nope", "{}", 404, "swarm_start"),
    ] {
        let (got, answer) = api.call(tool, body).await;
        assert_eq!(got, code, "{tool} {body}: {answer}");
        assert_eq!(answer["status"], "error");
        let error = answer["error"].as_str().expect("error");
        assert!(error.contains(why), "{tool} {body}: {error}");
    }

    let local = json!({"url": web.uri()}).to_string();
    let (code, refused) = api.call("fetch", local).await;
    assert_eq!((code, &refused["status"]), (200, &json!("error")));
    assert!(web.received_requests().await.unwrap().is_empty());
}
