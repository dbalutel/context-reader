//! Whole works from Wikisource.

use std::{path::Path, sync::LazyLock, time::Duration};

use regex::Regex;
use serde_json::{Value, json};

use super::{FetchError, MAX_SEARCH_REPLY, SEARCH_TIMEOUT, SearchResult, fetch, now};
use crate::{
    http::AppState,
    lookup::form,
    text::{casefold, strip},
};

/// Whole works in one language (no chapters, encyclopedia entries or disambiguation pages).
pub async fn search(app: &AppState, q: &str, lang: &str) -> Result<SearchResult, FetchError> {
    let cache = &app.free_books.cache;
    let key = format!("wikisource\0{}\0{lang}", casefold(q));
    if let Some(result) = cache.get(&key, now()) {
        return Ok(result);
    }
    let query = form(&[
        ("action", "query"),
        ("generator", "search"),
        ("gsrsearch", q),
        ("gsrnamespace", "0"),
        ("gsrlimit", "30"),
        ("prop", "pageprops"),
        ("ppprop", "disambiguation"),
        ("format", "json"),
        ("formatversion", "2"),
    ]);
    let url = format!("{}/w/api.php?{query}", app.config.urls.wikisource.replace("{lang}", lang));
    let reply = fetch(app, &url, SEARCH_TIMEOUT).await?.json(MAX_SEARCH_REPLY).await?;
    let result = SearchResult { books: parse(&reply, lang), more: false };
    cache.insert(key, &result, now());
    Ok(result)
}

fn parse(reply: &Value, lang: &str) -> Vec<Value> {
    static ENCYCLOPEDIA: LazyLock<Regex> = LazyLock::new(|| Regex::new("^[A-ZÄÖÜ]{2,}:").expect("a valid pattern"));
    // "Война и мир (Толстой)", "Садко (А. К. Толстой; перевод)"
    static AUTHOR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(.+?)\s*\(([^()]+)\)$").expect("a valid pattern"));
    let mut pages: Vec<&Value> = reply["query"]["pages"].as_array().into_iter().flatten().collect();
    pages.sort_by_key(|page| page["index"].as_i64().unwrap_or(0));
    let works = pages.into_iter().filter(|page| page.get("pageprops").is_none());
    let names = works.filter_map(|page| page["title"].as_str());
    names
        .filter(|name| !name.contains('/') && !ENCYCLOPEDIA.is_match(name))
        .map(|name| {
            let (title, author) = match AUTHOR.captures(name).map(|found| found.extract()) {
                Some((_, [title, author])) => (title, strip(author.split(';').next().unwrap_or_default())),
                None => (name, ""),
            };
            json!({
                "id": name, "source": format!("wikisource:{lang}:{name}"), "title": title, "author": author,
                "language": lang, "provider": "Wikisource",
            })
        })
        .collect()
}

/// A whole work (all its chapters) as EPUB, built by Wikimedia's export tool. War and Peace takes about 5 s.
pub async fn download(app: &AppState, lang: &str, page: &str, path: &Path) -> Result<(), FetchError> {
    let query = form(&[("lang", lang), ("page", page), ("format", "epub-3")]);
    let url = format!("{}?{query}", app.config.urls.wikisource_export);
    fetch(app, &url, Duration::from_secs(180)).await?.save_epub(path).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::tests::python;

    #[test]
    fn titles_match_python() {
        for case in python("wikisource").as_array().unwrap() {
            assert_eq!(Value::Array(parse(&case[0], "ru")), case[1], "{}", case[0]);
        }
    }
}
