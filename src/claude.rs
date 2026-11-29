//! A small client for the one Claude request the app makes, since there's no official Rust SDK. It matches what the
//! Python SDK (2.3.0) sends and how it retries.

use std::time::{Duration, SystemTime};

use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use jiter::{JsonValue, PartialMode};
use reqwest::Response;
use serde_json::{Value, json};

use crate::{
    accounts::random,
    lookup::{LookupError, Partials},
};

const PROMPT: &str = include_str!("claude/prompt.txt");
const SCHEMA: &str = include_str!("claude/schema.json");
const API_VERSION: &str = "2026-10-21";
/// If the model declines a passage, the API reruns it on Anthropic's recommended fallback model.
const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";
/// For connecting, and for each wait for more data. A long answer may take longer overall.
const TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RETRIES: u32 = 2;

/// One selection to look up.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct LookupRequest {
    pub text: String,
    /// The sentence around the selection; may be empty.
    pub context: String,
    pub source: String,
    pub target: String,
    pub title: String,
    pub author: String,
}

#[derive(Debug, PartialEq)]
pub struct SseEvent {
    pub event: String,
    pub data: String,
}

// These are logged, so they never include the reply itself: it may quote the book.
#[derive(Debug, PartialEq, thiserror::Error)]
pub enum ClaudeError {
    #[error("the reply isn't UTF-8")]
    Encoding,
    #[error("the reply isn't valid: {0}")]
    Invalid(&'static str),
    #[error("Claude reported an error: {0}")]
    Reported(String),
}

/// Splits a stream of server-sent events, however the network cuts it up.
#[derive(Default)]
pub struct SseParser {
    line: Vec<u8>,
    /// The last line ended in \r, so a \n right after it belongs to the same line ending.
    after_cr: bool,
    event: String,
    data: Option<String>,
}

impl SseParser {
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<SseEvent>, ClaudeError> {
        let mut events = Vec::new();
        for &byte in bytes {
            let after_cr = std::mem::replace(&mut self.after_cr, byte == b'\r');
            match byte {
                b'\n' if after_cr => {}
                b'\n' | b'\r' => {
                    let line = std::mem::take(&mut self.line);
                    events.extend(self.end_line(std::str::from_utf8(&line).map_err(|_| ClaudeError::Encoding)?));
                }
                _ => self.line.push(byte),
            }
        }
        Ok(events)
    }

    fn end_line(&mut self, line: &str) -> Option<SseEvent> {
        if line.is_empty() {
            let event = std::mem::take(&mut self.event);
            let data = self.data.take().unwrap_or_default();
            return (!event.is_empty()).then_some(SseEvent { event, data });
        }
        let (name, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match (name, &mut self.data) {
            ("event", _) => self.event = value.into(),
            ("data", Some(data)) => {
                data.push('\n');
                data.push_str(value);
            }
            ("data", data) => *data = Some(value.into()),
            _ => {} // comments (no name), IDs and reconnection times
        }
        None
    }
}

/// The answer so far.
#[derive(Debug, Default)]
pub struct Answer {
    pub text: String,
    pub stop_reason: Option<String>,
    /// Claude said the answer is complete. Without this, the stream ended early.
    pub complete: bool,
}

impl Answer {
    /// Add an event. Returns true if there's new text to show.
    pub fn apply(&mut self, event: &SseEvent) -> Result<bool, ClaudeError> {
        let data = serde_json::from_str::<Value>(&event.data);
        if event.event == "error" {
            let kind = data.ok().and_then(|data| Some(data["error"]["type"].as_str()?.to_string()));
            return Err(ClaudeError::Reported(kind.unwrap_or_else(|| "unknown".into())));
        }
        if event.event == "ping" || event.data.is_empty() {
            return Ok(false);
        }
        let data = data.map_err(|_| ClaudeError::Invalid("an event isn't JSON"))?;
        match data["type"].as_str().unwrap_or_default() {
            "content_block_start" => {
                let block = &data["content_block"];
                if block["type"] == "fallback" {
                    self.text.clear(); // the declined model's text is discarded
                } else if block["type"] == "text" {
                    self.text.push_str(block["text"].as_str().unwrap_or_default());
                }
            }
            "content_block_delta" if data["delta"]["type"] == "text_delta" => {
                self.text.push_str(data["delta"]["text"].as_str().unwrap_or_default());
                return Ok(true);
            }
            "message_delta" => {
                if let Some(reason) = data["delta"]["stop_reason"].as_str() {
                    self.stop_reason = Some(reason.into());
                }
            }
            "message_stop" => self.complete = true,
            _ => {}
        }
        Ok(false)
    }
}

/// What can be read from JSON that's still being written, including unfinished strings.
pub fn partial_json(text: &str) -> Option<Value> {
    let parsed = JsonValue::parse_with_config(text.as_bytes(), true, PartialMode::TrailingStrings);
    parsed.ok().map(|value| to_value(&value))
}

fn to_value(value: &JsonValue) -> Value {
    match value {
        JsonValue::Null => Value::Null,
        JsonValue::Bool(value) => (*value).into(),
        JsonValue::Int(value) => (*value).into(),
        JsonValue::BigInt(value) => value.to_string().into(), // the schema has no numbers
        JsonValue::Float(value) => (*value).into(),
        JsonValue::Str(text) => text.as_ref().into(),
        JsonValue::Array(items) => items.iter().map(to_value).collect(),
        JsonValue::Object(fields) => fields.iter().map(|(name, value)| (name.to_string(), to_value(value))).collect(),
    }
}

fn language_name(code: &str) -> &'static str {
    match code {
        "ru" => "Russian",
        "ro" => "Romanian",
        "de" => "German",
        _ => "English",
    }
}

pub fn request_body(request: &LookupRequest, model: &str) -> Value {
    // one JSON object, so nothing from the book can close a tag or pose as part of the prompt
    let prompt = json!({
        "book_title": request.title,
        "book_author": request.author,
        "book_language": if request.source == "auto" { "unknown" } else { &request.source },
        "sentence": request.context,
        "selection_lines": request.text.split('\n').collect::<Vec<_>>(),
    });
    let schema: Value = serde_json::from_str(SCHEMA).expect("schema.json is valid");
    json!({
        "model": model,
        "max_tokens": 4000,
        "stream": true,
        "fallbacks": "default",
        "output_config": {"effort": "low", "format": {"type": "json_schema", "schema": schema}},
        "system": PROMPT.replace("{target}", language_name(&request.target)),
        "messages": [{"role": "user", "content": prompt.to_string()}],
    })
}

/// Whether to send the request again after this reply.
pub fn should_retry(status: StatusCode, headers: &HeaderMap) -> bool {
    match headers.get("x-should-retry").map(HeaderValue::as_bytes) {
        Some(b"true") => true,
        Some(b"false") => false,
        _ => matches!(status.as_u16(), 408 | 409 | 429 | 500..),
    }
}

/// How long to wait before retry number `retry` (from 0). `random` is between 0 and 1.
pub fn retry_delay(headers: Option<&HeaderMap>, retry: u32, random: f64, now: SystemTime) -> Duration {
    let text = |name| headers.and_then(|headers| headers.get(name)?.to_str().ok());
    let number = |name| text(name).and_then(|value| value.trim().parse::<f64>().ok());
    let until_date = || {
        let date = httpdate::parse_http_date(text("retry-after")?).ok()?;
        Some(date.duration_since(now).map_or(0.0, |wait| wait.as_secs_f64()))
    };
    let asked = number("retry-after-ms").map(|ms| ms / 1000.0).or_else(|| number("retry-after")).or_else(until_date);
    let seconds = match asked {
        Some(seconds) if seconds > 0.0 => seconds.min(4_294_967.0), // the SDK's own limit
        _ => (0.5 * 2_f64.powi(retry.min(1000) as i32)).min(8.0) * (1.0 - 0.25 * random),
    };
    Duration::from_secs_f64(seconds)
}

pub struct Claude {
    client: reqwest::Client,
    url: String,
    model: String,
    key: Option<String>,
}

impl Claude {
    pub fn new(base_url: &str, model: &str, key: Option<&str>) -> Result<Self, reqwest::Error> {
        let client = reqwest::Client::builder().connect_timeout(TIMEOUT).read_timeout(TIMEOUT).build()?;
        let url = format!("{}/v1/messages", base_url.trim_end_matches('/'));
        Ok(Claude { client, url, model: model.into(), key: key.map(Into::into) })
    }

    /// Claude's answer to a lookup. Dropping this future closes the request.
    pub async fn ask(
        &self,
        request: &LookupRequest,
        mut partials: Option<&mut Partials>,
    ) -> Result<Value, LookupError> {
        let key = self.key.as_deref().ok_or_else(LookupError::no_key)?;
        let mut response = self.send(key, request_body(request, &self.model).to_string()).await?;
        let (mut parser, mut answer) = (SseParser::default(), Answer::default());
        while !answer.complete {
            let chunk = response.chunk().await.map_err(|e| unreachable(&e.without_url()))?;
            let Some(chunk) = chunk else {
                return Err(unreachable(&"the reply ended early"));
            };
            for event in parser.push(&chunk).map_err(|e| unreachable(&e))? {
                if answer.apply(&event).map_err(|e| unreachable(&e))? {
                    show(&answer, &mut partials).await;
                }
            }
        }
        finish(response).await;
        match answer.stop_reason.as_deref() {
            Some("refusal") => return Err(LookupError::new("No translation is available for this passage.")),
            Some("max_tokens") => {
                return Err(LookupError::new("The selection is too long to look up. Select less text."));
            }
            _ => {}
        }
        serde_json::from_str(&answer.text).map_err(|_| unreachable(&"the answer isn't valid JSON"))
    }

    /// Send the request, with retries, until a successful reply starts.
    async fn send(&self, key: &str, body: String) -> Result<Response, LookupError> {
        let mut retry = 0;
        loop {
            let request = self
                .client
                .post(&self.url)
                .bearer_auth(key)
                .header(header::ACCEPT, "application/json")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::USER_AGENT, "ContextReader/1.0 (self-hosted e-reader)")
                .header("anthropic-version", API_VERSION)
                .header("anthropic-beta", FALLBACK_BETA)
                .body(body.clone());
            let result = request.send().await;
            let retryable = match &result {
                Ok(response) if response.status().is_success() => {
                    return result.map_err(|e| unreachable(&e.without_url()));
                }
                Ok(response) => should_retry(response.status(), response.headers()),
                Err(_) => true, // couldn't connect, or no reply in time
            };
            if !retryable || retry == MAX_RETRIES {
                return Err(match result {
                    Ok(response) => explain(response).await,
                    Err(e) => unreachable(&e.without_url()),
                });
            }
            let random = random::<1>().map_or(0.0, |[byte]| f64::from(byte) / 255.0);
            let headers = result.as_ref().ok().map(Response::headers);
            let delay = retry_delay(headers, retry, random, SystemTime::now());
            drop(result);
            tokio::time::sleep(delay).await;
            retry += 1;
        }
    }
}

async fn show(answer: &Answer, partials: &mut Option<&mut Partials>) {
    if let Some(partials) = partials
        && let Some(so_far) = partial_json(&answer.text)
    {
        partials.send(&so_far).await;
    }
}

/// Read to the very end, so the connection can be used for the next lookup. The answer is already complete, so don't
/// wait long.
async fn finish(mut response: Response) {
    let rest = async { while let Ok(Some(_)) = response.chunk().await {} };
    let _ = tokio::time::timeout(Duration::from_millis(200), rest).await;
}

fn unreachable(reason: &dyn std::fmt::Display) -> LookupError {
    eprintln!("lookup failed: {reason}");
    LookupError::new("The translation service could not be reached. Try again in a moment.")
}

/// The message for the reader when Claude refuses the request.
async fn explain(response: Response) -> LookupError {
    let status = response.status();
    let id = response.headers().get("request-id").and_then(|id| id.to_str().ok()).unwrap_or("-").to_string();
    let body = response.text().await.unwrap_or_default();
    let details: Value = serde_json::from_str(&body).unwrap_or_default();
    let kind = details["error"]["type"].as_str().unwrap_or("unknown"); // not the message: it may quote the book
    eprintln!("lookup rejected: {} {kind} (request {id})", status.as_u16());
    LookupError::new(match status {
        StatusCode::UNAUTHORIZED => "The server's Anthropic API key was rejected. Check /etc/context-reader.env.",
        StatusCode::TOO_MANY_REQUESTS => "Too many lookups at once. Try again in a moment.",
        StatusCode::BAD_REQUEST if body.to_lowercase().contains("credit") => "This month's API credits are used up.",
        StatusCode::BAD_REQUEST => "This passage could not be looked up.",
        _ => "The translation service could not be reached. Try again in a moment.",
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn event(event: &str, data: &str) -> SseEvent {
        SseEvent { event: event.into(), data: data.into() }
    }

    fn parse(chunks: &[&[u8]]) -> Result<Vec<SseEvent>, ClaudeError> {
        let mut parser = SseParser::default();
        let mut events = Vec::new();
        for chunk in chunks {
            events.extend(parser.push(chunk)?);
        }
        Ok(events)
    }

    #[test]
    fn sse_split_at_every_byte() {
        let text = "event: one\ndata: {\"text\": \"Это было\"}\n\n: comment\n\nevent: ping\ndata:no space\n\n\
                    event: two\ndata: first 😀\ndata: second\nid: 7\nretry: 5\n\n";
        let expected =
            [event("one", "{\"text\": \"Это было\"}"), event("ping", "no space"), event("two", "first 😀\nsecond")];
        for ending in ["\n", "\r\n", "\r"] {
            let text = text.replace('\n', ending);
            let bytes = text.as_bytes();
            for cut in 0..=bytes.len() {
                let (a, b) = bytes.split_at(cut);
                assert_eq!(parse(&[a, b]).unwrap(), expected, "{ending:?} cut at {cut}");
            }
            let single: Vec<&[u8]> = bytes.chunks(1).collect();
            assert_eq!(parse(&single).unwrap(), expected, "{ending:?} one byte at a time");
        }
    }

    #[test]
    fn sse_needs_a_blank_line_and_valid_text() {
        assert_eq!(parse(&[b"event: one\ndata: x\n"]).unwrap(), [], "the event isn't finished");
        assert_eq!(parse(&[b"data: no name\n\n"]).unwrap(), [], "the SDK skips events without a name");
        assert_eq!(parse(&[b"event: one\ndata: \xff\n\n"]), Err(ClaudeError::Encoding));
    }

    fn delta(text: &str) -> SseEvent {
        let data = json!({"type": "content_block_delta", "delta": {"type": "text_delta", "text": text}});
        event("content_block_delta", &data.to_string())
    }

    fn block(kind: &str) -> SseEvent {
        event(
            "content_block_start",
            &json!({"type": "content_block_start", "content_block": {"type": kind}}).to_string(),
        )
    }

    #[test]
    fn fallback_clears_text() {
        let mut answer = Answer::default();
        for (event, shows, text) in [
            (event("message_start", "{\"type\": \"message_start\"}"), false, ""),
            (block("thinking"), false, ""),
            (block("text"), false, ""),
            (delta("{\"partial"), true, "{\"partial"),
            (block("fallback"), false, ""),
            (block("text"), false, ""),
            (delta("{\"a\": "), true, "{\"a\": "),
            (block("text"), false, "{\"a\": "),
            (delta("2}"), true, "{\"a\": 2}"),
            (event("ping", ""), false, "{\"a\": 2}"),
            (event("something_new", "{\"type\": \"something_new\"}"), false, "{\"a\": 2}"),
        ] {
            assert_eq!(answer.apply(&event), Ok(shows), "{event:?}");
            assert_eq!(answer.text, text, "{event:?}");
        }
        assert!(!answer.complete);
        let end = json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}}).to_string();
        assert_eq!(answer.apply(&event("message_delta", &end)), Ok(false));
        assert_eq!((answer.stop_reason.as_deref(), answer.complete), (Some("end_turn"), false));
        assert_eq!(answer.apply(&event("message_stop", "{\"type\": \"message_stop\"}")), Ok(false));
        assert!(answer.complete);
    }

    #[test]
    fn bad_events_are_errors() {
        let mut answer = Answer::default();
        let overloaded = json!({"type": "error", "error": {"type": "overloaded_error", "message": "SECRET"}});
        let error = answer.apply(&event("error", &overloaded.to_string())).unwrap_err();
        assert_eq!(error, ClaudeError::Reported("overloaded_error".into()), "the message may quote the book");
        assert!(matches!(answer.apply(&event("error", "oops")), Err(ClaudeError::Reported(_))));
        assert!(matches!(answer.apply(&event("message_stop", "{oops")), Err(ClaudeError::Invalid(_))));
        assert!(!answer.complete);
    }

    #[test]
    fn partial_strings_match_jiter() {
        let python: Value = serde_json::from_str(include_str!("../tests/fixtures/python/lookup.json")).unwrap();
        for case in python["partial"].as_array().unwrap() {
            let whole = case["json"].as_str().unwrap();
            for (end, result) in case["results"].as_array().unwrap().iter().enumerate() {
                // streamed text never ends in the middle of a character
                if let Some(text) = whole.get(..end) {
                    assert_eq!(partial_json(text).as_ref(), result.get("value"), "{text}");
                }
            }
        }
    }

    #[test]
    fn request_matches_python() {
        let python: Value = serde_json::from_str(include_str!("../tests/fixtures/python/claude_request.json")).unwrap();
        let request = LookupRequest {
            text: "one\n\nthree “é”".into(),
            context: String::new(),
            source: "en".into(),
            target: "ru".into(),
            title: "A Title".into(),
            author: "An \"Author\"".into(),
        };
        let mut body = request_body(&request, "claude-sonnet-5-5");
        let mut expected = python["body"].clone();
        // the prompt is JSON inside a string, where only the spacing differs
        for body in [&mut body, &mut expected] {
            let content = &mut body["messages"][0]["content"];
            *content = serde_json::from_str(content.as_str().expect("a prompt")).unwrap();
        }
        assert_eq!(body, expected);
        let unknown = request_body(&LookupRequest { source: "auto".into(), ..request }, "other");
        let prompt: Value = serde_json::from_str(unknown["messages"][0]["content"].as_str().unwrap()).unwrap();
        assert_eq!((&prompt["book_language"], &unknown["model"]), (&"unknown".into(), &"other".into()));
    }

    fn headers(list: &[(&'static str, &str)]) -> HeaderMap {
        list.iter().map(|(name, value)| (name.parse().unwrap(), value.parse().unwrap())).collect()
    }

    #[test]
    fn retry_rules() {
        for (status, retried) in [
            (400, false),
            (401, false),
            (403, false),
            (404, false),
            (408, true),
            (409, true),
            (422, false),
            (429, true),
            (500, true),
            (503, true),
            (529, true),
        ] {
            let status = StatusCode::from_u16(status).unwrap();
            let retry = |value| should_retry(status, &headers(&[("x-should-retry", value)]));
            assert_eq!(should_retry(status, &HeaderMap::new()), retried, "{status}");
            assert_eq!((retry("true"), retry("false"), retry("maybe")), (true, false, retried), "{status}");
        }
    }

    #[test]
    fn retry_delays() {
        let now = httpdate::parse_http_date("Sun, 29 Nov 2026 12:00:00 GMT").unwrap();
        let wait = |list: &[(&'static str, &str)], retry, random| {
            retry_delay(Some(&headers(list)), retry, random, now).as_secs_f64()
        };
        // doubling from half a second to 8, less up to a quarter
        for (retry, longest) in [(0, 0.5), (1, 1.0), (2, 2.0), (4, 8.0), (9, 8.0)] {
            assert_eq!(wait(&[], retry, 0.0), longest);
            assert_eq!(wait(&[], retry, 1.0), longest * 0.75);
            assert_eq!(retry_delay(None, retry, 0.0, now).as_secs_f64(), longest);
        }
        for (list, expected) in [
            (&[("retry-after-ms", "1500"), ("retry-after", "9")][..], 1.5),
            (&[("retry-after-ms", "soon"), ("retry-after", "9")], 9.0),
            (&[("retry-after", "2.5")], 2.5),
            (&[("retry-after", "Sun, 29 Nov 2026 12:00:20 GMT")], 20.0),
            (&[("retry-after", "Sun, 29 Nov 2026 11:59:00 GMT")], 0.5), // already past
            (&[("retry-after", "0")], 0.5),
            (&[("retry-after-ms", "-5"), ("retry-after", "9")], 0.5),
            (&[("retry-after", "nan")], 0.5),
            (&[("retry-after", "whenever")], 0.5),
            (&[("retry-after", "inf")], 4_294_967.0),
        ] {
            assert_eq!(wait(list, 0, 0.0), expected, "{list:?}");
        }
    }
}
