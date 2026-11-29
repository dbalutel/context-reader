//! Accounts: names, passwords, sessions and slowing down password guessing.

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{LazyLock, Mutex, PoisonError},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use axum::{
    body::Body,
    http::{HeaderMap, HeaderValue, Method, StatusCode, header, request::Parts},
    response::Response,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use regex::Regex;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::{
    http::{AppError, AppState, Reply, json_body, json_reply, reply},
    storage::{JsonFile, Records},
    text::{casefold, field, strip},
};

const COOKIE: &str = "cr_session";
const SESSION_SECONDS: u32 = 365 * 86400;
const MAX_FAILS: usize = 10;
const FAIL_WINDOW: f64 = 15.0 * 60.0;

pub const NAME_RULE: &str = "Use up to 32 letters, numbers, spaces, dots or dashes for";
pub const PASSWORD_RULE: &str = "Use a password with at least 6 characters.";

/// Seconds since 1970. Saved times are in milliseconds (see `now_ms`).
pub fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64()
}

pub fn now_ms() -> f64 {
    now() * 1000.0
}

pub fn random<const N: usize>() -> Result<[u8; N], AppError> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|e| AppError::Internal(format!("no random numbers: {e}")))?;
    Ok(bytes)
}

/// An ID for a new account or book.
pub fn new_id() -> Result<String, AppError> {
    Ok(hex::encode(random::<8>()?))
}

/// Up to 32 letters, numbers, spaces, dots, dashes or underscores, starting with a letter, number or underscore.
pub fn valid_name(name: &str) -> bool {
    // Python's \w; Rust's also accepts combining marks and a few symbols
    static NAME: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[\p{L}\p{N}_][\p{L}\p{N}_ .\-]{0,31}$").expect("a valid pattern"));
    NAME.is_match(name)
}

pub fn valid_password(password: &str) -> bool {
    password.chars().count() >= 6
}

/// Slow on purpose: call it off the async threads.
pub fn hash_password(password: &str, salt: &[u8]) -> Result<String, AppError> {
    let failed = |e: &dyn std::fmt::Display| AppError::Internal(format!("password hashing failed: {e}"));
    let params = scrypt::Params::new(14, 8, 1).map_err(|e| failed(&e))?; // n = 2^14
    let mut hash = [0; 32];
    scrypt::scrypt(password.as_bytes(), salt, &params, &mut hash).map_err(|e| failed(&e))?;
    Ok(hex::encode(hash))
}

/// A new salt and the password's hash, both as hex.
pub fn new_password(password: &str) -> Result<(String, String), AppError> {
    let salt = random::<16>()?;
    Ok((hex::encode(salt), hash_password(password, &salt)?))
}

fn check_password(user: &Records, password: &str) -> Result<bool, AppError> {
    let text = |name| user.get(name).and_then(Value::as_str);
    let (Some(salt), Some(hash)) = (text("salt").and_then(|s| hex::decode(s).ok()), text("hash")) else {
        return Err(AppError::Internal("an account in users.json has no valid password".into()));
    };
    Ok(hash_password(password, &salt)?.as_bytes().ct_eq(hash.as_bytes()).into())
}

/// Run slow work, such as password hashing, without holding up other requests.
async fn off_thread<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, AppError> + Send + 'static,
) -> Result<T, AppError> {
    tokio::task::spawn_blocking(work).await.map_err(|e| AppError::Internal(e.to_string()))?
}

/// A new account's record, in the order Python writes it.
pub fn new_user(name: &str, salt: String, hash: String) -> Result<Records, AppError> {
    let mut user = Records::new();
    user.insert("id".into(), new_id()?.into());
    user.insert("name".into(), name.into());
    user.insert("created".into(), now_ms().into());
    user.insert("salt".into(), salt.into());
    user.insert("hash".into(), hash.into());
    Ok(user)
}

/// A signed-in account.
#[derive(Clone)]
pub struct User {
    /// Its key in users.json: the name, case folded.
    pub key: String,
    pub record: Records,
}

impl User {
    fn from_entry((key, value): (&String, &Value)) -> Option<User> {
        Some(User { key: key.clone(), record: value.as_object()?.clone() })
    }

    pub fn id(&self) -> &str {
        self.record.get("id").and_then(Value::as_str).unwrap_or_default()
    }

    pub fn name(&self) -> &str {
        self.record.get("name").and_then(Value::as_str).unwrap_or_default()
    }

    /// What the app may see: never the password hash or the passkeys' keys.
    pub fn public(&self) -> Value {
        let passkeys = self.record.get("passkeys").and_then(Value::as_array);
        let passkeys: Vec<Value> = passkeys
            .into_iter()
            .flatten()
            .map(|pk| json!({"id": pk["id"], "name": pk["name"], "created": pk["created"], "lastUsed": pk["lastUsed"]}))
            .collect();
        json!({"id": self.id(), "name": self.name(), "passkeys": passkeys})
    }
}

// ---------- sessions ----------

/// Only hashes of tokens are stored, so a leaked file grants no sessions.
fn token_key(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

fn session_token(headers: &HeaderMap) -> Option<&str> {
    let cookies = headers.get(header::COOKIE)?.to_str().ok()?;
    // if it's there twice, Python uses the last one
    let (_, token) =
        cookies.rsplit(';').filter_map(|pair| pair.split_once('=')).find(|(name, _)| name.trim() == COOKIE)?;
    Some(token.trim().trim_matches('"')).filter(|token| !token.is_empty())
}

pub fn session_user(app: &AppState, headers: &HeaderMap) -> Result<Option<User>, AppError> {
    let Some(token) = session_token(headers) else {
        return Ok(None);
    };
    let sessions = app.store.read(JsonFile::Sessions)?;
    let Some(session) = sessions.get(&token_key(token)) else {
        return Ok(None);
    };
    let created = session["created"].as_f64().unwrap_or(0.0);
    let Some(id) = session["user"].as_str().filter(|_| now_ms() - created <= f64::from(SESSION_SECONDS) * 1000.0)
    else {
        return Ok(None);
    };
    let users = app.store.read(JsonFile::Users)?;
    Ok(users.iter().filter_map(User::from_entry).find(|user| user.id() == id))
}

fn set_cookie(response: &mut Response, request: &HeaderMap, token: &str, max_age: u32) -> Result<(), AppError> {
    let secure = if is_https(request) { "; Secure" } else { "" };
    let cookie = format!("{COOKIE}={token}; Path=/; HttpOnly; SameSite=Lax; Max-Age={max_age}{secure}");
    let cookie = HeaderValue::from_str(&cookie).map_err(|e| AppError::Internal(e.to_string()))?;
    response.headers_mut().insert(header::SET_COOKIE, cookie);
    Ok(())
}

/// Whether the browser reached Caddy over HTTPS.
pub fn is_https(headers: &HeaderMap) -> bool {
    headers.get("x-forwarded-proto").is_some_and(|proto| proto == "https")
}

/// Sign `user` in on this device.
pub fn start_session(app: &AppState, user: &User, headers: &HeaderMap) -> Reply {
    let token = URL_SAFE_NO_PAD.encode(random::<32>()?);
    app.store.update(|tx| {
        let session = json!({"user": user.id(), "created": now_ms()});
        tx.edit(JsonFile::Sessions)?.insert(token_key(&token), session);
        Ok::<_, AppError>(())
    })?;
    let mut response = json_reply(StatusCode::OK, &json!({"user": user.public()}));
    set_cookie(&mut response, headers, &token, SESSION_SECONDS)?;
    Ok(response)
}

// ---------- throttling ----------

/// Caddy sets X-Real-IP to the visitor's address (from Cloudflare's CF-Connecting-IP when proxied) and otherwise
/// appends it to X-Forwarded-For. The server itself only listens on localhost.
pub fn client_ip(headers: &HeaderMap, peer: SocketAddr) -> String {
    let text = |name| headers.get(name).and_then(|value: &HeaderValue| value.to_str().ok());
    let forwarded = text("x-forwarded-for").and_then(|list| list.rsplit(',').next()).map(strip);
    let found = [text("x-real-ip"), forwarded].into_iter().flatten().find(|ip| !ip.is_empty());
    found.map_or_else(|| peer.ip().to_string(), str::to_string)
}

/// Failed sign-ins per client address. Times are in seconds.
#[derive(Default)]
pub struct Throttle {
    fails: Mutex<HashMap<String, Vec<f64>>>,
}

impl Throttle {
    /// Whether this address has to wait, after 10 failures in 15 minutes.
    pub fn blocked(&self, ip: &str, now: f64) -> bool {
        let mut fails = self.fails.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(times) = fails.get_mut(ip) else {
            return false;
        };
        times.retain(|time| now - time < FAIL_WINDOW);
        let count = times.len();
        if count == 0 {
            fails.remove(ip);
        }
        count >= MAX_FAILS
    }

    pub fn note_failure(&self, ip: &str, now: f64) {
        let mut fails = self.fails.lock().unwrap_or_else(PoisonError::into_inner);
        if fails.len() > 10_000 {
            fails.clear(); // bounded memory under a flood from many addresses
        }
        fails.entry(ip.into()).or_default().push(now);
    }
}

/// The error for an address that has to wait.
pub fn check_throttle(app: &AppState, ip: &str) -> Result<(), AppError> {
    if app.throttle.blocked(ip, now()) {
        let message = "Too many failed sign-ins. Try again in 15 minutes.";
        return Err(AppError::new(StatusCode::TOO_MANY_REQUESTS, message));
    }
    Ok(())
}

// ---------- routes ----------

pub async fn route(
    app: &AppState,
    peer: SocketAddr,
    request: &Parts,
    body: Body,
    action: &str,
    user: Option<User>,
) -> Reply {
    let headers = &request.headers;
    match action {
        "me" => match user {
            Some(user) => Ok(json_reply(StatusCode::OK, &json!({"user": user.public()}))),
            None => Err(AppError::sign_in()),
        },
        "logout" => logout(app, headers),
        "login" if request.method == Method::POST => login(app, peer, headers, body).await,
        "register" if request.method == Method::POST => register(app, headers, body).await,
        _ => Err(AppError::not_found("not found")),
    }
}

fn logout(app: &AppState, headers: &HeaderMap) -> Reply {
    if let Some(token) = session_token(headers) {
        let key = token_key(token);
        app.store.update(|tx| {
            if tx.read(JsonFile::Sessions)?.contains_key(&key) {
                tx.edit(JsonFile::Sessions)?.shift_remove(&key);
            }
            Ok::<_, AppError>(())
        })?;
    }
    let mut response = reply(StatusCode::NO_CONTENT, "application/json", Body::empty());
    set_cookie(&mut response, headers, "", 0)?;
    Ok(response)
}

async fn credentials(headers: &HeaderMap, body: Body) -> Result<(String, String), AppError> {
    let fields = json_body(headers, body).await?;
    Ok((strip(&field(&fields, "name")).to_string(), field(&fields, "password")))
}

async fn login(app: &AppState, peer: SocketAddr, headers: &HeaderMap, body: Body) -> Reply {
    let (name, password) = credentials(headers, body).await?;
    let ip = client_ip(headers, peer);
    check_throttle(app, &ip)?;
    let users = app.store.read(JsonFile::Users)?;
    let user = users.get_key_value(&casefold(&name)).and_then(User::from_entry);
    if let Some(user) = user {
        let record = user.record.clone();
        if off_thread(move || check_password(&record, &password)).await? {
            return start_session(app, &user, headers);
        }
    }
    app.throttle.note_failure(&ip, now());
    tokio::time::sleep(Duration::from_millis(500)).await; // slows password guessing
    Err(AppError::new(StatusCode::UNAUTHORIZED, "Wrong name or password."))
}

async fn register(app: &AppState, headers: &HeaderMap, body: Body) -> Reply {
    let (name, password) = credentials(headers, body).await?;
    if !app.config.signups {
        let message = "New accounts can't be created here. Ask the person who runs this reader for one.";
        return Err(AppError::new(StatusCode::FORBIDDEN, message));
    }
    if !valid_name(&name) {
        return Err(AppError::bad_request(format!("{NAME_RULE} your name.")));
    }
    if !valid_password(&password) {
        return Err(AppError::bad_request(PASSWORD_RULE));
    }
    let key = casefold(&name);
    let taken = || {
        let message = "That name is already taken. Sign in instead, or pick another name.";
        AppError::new(StatusCode::CONFLICT, message)
    };
    if app.store.read(JsonFile::Users)?.contains_key(&key) {
        return Err(taken());
    }
    let (salt, hash) = off_thread(move || new_password(&password)).await?; // before taking the lock
    let user = User { record: new_user(&name, salt, hash)?, key };
    app.store.update(|tx| {
        let users = tx.edit(JsonFile::Users)?;
        if users.contains_key(&user.key) {
            return Err(taken());
        }
        users.insert(user.key.clone(), user.record.clone().into());
        if users.len() == 1 {
            // the first account adopts books uploaded before accounts existed
            for book in tx.edit(JsonFile::Library)?.values_mut().filter_map(Value::as_object_mut) {
                book.entry("owner").or_insert_with(|| user.id().into());
            }
        }
        Ok(())
    })?;
    start_session(app, &user, headers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn python_scrypt_vector() {
        // hashlib.scrypt('пароль-1'.encode(), salt=bytes(range(16)), n=2**14, r=8, p=1, dklen=32).hex()
        let salt: Vec<u8> = (0..16).collect();
        assert_eq!(
            hash_password("пароль-1", &salt).unwrap(),
            "608c4fed588be96220868afed97a672083c63fd4ad0529526f739e982279d336"
        );
    }

    #[test]
    fn names_match_python() {
        let longest = "я".repeat(32);
        let too_long = "я".repeat(33);
        // (name, whether server.py's NAME_RE accepts it, its str.casefold())
        for (name, valid, folded) in [
            ("Ann", true, "ann"),
            ("Zo\u{eb}", true, "zo\u{eb}"),
            ("e\u{301}clair", false, "e\u{301}clair"),
            ("e\u{301}", false, "e\u{301}"),
            ("Ольга Б.", true, "ольга б."),
            ("Straße", true, "strasse"),
            ("STRASSE", true, "strasse"),
            ("\u{130}pek", true, "i\u{307}pek"),
            ("ΣΊΣΥΦΟΣ", true, "σίσυφοσ"),
            ("\u{149}", true, "\u{2bc}n"),
            ("_x", true, "_x"),
            ("-x", false, "-x"),
            (".x", false, ".x"),
            (" x", false, " x"),
            ("x-y.z w", true, "x-y.z w"),
            ("a/b", false, "a/b"),
            ("\u{663}", true, "\u{663}"),
            ("²", true, "²"),
            ("Ⅷ", true, "ⅷ"),
            ("Ⓐ", false, "ⓐ"),
            ("№", false, "№"),
            ("字", true, "字"),
            ("x\u{200d}", false, "x\u{200d}"),
            ("\u{93f}", false, "\u{93f}"),
            ("a\u{203f}b", false, "a\u{203f}b"),
            ("ª", true, "ª"),
            ("\u{fb01}", true, "fi"),
            ("\u{1cbf}", true, "\u{10ff}"),
            ("\u{13a0}", true, "\u{13a0}"),
            ("\u{ab70}", true, "\u{13a0}"),
            ("ẞ", true, "ss"),
            (&longest, true, &longest),
            (&too_long, false, &too_long),
            ("👻", false, "👻"),
            ("", false, ""),
        ] {
            assert_eq!((valid_name(name), casefold(name).as_str()), (valid, folded), "{name:?}");
        }
    }

    #[test]
    fn throttle_window_expires() {
        let throttle = Throttle::default();
        for i in 0..9 {
            throttle.note_failure("a", f64::from(i));
        }
        assert!(!throttle.blocked("a", 9.0), "9 failures are allowed");
        throttle.note_failure("a", 9.0);
        assert!(throttle.blocked("a", 9.0));
        assert!(!throttle.blocked("b", 9.0), "other addresses aren't affected");
        assert!(throttle.blocked("a", 899.9));
        assert!(!throttle.blocked("a", 900.0), "the oldest failure is 15 minutes old");
        throttle.note_failure("a", 900.5);
        assert!(throttle.blocked("a", 900.6));
    }

    #[test]
    fn throttle_memory_is_bounded() {
        let throttle = Throttle::default();
        for i in 0..10 {
            throttle.note_failure("kept", f64::from(i));
        }
        for i in 0..10_000 {
            throttle.note_failure(&i.to_string(), 10.0);
        }
        assert!(throttle.blocked("kept", 11.0), "10,001 addresses fit");
        throttle.note_failure("one more", 11.0);
        assert!(!throttle.blocked("kept", 11.0), "past the limit, it starts over");
    }
}
