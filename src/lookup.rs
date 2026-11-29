//! Lookups: what's sent to Google or Claude, and the answers in the form the app shows them.

use std::{
    collections::HashMap,
    convert::Infallible,
    sync::{LazyLock, Mutex, PoisonError},
    time::Duration,
};

use axum::{
    body::{Body, Bytes},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::Response,
};
use futures_util::stream;
use regex::Regex;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::task::AbortOnDropHandle;
use url::form_urlencoded;

use crate::{
    claude::LookupRequest,
    http::{AppError, AppState, Reply, TARGET_LANGS, json_body, json_reply},
    storage::Records,
    text::{field, is_space, strip},
};

const MAX_CACHED: usize = 4096;
const GOOGLE_TIMEOUT: Duration = Duration::from_secs(5);

/// A lookup failure with a message fit to show the reader.
#[derive(Debug, PartialEq)]
pub struct LookupError(String);

impl LookupError {
    pub fn new(message: &str) -> Self {
        LookupError(message.into())
    }

    pub fn no_key() -> Self {
        Self::new("Translations need an Anthropic API key on the server (see README).")
    }
}

/// Finished lookups, until a restart.
#[derive(Default)]
pub struct Cache {
    results: Mutex<HashMap<LookupRequest, Value>>,
}

impl Cache {
    fn get(&self, request: &LookupRequest) -> Option<Value> {
        self.results.lock().unwrap_or_else(PoisonError::into_inner).get(request).cloned()
    }

    fn insert(&self, request: &LookupRequest, result: &Value) {
        let mut results = self.results.lock().unwrap_or_else(PoisonError::into_inner);
        if results.len() >= MAX_CACHED {
            results.clear();
        }
        results.insert(request.clone(), result.clone());
    }
}

/// Sends the answer so far to the browser, skipping repeats.
pub struct Partials {
    lines: mpsc::Sender<Bytes>,
    request: LookupRequest,
    last: Option<Value>,
}

impl Partials {
    pub async fn send(&mut self, so_far: &Value) {
        let lines: Vec<&str> = self.request.text.split('\n').collect();
        let result = shape(so_far, &lines, &self.request.source, false);
        if self.last.as_ref() != Some(&result) {
            send_line(&self.lines, &json!({"partial": result})).await;
            self.last = Some(result);
        }
    }
}

async fn send_line(lines: &mpsc::Sender<Bytes>, message: &Value) {
    // this only fails if the browser has gone, and then the whole lookup is being cancelled
    let _ = lines.send(format!("{message}\n").into()).await;
}

/// Collapse spaces but keep line and paragraph breaks, up to `limit` characters.
pub fn clean_text(text: &str, limit: usize) -> String {
    static BREAKS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n{3,}").expect("a valid pattern"));
    let text = text.replace('\r', "");
    let lines: Vec<String> = text.split('\n').map(|line| words(line).collect::<Vec<_>>().join(" ")).collect();
    strip(&BREAKS.replace_all(&lines.join("\n"), "\n\n")).chars().take(limit).collect()
}

/// Python's `str.split()`.
fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(is_space).filter(|word| !word.is_empty())
}

/// One or two words: fast Google translation instead of Claude.
pub fn is_short(text: &str) -> bool {
    words(text).count() <= 2
}

fn norm_lang(code: &str) -> &str {
    match strip(code) {
        "iw" => "he",
        "jw" => "jv",
        "zh" => "zh-CN",
        code => code,
    }
}

/// Claude's answer, complete or so far, as the reader's lookup result.
pub fn shape(answer: &Value, lines: &[&str], source: &str, is_final: bool) -> Value {
    let list = |value: &Value| -> Vec<String> {
        value.as_array().into_iter().flatten().filter_map(|item| Some(item.as_str()?.to_string())).collect()
    };
    let text = |value: &Value| value.as_str().filter(|text| !text.is_empty()).map(str::to_string);

    let translated = list(&answer["translation_lines"]);
    let aligned = translated.len() == lines.len() || (!is_final && translated.len() < lines.len());
    let translation = if aligned {
        let pairs = lines.iter().zip(&translated);
        pairs.map(|(line, new)| if line.is_empty() { "" } else { new }).collect::<Vec<_>>().join("\n")
    } else {
        translated.join("\n") // the model merged or split lines: keep its text rather than misalign it
    };
    let dictionary = &answer["dictionary"];
    let senses = list(&dictionary["other_senses"]);
    let label = [text(&dictionary["lemma"]), text(&dictionary["part_of_speech"])];
    let label = label.into_iter().flatten().collect::<Vec<_>>().join(" · ");
    let definitions = if label.is_empty() && senses.is_empty() {
        json!([])
    } else {
        json!([{"pos": label, "defs": senses.iter().take(3).collect::<Vec<_>>()}])
    };
    let detected = norm_lang(answer["detected_language"].as_str().unwrap_or_default());
    json!({
        "translation": translation,
        "contextTranslation": text(&answer["sentence_translation"]),
        "explanation": text(&answer["explanation"]),
        "detected": if detected.is_empty() { source } else { detected },
        "definitions": definitions,
        "provider": "Claude",
    })
}

// ---------- Google ----------

pub fn form(pairs: &[(&str, &str)]) -> String {
    form_urlencoded::Serializer::new(String::new()).extend_pairs(pairs).finish()
}

// shortcut: unofficial Google endpoint (no key, may change); swap for the paid API if it breaks
async fn google(app: &AppState, request: &LookupRequest) -> Result<Value, String> {
    let mut texts = vec![("q", request.text.as_str())];
    if !request.context.is_empty() {
        texts.push(("q", &request.context));
    }
    let query = form(&[("client", "dict-chrome-ex"), ("sl", &request.source), ("tl", &request.target)]);
    let call = async {
        let response = app
            .client
            .post(format!("{}?{query}", app.config.urls.google))
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(header::USER_AGENT, "Mozilla/5.0")
            .body(form(&texts))
            .send()
            .await?;
        response.error_for_status()?.bytes().await
    };
    let reply = tokio::time::timeout(GOOGLE_TIMEOUT, call).await.map_err(|_| "no reply in time".to_string())?;
    let reply = reply.map_err(|e| e.without_url().to_string())?;
    let unexpected = || "unexpected reply".to_string();
    let answers: Vec<Value> = serde_json::from_slice(&reply).map_err(|_| unexpected())?;
    if answers.len() != texts.len() {
        return Err(unexpected());
    }
    // with sl=auto each item is [translation, detected language]
    let read = |answer: &Value| -> Option<(String, String)> {
        match answer {
            Value::String(text) => Some((text.clone(), request.source.clone())),
            Value::Array(_) => Some((answer[0].as_str()?.into(), norm_lang(answer[1].as_str()?).into())),
            _ => None,
        }
    };
    let answers: Option<Vec<_>> = answers.iter().map(read).collect();
    let answers = answers.ok_or_else(unexpected)?;
    let (translation, detected) = &answers[0];
    Ok(json!({
        "translation": translation,
        "contextTranslation": answers.get(1).map(|(sentence, _)| sentence),
        "explanation": null,
        "detected": if detected.is_empty() { &request.source } else { detected },
        "definitions": [],
        "provider": "Google Translate",
    }))
}

// ---------- routes ----------

/// A cached or new lookup. `partials` gets the answer so far while Claude is still writing it.
async fn lookup(
    app: &AppState,
    request: &LookupRequest,
    partials: Option<&mut Partials>,
) -> Result<Value, LookupError> {
    if let Some(result) = app.lookups.get(request) {
        return Ok(result);
    }
    let mut result = None;
    if is_short(&request.text) {
        match google(app, request).await {
            Ok(found) => result = Some(found),
            Err(reason) => eprintln!("google translate failed: {reason}"), // so ask Claude
        }
    }
    let result = match result {
        Some(result) => result,
        None => {
            let answer = app.claude.ask(request, partials).await?;
            let lines: Vec<&str> = request.text.split('\n').collect();
            shape(&answer, &lines, &request.source, true)
        }
    };
    app.lookups.insert(request, &result);
    Ok(result)
}

/// What Python counts as false: missing, null, false, zero or empty.
fn is_set(fields: &Records, name: &str) -> bool {
    match fields.get(name) {
        None | Some(Value::Null | Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(Value::Number(number)) => number.as_f64() != Some(0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(fields)) => !fields.is_empty(),
    }
}

fn parse_request(fields: &Records) -> Result<LookupRequest, AppError> {
    static SOURCE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new("^(?:auto|[a-zA-Z]{2,3}(?:-[a-zA-Z]{2,4})?)$").expect("a valid pattern"));
    let or = |name: &str, default: &str| if is_set(fields, name) { field(fields, name) } else { default.into() };
    let start = |name: &str| field(fields, name).chars().take(200).collect();

    let text = clean_text(&field(fields, "text"), 1001);
    let context = clean_text(&field(fields, "context"), 1500).replace('\n', " ");
    let (source, target) = (or("source", "auto"), or("target", ""));
    if !(1..=1000).contains(&text.chars().count()) {
        return Err(AppError::bad_request("Select between 1 and 1000 characters."));
    }
    if !SOURCE.is_match(&source) || !TARGET_LANGS.contains(&target.as_str()) {
        let message = "Translations are available into English, Russian, Romanian and German.";
        return Err(AppError::bad_request(message));
    }
    let context = if text.contains('\n') { String::new() } else { context };
    Ok(LookupRequest { text, context, source, target, title: start("title"), author: start("author") })
}

pub async fn route(app: &AppState, headers: &HeaderMap, body: Body) -> Reply {
    let fields = json_body(headers, body).await?;
    let request = parse_request(&fields)?;
    if app.config.api_key.is_none() && !is_short(&request.text) {
        return Err(AppError::new(StatusCode::SERVICE_UNAVAILABLE, LookupError::no_key().0));
    }
    if is_set(&fields, "stream") {
        return Ok(stream_lookup(app.clone(), request));
    }
    match lookup(app, &request, None).await {
        Ok(result) => Ok(json_reply(StatusCode::OK, &result)),
        Err(LookupError(message)) => Err(AppError::new(StatusCode::BAD_GATEWAY, message)),
    }
}

/// One JSON object per line: {"partial": ...} while Claude writes, then {"result"} or {"error"}.
fn stream_lookup(app: AppState, request: LookupRequest) -> Response {
    let (sender, receiver) = mpsc::channel(16);
    let task = tokio::spawn(async move {
        let mut partials = Partials { lines: sender.clone(), request: request.clone(), last: None };
        let message = match lookup(&app, &request, Some(&mut partials)).await {
            Ok(result) => json!({"result": result}),
            Err(LookupError(message)) => json!({"error": message}),
        };
        send_line(&sender, &message).await;
    });
    // The reply owns the task. When the browser closes the popup, the reply is dropped, which stops the lookup and
    // closes the request to Claude, even if it hasn't sent anything yet.
    let lines = stream::unfold((receiver, AbortOnDropHandle::new(task)), |(mut receiver, task)| async move {
        receiver.recv().await.map(|line| (Ok::<Bytes, Infallible>(line), (receiver, task)))
    });
    let mut response = Response::new(Body::from_stream(lines));
    for (name, value) in [
        (header::CONTENT_TYPE, "application/x-ndjson"),
        (header::CACHE_CONTROL, "no-cache"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ] {
        response.headers_mut().insert(name, HeaderValue::from_static(value));
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Results recorded from server.py by tests/compat/record_python.py.
    fn python() -> Value {
        serde_json::from_str(include_str!("../tests/fixtures/python/lookup.json")).unwrap()
    }

    fn cases(name: &str) -> Vec<Value> {
        python()[name].as_array().unwrap().clone()
    }

    #[test]
    fn clean_text_matches_python() {
        for case in cases("clean_text") {
            let limit = case[1].as_u64().unwrap() as usize;
            assert_eq!(clean_text(case[0].as_str().unwrap(), limit), case[2].as_str().unwrap(), "{case}");
        }
    }

    #[test]
    fn is_short_matches_python() {
        for case in cases("is_short") {
            assert_eq!(is_short(case[0].as_str().unwrap()), case[1].as_bool().unwrap(), "{case}");
        }
    }

    #[test]
    fn shape_matches_python() {
        for case in cases("shape") {
            let lines: Vec<&str> = case[1].as_array().unwrap().iter().map(|line| line.as_str().unwrap()).collect();
            let shaped = shape(&case[0], &lines, case[2].as_str().unwrap(), case[3].as_bool().unwrap());
            assert_eq!(shaped, case[4], "{case}");
        }
    }

    #[test]
    fn shape_survives_wrong_types() {
        for text in ["null", "5", "[]", r#"{"translation_lines": 5, "dictionary": [], "explanation": {}}"#] {
            let shaped = shape(&serde_json::from_str(text).unwrap(), &["one"], "en", false);
            assert_eq!((&shaped["translation"], &shaped["explanation"]), (&"".into(), &Value::Null), "{text}");
        }
    }
}
