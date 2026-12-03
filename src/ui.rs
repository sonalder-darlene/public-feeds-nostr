//! The settings page: a small web server on this computer only, which shows `ui.html` and reads and saves
//! `config.json` for it.
//!
//! It listens on 127.0.0.1, so it cannot be reached from another machine. A page of another website open in the
//! same browser could still try to send requests here, so every request must name this server as its Host
//! (which stops DNS rebinding) and a request that changes something must come from this page (Origin) and be
//! JSON (which a plain web form cannot send).

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, HOST, ORIGIN, REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use tokio::net::TcpListener;

use crate::bot::App;
use crate::config::{read_config, starter_account, starter_config, write_config};

const PAGE: &str = include_str!("ui.html");
/// The page's own script and style only; nothing from elsewhere, no framing.
const PAGE_POLICY: &str = "default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";
const MAX_BODY: usize = 200_000;

#[derive(Debug, Clone)]
struct Ui {
    app: Arc<App>,
    /// The only names this server answers to.
    hosts: Arc<[String; 2]>,
}

/// Serves the settings page on `listener`, which must be bound to 127.0.0.1.
///
/// # Errors
/// When the listener stops working.
pub async fn serve(app: Arc<App>, listener: TcpListener) -> std::io::Result<()> {
    let port = listener.local_addr()?.port();
    axum::serve(listener, router(app, port)).await
}

fn router(app: Arc<App>, port: u16) -> Router {
    let ui = Ui { app, hosts: Arc::new([format!("127.0.0.1:{port}"), format!("localhost:{port}")]) };
    Router::new()
        .route("/", get(page))
        .route("/api/config", get(config).post(save_config))
        .route("/api/status", get(status))
        .route("/api/run", post(run))
        .fallback(|| async { refusal(StatusCode::NOT_FOUND, "not found") })
        .layer(DefaultBodyLimit::max(MAX_BODY))
        .layer(middleware::from_fn_with_state(ui.clone(), guard))
        .with_state(ui)
}

fn refusal(code: StatusCode, reason: &str) -> Response {
    (code, Json(json!({ "error": reason }))).into_response()
}

/// Lets through only what this page itself sends, and marks every answer as not to be kept or reused.
async fn guard(State(ui): State<Ui>, request: Request, next: Next) -> Response {
    // Copied out: the request itself moves on to the page's handlers.
    let (host, origin, content_type) = {
        let header = |name| request.headers().get(name).and_then(|value| value.to_str().ok()).map(str::to_owned);
        (header(HOST), header(ORIGIN), header(CONTENT_TYPE))
    };
    let changes_something = request.method() == Method::POST;
    let mut response = if !host.is_some_and(|host| ui.hosts.contains(&host)) {
        refusal(StatusCode::FORBIDDEN, "open this page as http://127.0.0.1 on the computer the bot runs on")
    } else if changes_something && !is_from_page(&ui, origin.as_deref(), content_type.as_deref()) {
        refusal(StatusCode::FORBIDDEN, "refused: not sent by the settings page")
    } else {
        next.run(request).await
    };
    let headers = response.headers_mut();
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    response
}

/// Whether a request that changes something was sent by the settings page: from this origin, and as JSON.
fn is_from_page(ui: &Ui, origin: Option<&str>, content_type: Option<&str>) -> bool {
    let from_here =
        origin.is_none_or(|origin| ui.hosts.iter().any(|host| origin.strip_prefix("http://") == Some(host.as_str())));
    let is_json = content_type.is_some_and(|kind| kind == "application/json" || kind.starts_with("application/json;"));
    from_here && is_json
}

async fn page() -> Response {
    ([(CONTENT_TYPE, "text/html; charset=utf-8"), (CONTENT_SECURITY_POLICY, PAGE_POLICY)], PAGE).into_response()
}

async fn config(State(ui): State<Ui>) -> Json<Value> {
    Json(match read_config(&ui.app.paths.config) {
        Ok(config) => json!({
            "isNew": config.is_none(),
            "config": config.unwrap_or_else(starter_config),
            "starterAccount": starter_account(),
        }),
        Err(error) => json!({
            "config": starter_config(),
            "starterAccount": starter_account(),
            "problem": format!("config.json could not be used: {error:#}. Saving here replaces it."),
        }),
    })
}

async fn save_config(State(ui): State<Ui>, body: Result<Bytes, BytesRejection>) -> Response {
    let Ok(body) = body else {
        return refusal(StatusCode::BAD_REQUEST, "too much data");
    };
    let raw: Value = match serde_json::from_slice(&body) {
        Ok(raw) => raw,
        Err(_) if body.is_empty() => json!({}),
        Err(_) => return refusal(StatusCode::BAD_REQUEST, "not valid JSON"),
    };
    match write_config(&ui.app.paths.config, &raw) {
        Ok(config) => Json(json!({ "config": config })).into_response(),
        Err(error) => refusal(StatusCode::BAD_REQUEST, &format!("{error:#}")),
    }
}

async fn status(State(ui): State<Ui>) -> Response {
    Json(ui.app.report()).into_response()
}

async fn run(State(ui): State<Ui>) -> Json<Value> {
    ui.app.request_run();
    Json(json!({ "ok": true }))
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpStream;

    use super::*;
    use crate::test_dir;

    /// A running settings page with its own folder.
    struct Server {
        port: u16,
        app: Arc<App>,
        config: PathBuf,
    }

    struct Answer {
        status: u16,
        head: String,
        body: String,
    }

    impl Answer {
        fn json(&self) -> Value {
            serde_json::from_str(&self.body).expect("a JSON answer")
        }
    }

    async fn start(name: &str) -> Server {
        let app = Arc::new(App::new(&test_dir(name), false));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
        let port = listener.local_addr().expect("bound").port();
        tokio::spawn(serve(Arc::clone(&app), listener));
        Server { port, config: app.paths.config.clone(), app }
    }

    impl Server {
        /// A request written by hand, for full control of its headers. `headers`: lines after the request line;
        /// a Host naming this server is added unless one is given.
        async fn call(&self, method: &str, path: &str, headers: &[&str], body: &str) -> Answer {
            let mut request =
                format!("{method} {path} HTTP/1.1\r\nConnection: close\r\nContent-Length: {}\r\n", body.len());
            if !headers.iter().any(|line| line.to_ascii_lowercase().starts_with("host:")) {
                request.push_str(&format!("Host: 127.0.0.1:{}\r\n", self.port));
            }
            for line in headers {
                request.push_str(line);
                request.push_str("\r\n");
            }
            request.push_str("\r\n");
            request.push_str(body);

            let mut stream = TcpStream::connect(("127.0.0.1", self.port)).await.expect("the server answers");
            stream.write_all(request.as_bytes()).await.expect("sent");
            let mut answer = String::new();
            stream.read_to_string(&mut answer).await.expect("an answer");
            let (head, body) = answer.split_once("\r\n\r\n").expect("a head and a body");
            let status = head.split(' ').nth(1).and_then(|code| code.parse().ok()).expect("a status code");
            Answer { status, head: head.to_ascii_lowercase(), body: body.to_owned() }
        }

        async fn get(&self, path: &str) -> Answer {
            self.call("GET", path, &[], "").await
        }

        async fn post(&self, path: &str, data: &Value, headers: &[&str]) -> Answer {
            let mut lines = vec!["Content-Type: application/json"];
            lines.extend(headers);
            self.call("POST", path, &lines, &data.to_string()).await
        }
    }

    #[tokio::test]
    async fn the_page_is_served_with_a_policy_that_blocks_outside_scripts_and_framing() {
        let server = start("ui-page").await;
        let answer = server.get("/").await;
        assert_eq!(answer.status, 200);
        assert!(answer.head.contains("content-type: text/html"));
        assert!(answer.head.contains("default-src 'none'") && answer.head.contains("frame-ancestors 'none'"));
        assert!(
            answer.head.contains("cache-control: no-store") && answer.head.contains("x-content-type-options: nosniff")
        );
        assert!(answer.body.contains("<title>public-feeds-nostr settings</title>"));
    }

    #[tokio::test]
    async fn before_any_file_exists_the_page_gets_starter_settings() {
        let server = start("ui-starter").await;
        let data = server.get("/api/config").await.json();
        assert_eq!(data["isNew"], true);
        assert_eq!(data["config"]["everyMinutes"], 60);
        assert_eq!(data["starterAccount"]["notes"], true);
        assert_eq!(data["starterAccount"]["dmTo"], json!([]));
    }

    #[tokio::test]
    async fn saving_checks_the_settings_writes_the_file_and_returns_what_was_saved() {
        let server = start("ui-save").await;
        let sent = json!({ "relays": "wss://relay.example.com", "everyMinutes": "120", "accounts": [{ "name": "Some Org", "only": "News" }] });
        let answer = server.post("/api/config", &sent, &[]).await;
        assert_eq!(answer.status, 200);
        let saved = answer.json()["config"].clone();
        assert_eq!(saved["accounts"][0]["name"], "Some_Org");
        assert_eq!(saved["accounts"][0]["only"], json!(["news"]));
        let on_disk: Value = serde_json::from_str(&fs::read_to_string(&server.config).expect("written")).expect("JSON");
        assert_eq!(on_disk, saved);
        let read = server.get("/api/config").await.json();
        assert_eq!(read["config"], saved);
        assert_eq!(read["isNew"], false);
    }

    #[tokio::test]
    async fn settings_that_cannot_work_are_refused_and_the_file_is_left_alone() {
        let server = start("ui-refuse").await;
        let good = json!({ "relays": "wss://relay.example.com", "accounts": [] });
        assert_eq!(server.post("/api/config", &good, &[]).await.status, 200);
        let before = fs::read_to_string(&server.config).expect("written");

        let answer = server.post("/api/config", &json!({ "relays": "", "accounts": [] }), &[]).await;
        assert_eq!(answer.status, 400);
        assert!(answer.json()["error"].as_str().expect("a reason").contains("at least one relay"));
        let answer = server.call("POST", "/api/config", &["Content-Type: application/json"], "{ nope").await;
        assert_eq!((answer.status, answer.json()["error"].as_str()), (400, Some("not valid JSON")));
        assert_eq!(fs::read_to_string(&server.config).expect("still there"), before);
    }

    #[tokio::test]
    async fn a_broken_file_is_reported_not_hidden() {
        let server = start("ui-broken").await;
        fs::write(&server.config, "{ nope").expect("writable");
        let data = server.get("/api/config").await.json();
        let problem = data["problem"].as_str().expect("a problem");
        assert!(problem.contains("could not be used") && problem.contains("not valid JSON"));
        assert_eq!(data["config"]["everyMinutes"], 60);
    }

    #[tokio::test]
    async fn check_now_reaches_the_bot_and_the_status_is_served() {
        let server = start("ui-run").await;
        assert_eq!(server.post("/api/run", &json!({}), &[]).await.status, 200);
        assert!(server.app.take_run_request());
        assert!(!server.app.take_run_request());
        let status = server.get("/api/status").await.json();
        assert_eq!(status["phase"], "starting");
        assert_eq!(status["mirrors"], json!({}));
    }

    #[tokio::test]
    async fn requests_under_another_host_name_are_refused() {
        // What DNS rebinding looks like from here.
        let server = start("ui-host").await;
        let evil = format!("Host: evil.example.com:{}", server.port);
        assert_eq!(server.call("GET", "/api/config", &[&evil], "").await.status, 403);
        assert_eq!(server.call("GET", "/", &["Host: evil.example.com"], "").await.status, 403);
        let local = format!("Host: localhost:{}", server.port);
        assert_eq!(server.call("GET", "/api/status", &[&local], "").await.status, 200);
    }

    #[tokio::test]
    async fn changes_sent_by_another_website_are_refused() {
        let server = start("ui-origin").await;
        let good = json!({ "relays": "wss://relay.example.com", "accounts": [] });
        let evil = "Origin: https://evil.example.com";
        assert_eq!(server.post("/api/config", &good, &[evil]).await.status, 403);
        assert_eq!(server.post("/api/run", &json!({}), &[evil]).await.status, 403);
        // What a plain web form can send without the browser asking first: not JSON.
        assert_eq!(
            server.call("POST", "/api/config", &["Content-Type: text/plain"], &good.to_string()).await.status,
            403
        );
        assert_eq!(server.call("POST", "/api/run", &[], "").await.status, 403);
        assert!(!server.config.exists());
        assert!(!server.app.take_run_request());

        let here = format!("Origin: http://127.0.0.1:{}", server.port);
        assert_eq!(server.post("/api/config", &good, &[&here]).await.status, 200);
        assert!(server.config.exists());
    }

    #[tokio::test]
    async fn unknown_addresses_and_oversized_bodies_do_no_harm() {
        let server = start("ui-misc").await;
        assert_eq!(server.get("/secret.key").await.status, 404);
        assert_eq!(server.get("/../secret.key").await.status, 404);
        let huge = json!({ "relays": "wss://relay.example.com", "junk": "x".repeat(300_000) });
        let answer = server.post("/api/config", &huge, &[]).await;
        assert_eq!((answer.status, answer.json()["error"].as_str()), (400, Some("too much data")));
        assert!(!server.config.exists());
    }
}
