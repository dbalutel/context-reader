//! Audiobooks from the Internet Archive.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

use super::{FetchError, MAX_COVER, MAX_SEARCH_REPLY, PAGE_SIZE, SEARCH_TIMEOUT, SearchResult, fetch, now};
use crate::{
    http::AppState,
    lookup::form,
    text::{casefold, strip},
};

const MAX_ITEM: usize = 16 * 1024 * 1024;
const MAX_TRACKS: usize = 1000;

/// LibriVox, plus recordings their uploaders put under an open licence (LibriVox has only ~76 Russian books).
const AUDIOBOOKS: &str = "mediatype:audio AND (collection:librivoxaudio OR (licenseurl:* AND \
    (subject:audiobook OR subject:аудиокнига OR collection:audio_bookspoetry)))";

/// The Archive's names for each language.
const LANGUAGES: [(&str, &[&str]); 7] = [
    ("en", &["eng", "English"]),
    ("de", &["deu", "ger", "German"]),
    ("fr", &["fra", "fre", "French"]),
    ("es", &["spa", "Spanish"]),
    ("it", &["ita", "Italian"]),
    ("ru", &["rus", "Russian"]),
    ("ro", &["ron", "rum", "Romanian"]),
];

pub fn valid_id(id: &str) -> bool {
    static ID: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][\p{L}\p{N}_.-]{0,99}$").expect("a valid pattern"));
    ID.is_match(id)
}

/// Archive fields are a value or a list of them. This is the first, as text.
fn first(value: &Value, limit: usize) -> String {
    let value = value.as_array().map_or(Some(value), |items| items.first());
    let text = match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        _ => String::new(),
    };
    strip(&text).chars().take(limit).collect()
}

fn or<'a>(text: &'a str, default: &'a str) -> &'a str {
    if text.is_empty() { default } else { text }
}

fn language<'a>(value: &Value, fallback: &'a str) -> &'a str {
    let values = value.as_array().map_or(std::slice::from_ref(value), Vec::as_slice);
    let code = |name: &str| LANGUAGES.iter().find(|(_, names)| names.contains(&name)).map(|(code, _)| *code);
    values.iter().filter_map(Value::as_str).find_map(code).unwrap_or(fallback)
}

// ---------- search ----------

pub async fn search(app: &AppState, q: &str, lang: &str, page: usize) -> Result<SearchResult, FetchError> {
    let cache = &app.free_books.cache;
    let key = format!("audio\0{}\0{lang}\0{page}", casefold(q));
    if let Some(result) = cache.get(&key, now()) {
        return Ok(result);
    }
    let params = form(&[
        ("q", &query(q, lang)),
        ("fl[]", "identifier"),
        ("fl[]", "title"),
        ("fl[]", "creator"),
        ("fl[]", "language"),
        ("sort[]", "downloads desc"),
        ("rows", &PAGE_SIZE.to_string()),
        ("page", &page.to_string()),
        ("output", "json"),
    ]);
    let url = format!("{}/advancedsearch.php?{params}", app.config.urls.archive);
    let reply = fetch(app, &url, SEARCH_TIMEOUT).await?.json(MAX_SEARCH_REPLY).await?;
    let result = parse_search(&reply, lang, page).map_err(FetchError::new)?;
    cache.insert(key, &result, now());
    Ok(result)
}

fn query(q: &str, lang: &str) -> String {
    static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\p{L}\p{N}_]+").expect("a valid pattern"));
    let mut query = AUDIOBOOKS.to_string();
    if let Some((_, names)) = LANGUAGES.iter().find(|(code, _)| *code == lang) {
        query += &format!(" AND language:({})", names.join(" OR "));
    }
    // lowercase words only: no operators (AND, OR, NOT) or syntax
    for word in WORD.find_iter(&q.to_lowercase()).take(8) {
        let word = word.as_str();
        query += &format!(" AND (title:{word} OR creator:{word})");
    }
    query
}

fn parse_search(reply: &Value, lang: &str, page: usize) -> Result<SearchResult, String> {
    let response = &reply["response"];
    let (Some(docs), Some(total)) = (response["docs"].as_array(), response["numFound"].as_u64()) else {
        return Err("unexpected reply".into());
    };
    let books = docs.iter().filter_map(|doc| {
        let id = doc["identifier"].as_str().filter(|id| valid_id(id))?;
        Some(json!({
            "id": id, "source": format!("archive:{id}"), "kind": "audio",
            "title": or(&first(&doc["title"], 300), id), "author": first(&doc["creator"], 300),
            "language": language(&doc["language"], lang),
        }))
    });
    Ok(SearchResult { books: books.collect(), more: (page * PAGE_SIZE) as u64 <= total.saturating_sub(1) })
}

// ---------- audiobooks ----------

/// An item's MP3 chapters in order, then its title, author and language.
pub async fn tracks(app: &AppState, id: &str) -> Result<(Vec<Value>, Value), FetchError> {
    let url = format!("{}/metadata/{id}", app.config.urls.archive);
    let reply = fetch(app, &url, SEARCH_TIMEOUT).await?.json(MAX_ITEM).await?;
    parse_tracks(&reply, id).ok_or_else(|| FetchError::new("no MP3 files"))
}

pub async fn cover(app: &AppState, id: &str) -> Result<Vec<u8>, FetchError> {
    let url = format!("{}/services/img/{id}", app.config.urls.archive);
    fetch(app, &url, SEARCH_TIMEOUT).await?.read(MAX_COVER).await
}

fn parse_tracks(reply: &Value, id: &str) -> Option<(Vec<Value>, Value)> {
    let files = reply["files"].as_array()?.iter().filter_map(|file| Some((file["name"].as_str()?, file)));
    let mp3s: Vec<(&str, &Value)> = files.filter(|(name, _)| name.to_lowercase().ends_with(".mp3")).collect();
    let only = |field: &str, value: &str| -> Vec<(&str, &Value)> {
        mp3s.iter().copied().filter(|(_, file)| file[field] == value).collect()
    };
    // LibriVox's 64 kbps copies are a third the size of the originals: kinder to mobile data
    let choices = [only("format", "64Kbps MP3"), only("source", "original"), mp3s.clone()];
    let mut files = choices.into_iter().find(|files| !files.is_empty())?;
    files.sort_by_cached_key(|(name, _)| natural_key(name));

    let tracks = files.iter().take(MAX_TRACKS).map(|(name, file)| {
        let base = name.rsplit('/').next().unwrap_or_default();
        let base: String = base.chars().take(base.chars().count().saturating_sub(4)).collect(); // without ".mp3"
        let title = first(&file["title"], 200);
        json!({"name": name, "title": or(&title, &base), "duration": seconds(file.get("length"))})
    });
    let metadata = &reply["metadata"];
    let info = json!({
        "title": or(&first(&metadata["title"], 300), id), "author": first(&metadata["creator"], 300),
        "language": language(&metadata["language"], ""),
    });
    Some((tracks.collect(), info))
}

/// Part of a file name. Numbers sort by value ("2" before "10"), whatever their length.
#[derive(Eq, Ord, PartialEq, PartialOrd)]
enum Part {
    Text(String),
    Number(usize, String),
}

/// The name split into text, number, text and so on, always starting with text (maybe empty).
fn natural_key(name: &str) -> Vec<Part> {
    static NUMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new("[0-9]+").expect("a valid pattern"));
    let mut parts = Vec::new();
    let mut end = 0;
    for number in NUMBER.find_iter(name) {
        parts.push(Part::Text(name[end..number.start()].to_lowercase()));
        let digits = number.as_str().trim_start_matches('0');
        parts.push(Part::Number(digits.len(), digits.into()));
        end = number.end();
    }
    parts.push(Part::Text(name[end..].to_lowercase()));
    parts
}

/// Track length as the Archive writes it: "1496.5", "24:56" or "1:02:03". 0 if it's missing or unreadable.
fn seconds(length: Option<&Value>) -> f64 {
    let text = match length {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        _ => return 0.0,
    };
    let parts: Result<Vec<f64>, _> = text.split(':').map(|part| strip(part).parse::<f64>()).collect();
    let total = parts.unwrap_or_default().into_iter().fold(0.0, |total, part| total * 60.0 + part);
    // formatting rounds like Python's round(): 0.25 becomes 0.2
    format!("{total:.1}").parse().ok().filter(|total: &f64| total.is_finite()).unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::{python, to_json};
    use serde_json::json;

    #[test]
    fn queries_match_python() {
        for case in python("archive_query").as_array().unwrap() {
            assert_eq!(query(case[0].as_str().unwrap(), case[1].as_str().unwrap()), case[2].as_str().unwrap());
        }
    }

    #[test]
    fn searches_match_python() {
        for case in python("archive_search").as_array().unwrap() {
            let page = case[2].as_u64().unwrap() as usize;
            assert_eq!(to_json(&parse_search(&case[0], case[1].as_str().unwrap(), page).unwrap()), case[3]);
        }
        assert!(parse_search(&json!({"error": "busy"}), "", 1).is_err());
    }

    #[test]
    fn track_order_matches_python() {
        for case in python("archive_tracks").as_array().unwrap() {
            let (tracks, info) = parse_tracks(&case[0], "some-id").unwrap();
            let names = |list: &Value| -> Vec<Value> {
                list.as_array()
                    .unwrap()
                    .iter()
                    .map(|t| json!([t["name"], t["title"], t["duration"].as_f64()]))
                    .collect()
            };
            assert_eq!(names(&Value::Array(tracks)), names(&case[1][0]));
            assert_eq!(info, case[1][1]);
        }
        assert!(parse_tracks(&json!({"files": [{"name": "cover.jpg"}]}), "x").is_none());
        assert!(parse_tracks(&json!({}), "x").is_none());
        let many: Vec<Value> = (0..1500).map(|i| json!({"name": format!("{i}.mp3")})).collect();
        let (tracks, _) = parse_tracks(&json!({"files": many}), "x").unwrap();
        assert_eq!((tracks.len(), &tracks[999]["name"]), (1000, &json!("999.mp3")));
    }

    #[test]
    fn durations_match_python() {
        for case in python("seconds").as_array().unwrap() {
            assert_eq!(seconds(Some(&case[0])), case[1].as_f64().unwrap(), "{case}");
        }
        assert_eq!(seconds(None), 0.0);
        assert_eq!((seconds(Some(&json!("nan"))), seconds(Some(&json!("inf")))), (0.0, 0.0), "JSON can't hold these");
    }

    #[test]
    fn ids_are_checked() {
        for (id, valid) in [("a", true), ("A_b.c-1", true), ("", false), ("../x", false), ("a/b", false), ("-a", false)]
        {
            assert_eq!(valid_id(id), valid, "{id}");
        }
        assert!(valid_id(&"x".repeat(100)) && !valid_id(&"x".repeat(101)));
    }
}
