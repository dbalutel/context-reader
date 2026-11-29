//! Routes, replies shared by every route, and the frontend's files.

use std::{net::SocketAddr, path::Path, sync::Arc, time::UNIX_EPOCH};

use axum::{
    Router,
    body::{Body, Bytes},
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header, request::Parts},
    response::{IntoResponse, Response},
};
use percent_encoding::percent_decode_str;
use serde_json::{Value, json};

use crate::{
    accounts::{self, Throttle, User},
    claude::Claude,
    config::Config,
    library, lookup,
    passkeys::{self, Challenges},
    storage::{Records, StorageError, Store},
    store,
};

const MAX_JSON: usize = 64 * 1024;

/// Languages readers can translate into.
pub const TARGET_LANGS: [&str; 4] = ["en", "ru", "ro", "de"];

// Book content renders in blob: iframes that inherit this policy, so scripts inside
// EPUBs never run (foliate-js requires this; see its README "Security").
const CSP: &str = "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self' 'unsafe-inline' blob:; \
    img-src 'self' blob: data: https://archive.org https://*.archive.org; font-src 'self' blob: data:; \
    connect-src 'self' blob: data:; worker-src 'self' blob:; frame-src 'self' blob:; \
    media-src 'self' blob: data: https://archive.org https://*.archive.org; \
    object-src 'none'; base-uri 'self'; form-action 'none'; frame-ancestors 'self'";

pub type AppState = Arc<App>;

pub struct App {
    pub config: Config,
    pub store: Store,
    pub throttle: Throttle,
    pub challenges: Challenges,
    pub lookups: lookup::Cache,
    pub claude: Claude,
    pub free_books: store::State,
    /// For everything outside except Claude, which has its own timeouts.
    pub client: reqwest::Client,
}

impl App {
    pub fn new(config: Config) -> Result<AppState, reqwest::Error> {
        let claude = Claude::new(&config.urls.claude, &config.model, config.api_key.as_deref())?;
        Ok(Arc::new(App {
            store: Store::new(&config.data),
            throttle: Throttle::default(),
            challenges: Challenges::default(),
            lookups: lookup::Cache::default(),
            claude,
            free_books: store::State::default(),
            client: reqwest::Client::builder().build()?,
            config,
        }))
    }
}

/// A failed request, sent as `{"error": message}`.
#[derive(Debug)]
pub enum AppError {
    /// A status and message for the reader.
    Reply(StatusCode, String),
    /// Details for the log only.
    Internal(String),
}

impl AppError {
    pub fn new(status: StatusCode, message: impl Into<String>) -> Self {
        AppError::Reply(status, message.into())
    }

    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, message)
    }

    pub fn sign_in() -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "Sign in to continue.")
    }

    pub fn not_found(message: &str) -> Self {
        Self::new(StatusCode::NOT_FOUND, message)
    }

    pub fn method_not_allowed() -> Self {
        Self::new(StatusCode::METHOD_NOT_ALLOWED, "method not allowed")
    }
}

impl From<StorageError> for AppError {
    fn from(e: StorageError) -> Self {
        AppError::Internal(e.to_string())
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            AppError::Reply(status, message) => (status, message),
            AppError::Internal(details) => {
                eprintln!("request failed: {details}");
                (StatusCode::INTERNAL_SERVER_ERROR, "Something went wrong on the server. Try again.".into())
            }
        };
        json_reply(status, &json!({ "error": message }))
    }
}

pub type Reply = Result<Response, AppError>;

/// A reply with the headers every one of them has.
pub fn reply(status: StatusCode, content_type: &'static str, body: impl Into<Body>) -> Response {
    let mut response = Response::new(body.into());
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    headers.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    response
}

pub fn json_reply(status: StatusCode, value: &Value) -> Response {
    reply(status, "application/json", value.to_string())
}

/// The whole request body, if it's no larger than `limit` bytes.
pub async fn read_body(headers: &HeaderMap, body: Body, limit: usize) -> Result<Bytes, AppError> {
    let length = headers.get(header::CONTENT_LENGTH).and_then(|value| value.to_str().ok()?.parse::<u64>().ok());
    if length.is_some_and(|length| length > limit as u64) {
        return Err(AppError::bad_request("too large")); // without reading any of it
    }
    axum::body::to_bytes(body, limit).await.map_err(|_| AppError::bad_request("The request was interrupted."))
}

/// A JSON object from the request body; an empty body counts as `{}`.
pub async fn json_body(headers: &HeaderMap, body: Body) -> Result<Records, AppError> {
    let bytes = read_body(headers, body, MAX_JSON).await?;
    if bytes.is_empty() {
        return Ok(Records::new());
    }
    match serde_json::from_slice(&bytes) {
        Ok(Value::Object(fields)) => Ok(fields),
        Ok(_) => Err(AppError::bad_request("expected an object")),
        Err(_) => Err(AppError::bad_request("The request isn't valid JSON.")),
    }
}

pub fn router(app: AppState) -> Router {
    // One handler, because which error wins (404, 401 or 405) depends on the order dispatch() checks things in.
    Router::new().fallback(handle).with_state(app)
}

async fn handle(State(app): State<AppState>, ConnectInfo(peer): ConnectInfo<SocketAddr>, request: Request) -> Response {
    let cancellable = is_lookup(request.uri().path());
    let log_requests = app.config.log_requests.then(|| format!("{} {}", request.method(), request.uri()));
    let (parts, body) = request.into_parts();
    let work = async move { dispatch(&app, peer, &parts, body).await };
    // When the browser disconnects, this function is dropped. Lookups should stop then, but anything else, such as
    // adding a book, has to finish, so it runs in its own task.
    let result = if cancellable {
        work.await
    } else {
        tokio::spawn(work).await.unwrap_or_else(|e| Err(AppError::Internal(e.to_string())))
    };
    let response = result.unwrap_or_else(IntoResponse::into_response);
    if let Some(request) = log_requests {
        eprintln!("{} \"{request}\" {}", peer.ip(), response.status().as_u16());
    }
    response
}

fn is_lookup(path: &str) -> bool {
    path.split('/').filter(|segment| !segment.is_empty()).eq(["api", "lookup"])
}

async fn dispatch(app: &AppState, peer: SocketAddr, request: &Parts, body: Body) -> Reply {
    let path = request.uri.path();
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    let method = &request.method;
    if let ["api", "books", id, ..] = segments.as_slice()
        && !is_book_id(id)
    {
        return Err(AppError::not_found("no such book"));
    }
    let user = match segments.first() {
        Some(&"api") => accounts::session_user(app, &request.headers)?,
        _ => None,
    };
    match segments.as_slice() {
        ["api", "config"] if method == Method::GET => Ok(json_reply(
            StatusCode::OK,
            &json!({
                "ai": app.config.api_key.is_some(),
                "targets": TARGET_LANGS,
                "signups": app.config.signups,
                "passkeys": true,
            }),
        )),
        ["api", "auth", action] if method == Method::POST && action.starts_with("passkey-") => {
            passkeys::route(app, peer, &request.headers, body, action, user).await
        }
        ["api", "auth", action] if method == Method::GET || method == Method::POST => {
            accounts::route(app, peer, request, body, action, user).await
        }
        ["api", route @ ..] => {
            let user = user.ok_or_else(AppError::sign_in)?;
            signed_in(app, &user, request, body, route).await
        }
        _ if method == Method::GET || method == Method::HEAD => static_file(app, path, &request.headers).await,
        _ => Err(AppError::method_not_allowed()),
    }
}

async fn signed_in(app: &AppState, user: &User, request: &Parts, body: Body, route: &[&str]) -> Reply {
    match (route, &request.method) {
        (["books"], &Method::GET) => library::list(app, user),
        (["books"], &Method::POST) => library::upload(app, user, &request.headers, body).await,
        (["books", id], _) => library::book(app, user, request, body, id).await,
        (["books", id, "file"], _) => library::file(app, user, request, id).await,
        (["books", id, "cover"], _) => library::cover(app, user, request, body, id).await,
        (["store", route @ ..], _) => store::route(app, user, request, body, route).await,
        (["lookup"], &Method::POST) => lookup::route(app, &request.headers, body).await,
        _ => Err(AppError::not_found("not found")),
    }
}

fn is_book_id(id: &str) -> bool {
    id.len() == 16 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

async fn static_file(app: &AppState, path: &str, headers: &HeaderMap) -> Reply {
    let not_found = || AppError::not_found("not found");
    let decoded = percent_decode_str(path).decode_utf8_lossy();
    let name = match decoded.trim_start_matches('/') {
        "" => "index.html",
        name => name,
    };
    // Compare real paths, after following links and "..": nothing outside the public folder is ever opened.
    let public = tokio::fs::canonicalize(&app.config.public).await.map_err(|_| not_found())?;
    let file = tokio::fs::canonicalize(public.join(name)).await.map_err(|_| not_found())?;
    let info = tokio::fs::metadata(&file).await.map_err(|_| not_found())?;
    if !file.starts_with(&public) || !info.is_file() {
        return Err(not_found());
    }

    let modified = info.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).unwrap_or_default();
    let etag = format!("\"{:x}-{:x}\"", modified.as_nanos(), info.len());
    let mut response = if headers.get(header::IF_NONE_MATCH).is_some_and(|value| value == etag.as_str()) {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        let contents = tokio::fs::read(&file).await.map_err(|_| not_found())?;
        reply(StatusCode::OK, content_type(&file), contents)
    };
    let mut set = |name: HeaderName, value: &str| {
        if let Ok(value) = HeaderValue::from_str(value) {
            response.headers_mut().insert(name, value);
        }
    };
    set(header::ETAG, &etag);
    // private: Cloudflare would otherwise swap no-cache for its 4-hour default and keep old app versions around
    let rarely_changes = name.starts_with("vendor/") || name.starts_with("fonts/");
    set(header::CACHE_CONTROL, if rarely_changes { "public, max-age=604800" } else { "private, no-cache" });
    if file.extension().is_some_and(|e| e == "html") {
        set(header::CONTENT_SECURITY_POLICY, CSP);
    }
    if name == "sw.js" {
        set(HeaderName::from_static("service-worker-allowed"), "/");
    }
    Ok(response)
}

fn content_type(file: &Path) -> &'static str {
    let extension = file.extension().unwrap_or_default().to_string_lossy().to_lowercase();
    match extension.as_str() {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" => "application/json",
        "webmanifest" => "application/manifest+json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "txt" | "md" => "text/plain; charset=utf-8",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}
