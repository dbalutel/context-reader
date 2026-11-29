//! Project Gutenberg, and its mirror for when the main site is down.

use std::{
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::{Duration, SystemTime},
};

use regex::Regex;
use roxmltree::Node;
use serde_json::json;

use super::{Download, FetchError, MAX_COVER, MAX_SEARCH_REPLY, PAGE_SIZE, SEARCH_TIMEOUT, SearchResult, fetch, now};
use crate::{
    http::AppState,
    lookup::form,
    text::{casefold, is_space, strip},
};

const ATOM: &str = "http://www.w3.org/2005/Atom";
const OUTAGE_SECONDS: f64 = 600.0;
const CATALOG_AGE: Duration = Duration::from_secs(7 * 86400);
const CATALOG_CHECK: Duration = Duration::from_secs(6 * 3600);
const MAX_CATALOG: usize = 64 * 1024 * 1024;

/// A text in the mirror's catalog.
pub struct Row {
    id: u64,
    title: String,
    langs: Vec<String>,
    author: String,
    /// The title and all authors, case folded.
    search: String,
}

/// The catalog as last read, and when its file was written.
#[derive(Default)]
pub struct Catalog {
    modified: Option<SystemTime>,
    rows: Arc<Vec<Row>>,
}

/// When gutenberg.org's search fails, skip it for a while. Times are in seconds.
#[derive(Default)]
pub struct Outage {
    until: Mutex<f64>,
}

impl Outage {
    pub fn active(&self, now: f64) -> bool {
        now < *self.until.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn start(&self, now: f64) {
        *self.until.lock().unwrap_or_else(PoisonError::into_inner) = now + OUTAGE_SECONDS;
    }
}

fn language_code(name: &str) -> Option<&'static str> {
    Some(match name {
        "English" => "en",
        "German" => "de",
        "French" => "fr",
        "Spanish" => "es",
        "Italian" => "it",
        "Russian" => "ru",
        "Romanian" => "ro",
        "Portuguese" => "pt",
        "Dutch" => "nl",
        "Latin" => "la",
        "Finnish" => "fi",
        _ => return None,
    })
}

/// GET a file from gutenberg.org, or from its mirror when the main site is down or unreachable. A missing file
/// isn't looked for on the mirror, which has the same ones.
async fn get(app: &AppState, path: &str, timeout: Duration) -> Result<Download, FetchError> {
    match fetch(app, &format!("{}{path}", app.config.urls.gutenberg), timeout).await {
        Err(FetchError::Failed(_)) => fetch(app, &format!("{}{path}", app.config.urls.gutenberg_mirror), timeout).await,
        result => result,
    }
}

// ---------- search ----------

pub async fn search(app: &AppState, q: &str, lang: &str, page: usize) -> Result<SearchResult, FetchError> {
    let state = &app.free_books;
    let key = format!("gutenberg\0{}\0{lang}\0{page}", casefold(q));
    if let Some(result) = state.cache.get(&key, now()) {
        return Ok(result);
    }
    if !state.outage.active(now()) {
        match search_site(app, q, lang, page).await {
            Ok(result) => {
                state.cache.insert(key, &result, now());
                return Ok(result);
            }
            Err(e) => {
                // down for maintenance, unreachable, or a broken reply
                eprintln!("gutenberg.org search failed, using the mirror catalog: {e}");
                state.outage.start(now());
            }
        }
    }
    // not cached: gutenberg.org's own search is better once it's back
    let rows = catalog(app).await?;
    let (q, lang) = (q.to_string(), lang.to_string());
    let search = move || search_catalog(&rows, &q, &lang, page);
    tokio::task::spawn_blocking(search).await.map_err(FetchError::new)
}

async fn search_site(app: &AppState, q: &str, lang: &str, page: usize) -> Result<SearchResult, FetchError> {
    let language = if lang.is_empty() { String::new() } else { format!("l.{lang}") };
    let query: Vec<&str> = [q, &language].into_iter().filter(|part| !part.is_empty()).collect();
    let start = (1 + PAGE_SIZE * (page - 1)).to_string();
    let query = form(&[("query", &query.join(" ")), ("sort_order", "downloads"), ("start_index", &start)]);
    let url = format!("{}/ebooks/search.opds/?{query}", app.config.urls.gutenberg);
    let reply = fetch(app, &url, SEARCH_TIMEOUT).await?.read(MAX_SEARCH_REPLY).await?;
    parse_opds(&reply, lang).map_err(FetchError::new)
}

fn children<'a, 'input>(node: Node<'a, 'input>, name: &'static str) -> impl Iterator<Item = Node<'a, 'input>> {
    node.children().filter(move |child| child.has_tag_name((ATOM, name)))
}

fn parse_opds(xml: &[u8], lang: &str) -> Result<SearchResult, String> {
    static ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"/ebooks/(\d+)\.opds$").expect("a valid pattern"));
    static LANGUAGE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s*\(([A-Za-z]+)\)$").expect("a valid pattern"));
    let xml = std::str::from_utf8(xml).map_err(|_| "the reply isn't UTF-8")?;
    let document = roxmltree::Document::parse(xml).map_err(|_| "the reply isn't valid XML")?;
    let mut books = Vec::new();
    for entry in children(document.root_element(), "entry") {
        let text = |name| children(entry, name).next().and_then(|node| node.text()).unwrap_or_default();
        let id = ID.captures(text("id")).and_then(|found| found[1].parse::<u64>().ok());
        let Some(id) = id else {
            continue; // author and subject links mixed into search results
        };
        let mut title = strip(text("title"));
        // Gutenberg marks only non-English titles with "(Language)"
        let mut language = if lang.is_empty() { "en" } else { lang };
        if let Some(suffix) = LANGUAGE.captures(title)
            && let Some(code) = language_code(&suffix[1])
        {
            language = code;
            title = &title[..title.len() - suffix[0].len()];
        }
        books.push(json!({
            "id": id, "source": format!("gutenberg:{id}"), "title": title, "language": language,
            "author": strip(text("content")),
        }));
    }
    let more = children(document.root_element(), "link").any(|link| link.attribute("rel") == Some("next"));
    Ok(SearchResult { books, more })
}

// ---------- the mirror's catalog ----------

fn catalog_path(app: &AppState) -> PathBuf {
    app.config.data.join("pg_catalog.csv.gz")
}

/// Whether to download the catalog again. `age` is `None` if there isn't one.
fn is_stale(age: Option<Duration>) -> bool {
    age.is_none_or(|age| age >= CATALOG_AGE)
}

/// Download the catalog when it's missing or a week old. It's 5.6 MB and the mirror can be slow, so never mid-search.
async fn refresh_catalog(app: &AppState) -> Result<(), FetchError> {
    let path = catalog_path(app);
    let modified = tokio::fs::metadata(&path).await.ok().and_then(|info| info.modified().ok());
    // a time in the future counts as new
    if !is_stale(modified.map(|time| SystemTime::now().duration_since(time).unwrap_or_default())) {
        return Ok(());
    }
    let reply = get(app, "/cache/epub/feeds/pg_catalog.csv.gz", Duration::from_secs(120)).await?;
    let data = reply.read(MAX_CATALOG).await?;
    if !data.starts_with(b"\x1f\x8b") {
        return Err(FetchError::new("the catalog isn't gzip"));
    }
    let tmp = path.with_extension("tmp");
    tokio::fs::write(&tmp, data).await?;
    tokio::fs::rename(&tmp, &path).await?;
    Ok(())
}

pub async fn keep_catalog_fresh(app: AppState) {
    loop {
        if let Err(e) = refresh_catalog(&app).await {
            eprintln!("catalog refresh failed: {e}"); // an old catalog, if any, keeps working
        }
        tokio::time::sleep(CATALOG_CHECK).await;
    }
}

/// Every Gutenberg text. This fails until the catalog's first download, and the store then says it's unreachable.
async fn catalog(app: &AppState) -> Result<Arc<Vec<Row>>, FetchError> {
    let mut catalog = app.free_books.catalog.lock().await; // so it's only read once, even if several people search
    let path = catalog_path(app);
    let modified = tokio::fs::metadata(&path).await?.modified()?;
    if catalog.modified != Some(modified) {
        let read = move || parse_catalog(&std::fs::read(path).map_err(|e| e.to_string())?);
        let rows = tokio::task::spawn_blocking(read).await.map_err(FetchError::new)?.map_err(FetchError::new)?;
        *catalog = Catalog { modified: Some(modified), rows: Arc::new(rows) };
    }
    Ok(catalog.rows.clone())
}

fn parse_catalog(gzipped: &[u8]) -> Result<Vec<Row>, String> {
    // "Goethe, Johann Wolfgang von, 1749-1832; Taylor, Bayard [Translator]" -> "Goethe, Johann Wolfgang von"
    static EXTRA: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"(?:,\s*(?:BCE?\s*)?[\d?].*|\s*\[.*)$").expect("a valid pattern"));
    let mut text = String::new();
    flate2::read::MultiGzDecoder::new(gzipped).read_to_string(&mut text).map_err(|e| e.to_string())?;
    let mut reader = csv::ReaderBuilder::new().flexible(true).from_reader(text.as_bytes());
    let headers = reader.headers().map_err(|e| e.to_string())?.clone();
    let column = |name| headers.iter().position(|header| header == name).ok_or(format!("no {name} column"));
    let (id, kind, title) = (column("Text#")?, column("Type")?, column("Title")?);
    let (language, authors) = (column("Language")?, column("Authors")?);

    let mut rows = Vec::new();
    for record in reader.records() {
        let record = record.map_err(|e| e.to_string())?;
        let get = |column| record.get(column).unwrap_or_default();
        let digits = !get(id).is_empty() && get(id).bytes().all(|b| b.is_ascii_digit());
        let Some(id) = get(id).parse().ok().filter(|_| digits && get(kind) == "Text") else {
            continue;
        };
        let words: Vec<&str> = get(title).split(is_space).filter(|word| !word.is_empty()).collect();
        let title: String = words.join(" ").chars().take(300).collect();
        let first = strip(get(authors).split(';').next().unwrap_or_default());
        let author = EXTRA.replace_all(first, "").chars().take(300).collect();
        let langs = if get(language).is_empty() { "en" } else { get(language) };
        let langs = langs.split(';').map(|lang| strip(lang).to_string()).collect();
        let search = casefold(&format!("{title} {}", get(authors)));
        rows.push(Row { id, title, langs, author, search });
    }
    rows.sort_by_key(|row| row.id);
    Ok(rows)
}

/// Search the mirror's catalog. It has no download counts, so older (lower-numbered) books, mostly the classics,
/// come first.
fn search_catalog(rows: &[Row], q: &str, lang: &str, page: usize) -> SearchResult {
    let q = casefold(q);
    let words: Vec<&str> = q.split(is_space).filter(|word| !word.is_empty()).collect();
    let matches = |row: &&Row| {
        (lang.is_empty() || row.langs.iter().any(|l| l == lang)) && words.iter().all(|word| row.search.contains(word))
    };
    let start = words.join(" ");
    // titles that start with the query first
    let (mut found, rest): (Vec<&Row>, Vec<&Row>) =
        rows.iter().filter(matches).partition(|row| casefold(&row.title).starts_with(&start));
    found.extend(rest);

    let books = found.iter().skip(PAGE_SIZE * (page - 1)).take(PAGE_SIZE).map(|row| {
        let language = if lang.is_empty() { row.langs.first().map_or("", String::as_str) } else { lang };
        json!({
            "id": row.id, "source": format!("gutenberg:{}", row.id), "title": row.title, "language": language,
            "author": row.author,
        })
    });
    SearchResult { books: books.collect(), more: found.len() > PAGE_SIZE * page }
}

// ---------- books and covers ----------

/// Save a book as EPUB, trying the richest format first.
pub async fn download(app: &AppState, id: u32, path: &Path) -> Result<(), FetchError> {
    // EPUB 3 with images, EPUB 2 with images, no images
    for variant in ["-images-3", "-images", ""] {
        match get(app, &format!("/cache/epub/{id}/pg{id}{variant}.epub"), Duration::from_secs(60)).await {
            Err(FetchError::NotFound) => {}
            reply => return reply?.save_epub(path).await,
        }
    }
    Err(FetchError::new("Gutenberg has no EPUB for this book"))
}

/// A book's cover image, kept on disk; `None` when it has none.
pub async fn cover(app: &AppState, id: u32) -> Result<Option<Vec<u8>>, FetchError> {
    let folder = app.config.data.join("store-covers");
    let path = folder.join(format!("{id}.jpg"));
    let data = match tokio::fs::read(&path).await {
        Ok(data) => data,
        Err(_) => {
            let reply = get(app, &format!("/cache/epub/{id}/pg{id}.cover.medium.jpg"), SEARCH_TIMEOUT).await;
            let data = match reply {
                Err(FetchError::NotFound) => Vec::new(), // remember "no cover" so it isn't fetched again
                reply => reply?.read(MAX_COVER).await?,
            };
            tokio::fs::create_dir_all(&folder).await?;
            tokio::fs::write(&path, &data).await?;
            data
        }
    };
    Ok(Some(data).filter(|data| !data.is_empty()))
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use super::*;
    use crate::store::tests::{python, to_json};

    #[test]
    fn opds_matches_python() {
        for case in python("opds").as_array().unwrap() {
            let found = parse_opds(case[0].as_str().unwrap().as_bytes(), case[1].as_str().unwrap()).unwrap();
            assert_eq!(to_json(&found), case[2], "{}", case[0]);
        }
        assert!(parse_opds(b"<html><p>Down for maintenance", "").is_err());
    }

    fn gzip(text: &str) -> Vec<u8> {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(text.as_bytes()).unwrap();
        gz.finish().unwrap()
    }

    #[test]
    fn catalog_matches_python() {
        let catalog = python("catalog");
        let rows = parse_catalog(&gzip(catalog["csv"].as_str().unwrap())).unwrap();
        for case in catalog["searches"].as_array().unwrap() {
            let page = case[2].as_u64().unwrap() as usize;
            let found = search_catalog(&rows, case[0].as_str().unwrap(), case[1].as_str().unwrap(), page);
            assert_eq!(to_json(&found), case[3], "{case}");
        }
        assert!(parse_catalog(b"not gzip").is_err());
        let whole = gzip(catalog["csv"].as_str().unwrap());
        assert!(parse_catalog(&whole[..whole.len() / 2]).is_err(), "a cut-off file");
    }

    #[test]
    fn outages_last_ten_minutes() {
        let outage = Outage::default();
        assert!(!outage.active(0.0));
        outage.start(1000.0);
        assert!(outage.active(1599.9));
        assert!(!outage.active(1600.0));
    }

    #[test]
    fn the_catalog_is_refreshed_weekly() {
        let week = Duration::from_secs(7 * 86400);
        assert!(is_stale(None));
        assert!(is_stale(Some(week)));
        assert!(!is_stale(Some(week - Duration::from_secs(1))));
    }
}
