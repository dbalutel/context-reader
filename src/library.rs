//! Each account's books: uploads, covers and reading progress.

use std::{
    path::{Path, PathBuf},
    sync::LazyLock,
};

use axum::{
    body::Body,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header, request::Parts},
    response::Response,
};
use http_body_util::BodyExt;
use percent_encoding::percent_decode;
use regex::Regex;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::io::ReaderStream;

use crate::{
    accounts::{User, new_id, now_ms},
    http::{AppError, AppState, Reply, json_body, json_reply, read_body, reply},
    storage::{JsonFile, Records},
    text::strip,
};

pub const MAX_BOOK: u64 = 100 * 1000 * 1000; // Cloudflare's free plan refuses larger uploads
pub const MAX_COVER: usize = 8 * 1024 * 1024;

/// A file that's deleted when this is dropped, unless it's kept. Dropping also covers cancelled requests.
pub struct PendingFile {
    path: PathBuf,
    keep: bool,
}

impl PendingFile {
    pub fn new(path: PathBuf) -> Self {
        PendingFile { path, keep: false }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn keep(mut self) {
        self.keep = true;
    }
}

impl Drop for PendingFile {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_file(&self.path); // it may not have been created yet
        }
    }
}

fn io_error(path: &Path) -> impl Fn(std::io::Error) -> AppError {
    move |e| AppError::Internal(format!("{}: {e}", path.display()))
}

pub fn book_path(app: &AppState, file: &str) -> PathBuf {
    app.config.data.join("books").join(file)
}

pub fn cover_path(app: &AppState, id: &str) -> PathBuf {
    app.config.data.join("covers").join(id)
}

/// A book whose file is already saved as `books/<id><extension>`.
pub struct NewBook {
    pub owner: String,
    pub filename: String,
    pub path: PathBuf,
    /// Added to the record, replacing its defaults.
    pub fields: Records,
}

/// Add a saved book to the library and return its record.
pub fn add_to_library(app: &AppState, book: NewBook) -> Result<Value, AppError> {
    let size = std::fs::metadata(&book.path).map_err(io_error(&book.path))?.len();
    let file = book.path.file_name().unwrap_or_default().to_string_lossy();
    let id = file.split('.').next().unwrap_or_default().to_string();
    let title = book.filename.rsplit_once('.').map_or(book.filename.as_str(), |(title, _)| title);
    let mut record = json!({
        "id": id, "owner": book.owner, "filename": book.filename, "file": file, "size": size,
        "added": now_ms(), "title": title, "author": "", "hasCover": false,
    });
    if let Some(record) = record.as_object_mut() {
        record.extend(book.fields);
    }
    save_record(app, &id, &record)?;
    Ok(record)
}

pub fn save_record(app: &AppState, id: &str, record: &Value) -> Result<(), AppError> {
    app.store.update(|tx| {
        tx.edit(JsonFile::Library)?.insert(id.into(), record.clone());
        Ok(())
    })
}

/// All of an account's books, oldest first.
pub fn owned_books(app: &AppState, user_id: &str) -> Result<Vec<Value>, AppError> {
    let library = app.store.read(JsonFile::Library)?;
    Ok(library.into_iter().map(|(_, book)| book).filter(|book| book["owner"] == user_id).collect())
}

/// This account's copy of a store book, if it has one.
pub fn owned_by_source(app: &AppState, user_id: &str, source: &str) -> Result<Option<Value>, AppError> {
    Ok(owned_books(app, user_id)?.into_iter().find(|book| book["source"] == source))
}

/// Mark that a book has a cover. Returns false if the book has been deleted.
pub fn set_has_cover(app: &AppState, id: &str) -> Result<bool, AppError> {
    app.store.update(|tx| {
        if !tx.read(JsonFile::Library)?.contains_key(id) {
            return Ok(false);
        }
        if let Some(book) = tx.edit(JsonFile::Library)?.get_mut(id).and_then(Value::as_object_mut) {
            book.insert("hasCover".into(), true.into());
        }
        Ok(true)
    })
}

/// Only known fields of the right type. Everything else in a request to change a book is ignored.
pub fn clean_patch(fields: &Records) -> Records {
    let mut cleaned = Records::new();
    let mut copy = |names: &[&str], allowed: fn(&Value) -> bool| {
        for &name in names {
            match fields.get(name) {
                Some(Value::String(text)) if allowed(&fields[name]) => {
                    cleaned.insert(name.into(), text.chars().take(2000).collect::<String>().into());
                }
                Some(value) if value.is_null() || allowed(value) => {
                    cleaned.insert(name.into(), value.clone());
                }
                _ => {}
            }
        }
    };
    // in server.py's order, since it's also the order new fields are saved in
    copy(&["title", "author", "language", "sourceLang", "targetLang", "cfi"], Value::is_string);
    copy(&["fraction", "lastOpened"], Value::is_number);
    copy(&["hasCover"], Value::is_boolean);
    copy(&["track"], |value| value.is_i64() || value.is_u64()); // audiobooks: the chapter's index
    copy(&["position"], Value::is_number); // and the seconds into it
    cleaned
}

/// The type to serve a cover as, or `None` if it isn't an accepted image.
pub fn image_type(data: &[u8]) -> Option<&'static str> {
    match data {
        [0x89, b'P', b'N', b'G', ..] => Some("image/png"),
        [b'R', b'I', b'F', b'F', ..] => Some("image/webp"),
        [0xff, 0xd8, ..] | [b'G', b'I', b'F', b'8', ..] => Some("image/jpeg"),
        _ => None,
    }
}

// ---------- routes ----------

fn no_such_book() -> AppError {
    AppError::not_found("no such book")
}

/// This account's book. Someone else's book looks the same as a missing one.
fn own<'a>(library: &'a Records, user: &User, id: &str) -> Result<&'a Value, AppError> {
    library.get(id).filter(|book| book["owner"] == user.id()).ok_or_else(no_such_book)
}

pub fn list(app: &AppState, user: &User) -> Reply {
    let mut books = owned_books(app, user.id())?;
    let last_used = |book: &Value| {
        let time = |name| book[name].as_f64();
        time("lastOpened").filter(|&opened| opened != 0.0).or(time("added")).unwrap_or(0.0)
    };
    books.sort_by(|a, b| last_used(b).total_cmp(&last_used(a)));
    Ok(json_reply(StatusCode::OK, &books.into()))
}

pub async fn upload(app: &AppState, user: &User, headers: &HeaderMap, mut body: Body) -> Reply {
    static EXTENSION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(?:\.fb2\.zip|\.(?:epub|mobi|azw3?|kf8|prc|fb2|fbz|cbz|pdf|txt|html?))$")
            .expect("a valid pattern")
    });
    let header = |name| headers.get(name).map(HeaderValue::as_bytes).unwrap_or_default();
    let name = percent_decode(header("x-filename")).decode_utf8_lossy().replace(['/', '\\'], "_");
    let name: String = strip(&name).chars().take(200).collect();
    let Some(extension) = EXTENSION.find(&name) else {
        return Err(AppError::new(StatusCode::UNSUPPORTED_MEDIA_TYPE, "This file type is not supported."));
    };
    let length = std::str::from_utf8(header("content-length")).ok().and_then(|length| length.parse::<u64>().ok());
    let length = length
        .filter(|length| (1..=MAX_BOOK).contains(length))
        .ok_or_else(|| AppError::new(StatusCode::PAYLOAD_TOO_LARGE, "Books must be smaller than 100 MB."))?;

    let id = new_id()?;
    let part = PendingFile::new(book_path(app, &format!("{id}.part")));
    let failed = io_error(part.path());
    let mut file = tokio::fs::File::create(part.path()).await.map_err(&failed)?;
    let mut received = 0;
    while let Some(Ok(frame)) = body.frame().await {
        if let Some(data) = frame.data_ref() {
            received += data.len() as u64;
            file.write_all(data).await.map_err(&failed)?;
        }
    }
    file.flush().await.map_err(&failed)?;
    if received != length {
        return Err(AppError::bad_request("The upload was interrupted."));
    }
    let saved = PendingFile::new(book_path(app, &format!("{id}{}", extension.as_str().to_lowercase())));
    tokio::fs::rename(part.path(), saved.path()).await.map_err(&failed)?;

    let mut fields = Records::new();
    fields.insert("title".into(), name[..extension.start()].into());
    let book = NewBook { owner: user.id().into(), path: saved.path().into(), filename: name.clone(), fields };
    let record = add_to_library(app, book)?;
    saved.keep();
    Ok(json_reply(StatusCode::CREATED, &record))
}

pub async fn book(app: &AppState, user: &User, request: &Parts, body: Body, id: &str) -> Reply {
    let record = own(&app.store.read(JsonFile::Library)?, user, id)?.clone();
    match request.method {
        Method::GET => Ok(json_reply(StatusCode::OK, &record)),
        Method::PATCH => {
            // read the request before taking the lock, then check the book is still there
            let changes = clean_patch(&json_body(&request.headers, body).await?);
            let record = app.store.update(|tx| {
                own(tx.read(JsonFile::Library)?, user, id)?;
                let book = tx.edit(JsonFile::Library)?.get_mut(id).ok_or_else(no_such_book)?;
                book.as_object_mut().ok_or_else(no_such_book)?.extend(changes);
                Ok::<_, AppError>(book.clone())
            })?;
            Ok(json_reply(StatusCode::OK, &record))
        }
        Method::DELETE => {
            app.store.update(|tx| {
                own(tx.read(JsonFile::Library)?, user, id)?;
                tx.edit(JsonFile::Library)?.shift_remove(id);
                Ok::<_, AppError>(())
            })?;
            // audiobooks have no file, and not every book has a cover
            if let Some(file) = record["file"].as_str() {
                let _ = tokio::fs::remove_file(book_path(app, file)).await;
            }
            let _ = tokio::fs::remove_file(cover_path(app, id)).await;
            Ok(reply(StatusCode::NO_CONTENT, "application/json", Body::empty()))
        }
        _ => Err(AppError::method_not_allowed()),
    }
}

pub async fn file(app: &AppState, user: &User, request: &Parts, id: &str) -> Reply {
    let record = own(&app.store.read(JsonFile::Library)?, user, id)?.clone();
    if request.method != Method::GET && request.method != Method::HEAD {
        return Err(AppError::method_not_allowed());
    }
    let not_found = || AppError::not_found("not found");
    let path = book_path(app, record["file"].as_str().ok_or_else(not_found)?);
    let file = tokio::fs::File::open(&path).await.map_err(|_| not_found())?;
    let info = file.metadata().await.map_err(|_| not_found())?;
    if !info.is_file() {
        return Err(not_found());
    }
    // never more than the promised length, even if the file grows
    let contents = Body::from_stream(ReaderStream::with_capacity(file.take(info.len()), 64 * 1024));
    let mut response = reply(StatusCode::OK, "application/octet-stream", contents);
    response.headers_mut().insert(header::CONTENT_LENGTH, info.len().into());
    cache(&mut response, "private, max-age=31536000, immutable");
    Ok(response)
}

pub async fn cover(app: &AppState, user: &User, request: &Parts, body: Body, id: &str) -> Reply {
    own(&app.store.read(JsonFile::Library)?, user, id)?;
    let path = cover_path(app, id);
    match request.method {
        Method::PUT => {
            let data = read_body(&request.headers, body, MAX_COVER).await?;
            if image_type(&data).is_none() {
                let message = "Covers must be JPEG, PNG, WebP or GIF.";
                return Err(AppError::new(StatusCode::UNSUPPORTED_MEDIA_TYPE, message));
            }
            tokio::fs::write(&path, &data).await.map_err(io_error(&path))?;
            if !set_has_cover(app, id)? {
                let _ = tokio::fs::remove_file(&path).await; // the book was deleted meanwhile
            }
            Ok(reply(StatusCode::NO_CONTENT, "application/json", Body::empty()))
        }
        Method::GET | Method::HEAD => {
            let data = tokio::fs::read(&path).await.map_err(|_| AppError::not_found("not found"))?;
            let mut response = reply(StatusCode::OK, image_type(&data).unwrap_or("image/jpeg"), data);
            cache(&mut response, "private, no-cache");
            Ok(response)
        }
        _ => Err(AppError::method_not_allowed()),
    }
}

pub fn cache(response: &mut Response, rule: &'static str) {
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static(rule));
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn patch(text: &str) -> String {
        let fields: Records = serde_json::from_str(text).unwrap();
        Value::Object(clean_patch(&fields)).to_string()
    }

    #[test]
    fn patch_types_match_python() {
        // (request, server.py's clean_patch)
        for (request, cleaned) in [
            (
                r#"{"title":"a","author":null,"track":3,"fraction":0.5,"hasCover":true,"lastOpened":5}"#,
                r#"{"title":"a","author":null,"fraction":0.5,"lastOpened":5,"hasCover":true,"track":3}"#,
            ),
            (
                r#"{"title":5,"track":1.0,"fraction":true,"hasCover":1,"position":"9","cfi":["x"],"lastOpened":{}}"#,
                "{}",
            ),
            (r#"{"track":true,"position":false,"track2":1,"owner":"x","file":"y","id":"z"}"#, "{}"),
            (
                r#"{"track":null,"hasCover":null,"fraction":1e3,"position":-0.0}"#,
                r#"{"fraction":1000.0,"hasCover":null,"track":null,"position":-0.0}"#,
            ),
            (r#"{"track":1e3,"fraction":7}"#, r#"{"fraction":7}"#),
        ] {
            assert_eq!(patch(request), cleaned, "{request}");
        }
    }

    #[test]
    fn truncates_characters_not_bytes() {
        let request = json!({"title": "я".repeat(2001)}).to_string();
        assert_eq!(patch(&request), json!({"title": "я".repeat(2000)}).to_string());
    }

    #[test]
    fn image_types() {
        for (data, expected) in [
            (&b"\xff\xd8\xff"[..], Some("image/jpeg")),
            (b"\x89PNG\r\n", Some("image/png")),
            (b"RIFF....WEBP", Some("image/webp")),
            (b"GIF89a", Some("image/jpeg")), // what server.py sends for GIFs
            (b"<svg/>", None),
            (b"\xff", None),
            (b"", None),
        ] {
            assert_eq!(image_type(data), expected, "{data:?}");
        }
    }
}
