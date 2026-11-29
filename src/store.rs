//! The store: free books and audiobooks to add to the library.

mod archive;
mod gutenberg;
mod wikisource;

use std::{
    collections::HashMap,
    path::Path,
    sync::{Mutex, PoisonError},
    time::Duration,
};

use axum::{
    body::{Body, Bytes},
    http::{HeaderMap, Method, StatusCode, header, request::Parts},
};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use url::form_urlencoded;

use crate::{
    accounts::{User, new_id, now, now_ms},
    http::{AppError, AppState, Reply, json_body, json_reply, reply},
    library::{
        MAX_BOOK, MAX_COVER, NewBook, PendingFile, add_to_library, book_path, cache, cover_path, image_type,
        owned_books, owned_by_source, save_record, set_has_cover,
    },
    storage::Records,
    text::{field, field_or, strip},
};

pub use gutenberg::keep_catalog_fresh;

/// Languages the store can filter by.
const LANGS: [&str; 7] = ["en", "de", "fr", "es", "it", "ru", "ro"];
const PAGE_SIZE: usize = 25;
const MAX_PAGE: usize = 200;
const SEARCH_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_SEARCH_REPLY: usize = 2 * 1024 * 1024;
const CACHE_SECONDS: f64 = 6.0 * 3600.0;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SearchResult {
    pub books: Vec<Value>,
    pub more: bool,
}

/// Recent searches, until a restart. Times are in seconds.
#[derive(Default)]
pub struct Cache {
    results: Mutex<HashMap<String, (f64, SearchResult)>>,
}

impl Cache {
    pub fn get(&self, key: &str, now: f64) -> Option<SearchResult> {
        let results = self.results.lock().unwrap_or_else(PoisonError::into_inner);
        let (time, result) = results.get(key)?;
        (now - time < CACHE_SECONDS).then(|| result.clone())
    }

    pub fn insert(&self, key: String, result: &SearchResult, now: f64) {
        let mut results = self.results.lock().unwrap_or_else(PoisonError::into_inner);
        if results.len() > 500 {
            results.clear();
        }
        results.insert(key, (now, result.clone()));
    }
}

/// What the store remembers until a restart.
#[derive(Default)]
pub struct State {
    cache: Cache,
    outage: gutenberg::Outage,
    catalog: tokio::sync::Mutex<gutenberg::Catalog>,
}

// ---------- fetching ----------

#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    #[error("not found")]
    NotFound,
    #[error("{0}")]
    Failed(String),
}

impl FetchError {
    fn new(reason: impl std::fmt::Display) -> Self {
        FetchError::Failed(reason.to_string())
    }
}

impl From<reqwest::Error> for FetchError {
    fn from(e: reqwest::Error) -> Self {
        Self::new(e.without_url()) // the address can include what someone searched for
    }
}

impl From<std::io::Error> for FetchError {
    fn from(e: std::io::Error) -> Self {
        Self::new(e)
    }
}

impl From<tokio::time::error::Elapsed> for FetchError {
    fn from(_: tokio::time::error::Elapsed) -> Self {
        Self::new("no reply in time")
    }
}

/// A reply being read. The time limit is for each wait, not for the whole download.
struct Download {
    response: reqwest::Response,
    timeout: Duration,
}

async fn fetch(app: &AppState, url: &str, timeout: Duration) -> Result<Download, FetchError> {
    let request = app.client.get(url).header(header::USER_AGENT, "ContextReader/1.0 (self-hosted e-reader)");
    let response = tokio::time::timeout(timeout, request.send()).await??;
    match response.status() {
        StatusCode::NOT_FOUND => Err(FetchError::NotFound),
        status if !status.is_success() => Err(FetchError::new(status)),
        _ => Ok(Download { response, timeout }),
    }
}

impl Download {
    async fn chunk(&mut self) -> Result<Option<Bytes>, FetchError> {
        Ok(tokio::time::timeout(self.timeout, self.response.chunk()).await??)
    }

    /// The reply's first `limit` bytes.
    async fn read(mut self, limit: usize) -> Result<Vec<u8>, FetchError> {
        let mut data = Vec::new();
        while data.len() < limit
            && let Some(chunk) = self.chunk().await?
        {
            data.extend_from_slice(&chunk);
        }
        data.truncate(limit);
        Ok(data)
    }

    async fn json(self, limit: usize) -> Result<Value, FetchError> {
        serde_json::from_slice(&self.read(limit).await?).map_err(|_| FetchError::new("the reply isn't valid JSON"))
    }

    /// Save the reply as an EPUB, refusing anything too large or not a zip.
    async fn save_epub(mut self, path: &Path) -> Result<(), FetchError> {
        let mut file = tokio::fs::File::create(path).await?;
        let (mut total, mut start) = (0, Vec::new());
        while let Some(chunk) = self.chunk().await? {
            total += chunk.len() as u64;
            if total > MAX_BOOK {
                return Err(FetchError::new("the book is too large"));
            }
            if start.len() < 4 {
                start.extend(chunk.iter().take(4));
            }
            file.write_all(&chunk).await?;
        }
        file.flush().await?;
        if start.starts_with(b"PK\x03\x04") { Ok(()) } else { Err(FetchError::new("the reply isn't an EPUB")) }
    }
}

// ---------- routes ----------

pub async fn route(app: &AppState, user: &User, request: &Parts, body: Body, route: &[&str]) -> Reply {
    let headers = &request.headers;
    match (route, &request.method) {
        ([], &Method::GET) => search_books(app, user, request).await,
        (["audio"], &Method::GET) => search_audio(app, user, request).await,
        (["audio"], &Method::POST) => add_audio(app, user, headers, body).await,
        (["wikisource"], &Method::POST) => add_wikisource(app, user, headers, body).await,
        ([id], &Method::POST) => add_gutenberg(app, user, headers, body, gutenberg_id(id)?).await,
        ([id, "cover"], &Method::GET) => cover(app, gutenberg_id(id)?).await,
        _ => Err(AppError::not_found("not found")),
    }
}

fn gutenberg_id(id: &str) -> Result<u32, AppError> {
    let valid = (1..=7).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit());
    id.parse().ok().filter(|_| valid).ok_or_else(|| AppError::not_found("not found"))
}

fn bad_gateway(message: impl Into<String>) -> AppError {
    AppError::new(StatusCode::BAD_GATEWAY, message)
}

struct Query {
    q: String,
    lang: String,
    page: usize,
}

fn parse_query(request: &Parts) -> Result<Query, AppError> {
    let query = request.uri.query().unwrap_or_default();
    // like Python, use the first value that isn't empty
    let get = |name: &str| {
        let found = form_urlencoded::parse(query.as_bytes()).find(|(key, value)| key == name && !value.is_empty());
        found.map(|(_, value)| value.into_owned())
    };
    let q = strip(&get("q").unwrap_or_default()).chars().take(100).collect();
    let lang = get("lang").unwrap_or_default();
    let page = get("page").unwrap_or_else(|| "1".into());
    let page = Some(page).filter(|page| page.bytes().all(|b| b.is_ascii_digit())).and_then(|page| page.parse().ok());
    match page {
        Some(page @ 1..=MAX_PAGE) if lang.is_empty() || LANGS.contains(&lang.as_str()) => Ok(Query { q, lang, page }),
        _ => Err(AppError::bad_request("invalid store query")),
    }
}

/// Reply with a search's results, marking the books this account already has.
fn search_reply(app: &AppState, user: &User, mut result: SearchResult) -> Reply {
    let mine = owned_books(app, user.id())?;
    for book in &mut result.books {
        book["owned"] = mine.iter().any(|owned| owned["source"] == book["source"]).into();
    }
    Ok(json_reply(StatusCode::OK, &json!({"books": result.books, "more": result.more})))
}

async fn search_books(app: &AppState, user: &User, request: &Parts) -> Reply {
    let Query { q, lang, page } = parse_query(request)?;
    let mut result = gutenberg::search(app, &q, &lang, page).await.map_err(|e| {
        eprintln!("store search failed: {e}");
        bad_gateway("Project Gutenberg could not be reached. Try again in a moment.")
    })?;
    if !q.is_empty() && !lang.is_empty() && page == 1 {
        match wikisource::search(app, &q, &lang).await {
            Ok(found) => result.books.extend(found.books),
            Err(e) => eprintln!("wikisource search failed: {e}"), // Gutenberg's results still show
        }
    }
    search_reply(app, user, result)
}

async fn search_audio(app: &AppState, user: &User, request: &Parts) -> Reply {
    let Query { q, lang, page } = parse_query(request)?;
    let result = archive::search(app, &q, &lang, page).await.map_err(|e| {
        eprintln!("audiobook search failed: {e}");
        bad_gateway("The Internet Archive could not be reached. Try again in a moment.")
    })?;
    search_reply(app, user, result)
}

/// A store book to download, and what to save about it.
struct Import {
    source: String,
    filename: String,
    title: String,
    author: String,
    lang: String,
    /// The site's name, for error messages.
    site: &'static str,
}

/// Download a store book into this account's library, unless it's already there. Returns its record and whether
/// it's new.
async fn import(
    app: &AppState,
    user: &User,
    book: Import,
    download: impl AsyncFnOnce(&Path) -> Result<(), FetchError>,
) -> Result<(Value, bool), AppError> {
    if let Some(existing) = owned_by_source(app, user.id(), &book.source)? {
        return Ok((existing, false));
    }
    let file = PendingFile::new(book_path(app, &format!("{}.epub", new_id()?)));
    download(file.path()).await.map_err(|e| {
        eprintln!("store download failed: {}: {e}", book.source);
        bad_gateway(format!("This book could not be downloaded from {}.", book.site))
    })?;
    let cut = |text: &str| Value::from(text.chars().take(300).collect::<String>());
    let lang = if LANGS.contains(&book.lang.as_str()) { book.lang.as_str() } else { "" };
    let mut fields = Records::new();
    fields.insert("source".into(), book.source.into());
    fields.insert("title".into(), cut(&book.title));
    fields.insert("author".into(), cut(&book.author));
    fields.insert("language".into(), lang.into());
    let new = NewBook { owner: user.id().into(), filename: book.filename, path: file.path().into(), fields };
    let record = add_to_library(app, new)?;
    file.keep();
    Ok((record, true))
}

async fn add_wikisource(app: &AppState, user: &User, headers: &HeaderMap, body: Body) -> Reply {
    let fields = json_body(headers, body).await?;
    let (lang, page) = (field(&fields, "lang"), field(&fields, "page"));
    let page = strip(&page);
    if !LANGS.contains(&lang.as_str()) || !(1..=255).contains(&page.chars().count()) || page.contains('/') {
        return Err(AppError::bad_request("invalid Wikisource page"));
    }
    let book = Import {
        source: format!("wikisource:{lang}:{page}"),
        filename: "wikisource.epub".into(),
        title: field_or(&fields, "title", page),
        author: field(&fields, "author"),
        lang: lang.clone(),
        site: "Wikisource",
    };
    let download = async |path: &Path| wikisource::download(app, &lang, page, path).await;
    let (record, new) = import(app, user, book, download).await?;
    Ok(json_reply(if new { StatusCode::CREATED } else { StatusCode::OK }, &record))
}

async fn add_gutenberg(app: &AppState, user: &User, headers: &HeaderMap, body: Body, id: u32) -> Reply {
    let fields = json_body(headers, body).await?;
    let book = Import {
        source: format!("gutenberg:{id}"),
        filename: format!("pg{id}.epub"),
        title: field_or(&fields, "title", &format!("Gutenberg #{id}")),
        author: field(&fields, "author"),
        lang: field(&fields, "language"),
        site: "Project Gutenberg",
    };
    let download = async |path: &Path| gutenberg::download(app, id, path).await;
    let (mut record, new) = import(app, user, book, download).await?;
    if !new {
        return Ok(json_reply(StatusCode::OK, &record));
    }
    if let Ok(Some(cover)) = gutenberg::cover(app, id).await {
        let book_id = record["id"].as_str().unwrap_or_default().to_string();
        if save_cover(app, &book_id, &cover).await? {
            record["hasCover"] = true.into();
        }
    }
    Ok(json_reply(StatusCode::CREATED, &record))
}

/// Save a new book's cover. Returns false if the book was deleted meanwhile.
async fn save_cover(app: &AppState, id: &str, data: &[u8]) -> Result<bool, AppError> {
    let path = cover_path(app, id);
    let written = tokio::fs::write(&path, data).await;
    written.map_err(|e| AppError::Internal(format!("{}: {e}", path.display())))?;
    let saved = set_has_cover(app, id)?;
    if !saved {
        let _ = tokio::fs::remove_file(&path).await;
    }
    Ok(saved)
}

async fn cover(app: &AppState, id: u32) -> Reply {
    let Ok(Some(data)) = gutenberg::cover(app, id).await else {
        return Err(AppError::not_found("no cover"));
    };
    let mut response = reply(StatusCode::OK, "image/jpeg", data);
    cache(&mut response, "private, max-age=604800");
    Ok(response)
}

/// Save an audiobook's chapter list. Its audio isn't saved: that streams from the Archive.
async fn add_audio(app: &AppState, user: &User, headers: &HeaderMap, body: Body) -> Reply {
    let archive_id = field(&json_body(headers, body).await?, "id");
    if !archive::valid_id(&archive_id) {
        return Err(AppError::bad_request("invalid audiobook"));
    }
    let source = format!("archive:{archive_id}");
    if let Some(existing) = owned_by_source(app, user.id(), &source)? {
        return Ok(json_reply(StatusCode::OK, &existing));
    }
    let (tracks, info) = archive::tracks(app, &archive_id).await.map_err(|e| {
        eprintln!("audiobook failed: {archive_id}: {e}");
        bad_gateway("This audiobook could not be loaded from the Internet Archive.")
    })?;
    let cover = archive::cover(app, &archive_id).await.ok().filter(|data| image_type(data).is_some());

    let id = new_id()?;
    let file = PendingFile::new(cover_path(app, &id));
    if let Some(cover) = &cover {
        let written = tokio::fs::write(file.path(), cover).await;
        written.map_err(|e| AppError::Internal(format!("{}: {e}", file.path().display())))?;
    }
    let mut record = json!({
        "id": id, "owner": user.id(), "kind": "audio", "source": source, "archiveId": archive_id,
        "tracks": tracks, "added": now_ms(), "hasCover": cover.is_some(),
    });
    if let (Some(record), Value::Object(info)) = (record.as_object_mut(), info) {
        record.extend(info);
    }
    save_record(app, &id, &record)?;
    file.keep();
    Ok(json_reply(StatusCode::CREATED, &record))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Results recorded from server.py by tests/compat/record_python.py.
    pub fn python(name: &str) -> Value {
        let all: Value = serde_json::from_str(include_str!("../tests/fixtures/python/store.json")).unwrap();
        all[name].clone()
    }

    pub fn to_json(result: &SearchResult) -> Value {
        json!({"books": result.books, "more": result.more})
    }

    #[test]
    fn searches_are_cached_for_six_hours() {
        let cache = Cache::default();
        let result = SearchResult { books: vec![json!({"id": 1})], more: true };
        cache.insert("a".into(), &result, 1000.0);
        assert_eq!(cache.get("a", 1000.0 + 6.0 * 3600.0 - 0.1), Some(result));
        assert_eq!(cache.get("a", 1000.0 + 6.0 * 3600.0), None);
        assert_eq!(cache.get("b", 1000.0), None);
    }

    #[test]
    fn the_search_cache_is_bounded() {
        let cache = Cache::default();
        for i in 0..501 {
            cache.insert(i.to_string(), &SearchResult::default(), 0.0);
        }
        assert!(cache.get("0", 0.0).is_some(), "501 fit");
        cache.insert("one more".into(), &SearchResult::default(), 0.0);
        assert!(cache.get("0", 0.0).is_none(), "past the limit, it starts over");
        assert!(cache.get("one more", 0.0).is_some());
    }
}
