//! `scrapr serve`: the MCP server's tools as a plain HTTP API on this PC.
//!
//! `POST /<tool>` takes a tool's arguments as a JSON object and answers with
//! the JSON the MCP tool returns; `GET /tools` lists the tools. HTTP 200
//! means the call was carried out: whether a page came back is in `status`,
//! as everywhere else.
//!
//! It listens on 127.0.0.1 only, and every request needs the token. Any
//! program here, and any web page open in a browser here, can reach a local
//! port, and scrapr can read sites with the user's saved logins.

use crate::cli::{GlobalArgs, ServeArgs};
use crate::mcp::{Server, TOOL_NAMES, bad_arguments, with_server};
use crate::{CliError, setup};
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path as UrlPath, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Map, Value, json};
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::sync::Arc;

type Token = Arc<str>;

fn refusal(code: StatusCode, why: impl Into<String>) -> Response {
    let body = json!({"status": "error", "error": why.into()});
    (code, Json(body)).into_response()
}

/// The token kept in `path`, made up on the first start.
fn load_token(path: &Path) -> std::io::Result<String> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(path) {
        Ok(mut file) => {
            let mut bytes = [0u8; 32];
            getrandom::fill(&mut bytes).map_err(std::io::Error::other)?;
            let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
            file.write_all(token.as_bytes())?;
            Ok(token)
        }
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {
            let token = std::fs::read_to_string(path)?.trim().to_string();
            // An empty file must not become an empty password.
            if token.len() < 32 {
                return Err(std::io::Error::other(
                    "the token is shorter than 32 characters; delete the file to get a new one",
                ));
            }
            Ok(token)
        }
        Err(e) => Err(e),
    }
}

/// Compares every byte, so the time taken says nothing about the token.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0, |diff, (x, y)| diff | (x ^ y)) == 0
}

async fn require_token(State(token): State<Token>, request: Request, next: Next) -> Response {
    let sent = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.as_bytes().strip_prefix(b"Bearer "));
    if sent.is_some_and(|sent| same(sent, token.as_bytes())) {
        next.run(request).await
    } else {
        refusal(
            StatusCode::UNAUTHORIZED,
            "send the header `Authorization: Bearer <token>`; `scrapr serve` prints where the \
             token is kept",
        )
    }
}

async fn list_tools(State(server): State<Arc<Server>>) -> Json<Value> {
    Json(json!({"tools": server.tools()}))
}

async fn call_tool(
    State(server): State<Arc<Server>>,
    UrlPath(name): UrlPath<String>,
    body: Result<Json<Map<String, Value>>, JsonRejection>,
) -> Response {
    if !TOOL_NAMES.contains(&name.as_str()) {
        return refusal(
            StatusCode::NOT_FOUND,
            format!(
                "unknown tool `{name}` (this server has: {})",
                TOOL_NAMES.join(", ")
            ),
        );
    }
    let arguments = match body {
        Ok(Json(arguments)) => arguments,
        Err(e) => return refusal(e.status(), e.body_text()),
    };
    // A client that goes away drops this whole future, and the call with it.
    match server.call(&name, arguments, std::future::pending()).await {
        Ok(value) => Json(value).into_response(),
        Err(problem) => (StatusCode::BAD_REQUEST, Json(bad_arguments(&problem))).into_response(),
    }
}

fn router(server: Arc<Server>, token: Token) -> Router {
    Router::new()
        .route("/tools", get(list_tools))
        .route("/{tool}", post(call_tool))
        .with_state(server)
        .layer(from_fn_with_state(token, require_token))
}

/// Serve the API until Ctrl+C.
pub async fn run(g: &GlobalArgs, args: ServeArgs) -> Result<u8, CliError> {
    with_server(g, async |server, paths| {
        let token_file = paths.home.join("api-token");
        let token = std::fs::create_dir_all(&paths.home)
            .and_then(|()| load_token(&token_file))
            .map_err(|e| setup(format!("API token {}: {e}", token_file.display())))?;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", args.port))
            .await
            .map_err(|e| setup(format!("cannot listen on port {}: {e}", args.port)))?;
        let address = listener.local_addr().map_err(setup)?;
        eprintln!("scrapr API on http://{address} (Ctrl+C stops it)");
        eprintln!("Token: {}", token_file.display());
        tokio::select! {
            served = axum::serve(listener, router(Arc::new(server), token.into())) => {
                served.map_err(setup)
            }
            stop = tokio::signal::ctrl_c() => stop.map_err(setup),
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_token_is_made_once_and_never_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("api-token");
        let first = load_token(&path).unwrap();
        assert_eq!(first.len(), 64);
        assert_eq!(load_token(&path).unwrap(), first);
        std::fs::write(&path, "\n").unwrap();
        assert!(load_token(&path).is_err());
    }

    #[test]
    fn only_the_whole_token_matches() {
        assert!(same(b"abc", b"abc"));
        assert!(!same(b"abc", b"abd"));
        assert!(!same(b"abc", b"ab"));
        assert!(!same(b"abc", b""));
    }
}
