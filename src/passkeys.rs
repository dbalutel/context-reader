//! Passkey (WebAuthn) checks on the fields stored in `users.json`.
//!
//! `webauthn-rs-core` checks ES256 and RS256 passkeys. It rejects every EdDSA key, so `passkey-auth`, a much newer
//! library pinned to the version we reviewed, checks those and nothing else.

use std::{
    collections::HashMap,
    net::SocketAddr,
    sync::{Mutex, PoisonError},
    time::Duration,
};

use axum::{
    body::Body,
    http::{HeaderMap, StatusCode, header},
};
use base64::{
    Engine, alphabet,
    engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig, general_purpose::URL_SAFE_NO_PAD},
};
use passkey_auth::{Challenge, CosePublicKey, CredentialId, PasskeyCredential, Webauthn};
use serde_json::{Value, json};
use url::Url;
use webauthn_rs_core::{
    WebauthnCore,
    error::WebauthnError,
    proto::{
        AttestationFormat, AuthenticationState, AuthenticatorAssertionResponseRaw, AuthenticatorAttestationResponseRaw,
        COSEAlgorithm, COSEKey, Credential, ParsedAttestation, PublicKeyCredential, RegisterPublicKeyCredential,
        RegisteredExtensions, RegistrationState, UserVerificationPolicy,
    },
};

use crate::{
    accounts::{User, check_throttle, client_ip, is_https, now, now_ms, random, start_session},
    http::{AppError, AppState, Reply, json_body, json_reply},
    storage::{JsonFile, Records},
    text::{field, strip},
};

/// The key types Python's `webauthn` 3.0.1 offers by default, in its order.
pub const ALGORITHMS: [COSEAlgorithm; 3] = [COSEAlgorithm::EDDSA, COSEAlgorithm::ES256, COSEAlgorithm::RS256];

/// Formats checked as strictly as Python or more so. The library can't match Python's checks for the others (see the design).
const ATTESTATION_FORMATS: [&str; 3] = ["none", "packed", "fido-u2f"];

const BACKUP_ELIGIBLE: u8 = 0x08;

/// Like Python's decoder, this accepts base64url with or without padding.
const BASE64URL: GeneralPurpose = GeneralPurpose::new(
    &alphabet::URL_SAFE,
    GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// What verification needs from a passkey in `users.json`. `key` is the raw COSE public key; both it and `id` are base64url.
#[derive(Clone, Debug, PartialEq)]
pub struct StoredPasskey {
    pub id: String,
    pub key: String,
    pub count: u32,
}

impl StoredPasskey {
    pub fn from_json(value: &Value) -> Option<StoredPasskey> {
        Some(StoredPasskey {
            id: value.get("id")?.as_str()?.into(),
            key: value.get("key")?.as_str()?.into(),
            count: value.get("count")?.as_u64()?.try_into().ok()?,
        })
    }
}

/// The passkey domain and the exact origin the browser used.
pub struct RelyingParty {
    pub id: String,
    pub origin: String,
}

#[derive(Debug, PartialEq, thiserror::Error)]
pub enum PasskeyError {
    #[error("malformed passkey response")]
    Malformed,
    #[error("attestation format {0:?} isn't accepted")]
    AttestationFormat(String),
    #[error("{0}")]
    Rejected(String),
}

impl From<passkey_auth::Error> for PasskeyError {
    fn from(e: passkey_auth::Error) -> Self {
        PasskeyError::Rejected(e.to_string())
    }
}

impl From<WebauthnError> for PasskeyError {
    fn from(e: WebauthnError) -> Self {
        PasskeyError::Rejected(format!("{e:?}"))
    }
}

fn rejected(reason: &str) -> PasskeyError {
    PasskeyError::Rejected(reason.into())
}

fn text<'a>(value: &'a Value, field: &str) -> Result<&'a str, PasskeyError> {
    value.get(field).and_then(Value::as_str).ok_or(PasskeyError::Malformed)
}

fn bytes(value: &Value, field: &str) -> Result<Vec<u8>, PasskeyError> {
    BASE64URL.decode(text(value, field)?).map_err(|_| PasskeyError::Malformed)
}

/// A public key one of the verifiers can use.
#[derive(Debug)]
pub enum Key {
    /// ES256 or RS256, checked by `webauthn-rs-core`.
    Common(COSEKey),
    /// EdDSA (Ed25519) as raw COSE, checked by `passkey-auth`.
    EdDsa(Vec<u8>),
}

/// The stored public key, if this server can verify sign-ins with it.
pub fn load_key(stored: &StoredPasskey) -> Result<Key, PasskeyError> {
    parse_key(BASE64URL.decode(&stored.key).map_err(|_| PasskeyError::Malformed)?)
}

fn parse_key(raw: Vec<u8>) -> Result<Key, PasskeyError> {
    use serde_cbor_2::Value as Cbor;
    let cbor: Cbor = serde_cbor_2::from_slice(&raw).map_err(|_| PasskeyError::Malformed)?;
    let Cbor::Map(fields) = &cbor else {
        return Err(PasskeyError::Malformed);
    };
    let field = |label: i128| fields.get(&Cbor::Integer(label));
    if field(3) != Some(&Cbor::Integer(COSEAlgorithm::EDDSA as i128)) {
        return Ok(Key::Common(COSEKey::try_from(&cbor)?));
    }
    // key type OKP, curve Ed25519
    if field(1) != Some(&Cbor::Integer(1)) || field(-1) != Some(&Cbor::Integer(6)) {
        return Err(rejected("unsupported EdDSA key"));
    }
    let Some(Cbor::Bytes(x)) = field(-2) else {
        return Err(PasskeyError::Malformed);
    };
    let x = x.as_slice().try_into().map_err(|_| rejected("invalid Ed25519 key length"))?;
    ed25519_dalek::VerifyingKey::from_bytes(x).map_err(|_| rejected("invalid Ed25519 key"))?;
    Ok(Key::EdDsa(raw))
}

fn core(rp: &RelyingParty) -> Result<WebauthnCore, PasskeyError> {
    let origin = Url::parse(&rp.origin).map_err(|_| rejected("invalid server origin"))?;
    Ok(WebauthnCore::new_unsafe_experts_only(
        "Context Reader",
        &rp.id,
        vec![origin],
        Duration::from_secs(60),
        Some(false), // no subdomains
        Some(false), // the port must match
    ))
}

fn eddsa_core(rp: &RelyingParty) -> Result<Webauthn, PasskeyError> {
    // `Webauthn::new` panics on these in debug builds. Browsers don't allow passkeys on them anyway.
    if rp.id.is_empty() || rp.id.contains([':', '/']) {
        return Err(rejected("passkeys need a domain name"));
    }
    Ok(Webauthn::new(&rp.id, "Context Reader", &rp.origin).require_user_verification(true))
}

/// `webauthn-rs-core` makes its own challenge, so put ours in the state it checks against.
fn with_challenge<T>(state: &T, challenge: &[u8]) -> Result<T, PasskeyError>
where
    T: serde::Serialize + serde::de::DeserializeOwned,
{
    let failed = |_| rejected("could not set the challenge");
    let mut value = serde_json::to_value(state).map_err(failed)?;
    value["challenge"] = URL_SAFE_NO_PAD.encode(challenge).into();
    serde_json::from_value(value).map_err(failed)
}

/// The parts of a response that sign-in and registration share, after the Python checks the libraries skip.
struct Envelope<'a> {
    id: String,
    raw_id: Vec<u8>,
    client_data: Vec<u8>,
    response: &'a Value,
}

fn open<'a>(rp: &RelyingParty, credential: &'a Value) -> Result<Envelope<'a>, PasskeyError> {
    let id = text(credential, "id")?.to_string();
    let raw_id = bytes(credential, "rawId")?;
    let kind = text(credential, "type")?;
    let response = credential.get("response").ok_or(PasskeyError::Malformed)?;
    let client_data = bytes(response, "clientDataJSON")?;
    let client: Value = serde_json::from_slice(&client_data).map_err(|_| PasskeyError::Malformed)?;
    if URL_SAFE_NO_PAD.encode(&raw_id) != id {
        return Err(rejected("id and rawId differ"));
    }
    if kind != "public-key" {
        return Err(rejected("unexpected credential type"));
    }
    // webauthn-rs-core compares parsed URLs, which treats "https://host" and "https://host/" as the same
    if text(&client, "origin")? != rp.origin {
        return Err(rejected("unexpected origin"));
    }
    if let Some(binding) = client.get("tokenBinding").filter(|b| b.is_object())
        && !matches!(text(binding, "status")?, "supported" | "present")
    {
        return Err(rejected("unexpected token binding"));
    }
    Ok(Envelope { id, raw_id, client_data, response })
}

/// Check a sign-in with a stored passkey and return its new sign count.
pub fn verify_login(
    rp: &RelyingParty,
    credential: &Value,
    challenge: &[u8],
    stored: &StoredPasskey,
) -> Result<u32, PasskeyError> {
    let Envelope { id, raw_id, client_data, response } = open(rp, credential)?;
    let authenticator_data = bytes(response, "authenticatorData")?;
    let signature = bytes(response, "signature")?;
    let flags = *authenticator_data.get(32).ok_or(PasskeyError::Malformed)?;
    let stored_id = BASE64URL.decode(&stored.id).map_err(|_| PasskeyError::Malformed)?;

    let key = match load_key(stored)? {
        Key::Common(key) => key,
        Key::EdDsa(key) => {
            let stored_id = CredentialId(stored_id);
            let state = passkey_auth::AuthenticationState {
                challenge: Challenge(challenge.to_vec()),
                allow_credentials: vec![stored_id.clone()],
                created_at: 0, // we expire challenges ourselves
                user_handle: None,
            };
            let response = passkey_auth::AuthenticationResponse {
                id,
                authenticator_data: URL_SAFE_NO_PAD.encode(authenticator_data),
                signature: URL_SAFE_NO_PAD.encode(signature),
                client_data_json: URL_SAFE_NO_PAD.encode(client_data),
                user_handle: None,
            };
            // with no stored backup flags, it accepts either eligibility, like the code below
            let known = PasskeyCredential::new(stored_id, CosePublicKey(key), stored.count);
            return Ok(eddsa_core(rp)?.finish_authentication(&state, &response, &known)?.new_counter);
        }
    };
    let known = Credential {
        cred_id: stored_id,
        cred: key,
        counter: stored.count,
        transports: None,
        user_verified: true, // registration has always required it
        // Not stored. The signature covers this flag, so it's only trusted if the sign-in is valid. Like Python,
        // this doesn't compare it with earlier sign-ins; the library still refuses "backed up but not eligible".
        backup_eligible: flags & BACKUP_ELIGIBLE != 0,
        backup_state: false, // the library only uses this to report a change
        registration_policy: UserVerificationPolicy::Required,
        extensions: RegisteredExtensions::none(),
        attestation: ParsedAttestation::default(),
        attestation_format: AttestationFormat::None,
    };
    let response = PublicKeyCredential {
        id,
        raw_id,
        response: AuthenticatorAssertionResponseRaw {
            authenticator_data,
            client_data_json: client_data,
            signature,
            user_handle: None, // the passkey's ID identifies the account
        },
        extensions: Default::default(),
        type_: "public-key".into(),
    };

    let core = core(rp)?;
    let builder = core.new_challenge_authenticate_builder(vec![], Some(UserVerificationPolicy::Required))?;
    let (_, state) = core.generate_challenge_authenticate(builder)?;
    let state: AuthenticationState = with_challenge(&state, challenge)?;
    Ok(core.authenticate_single_credential(&response, &state, &known)?.counter())
}

/// Check a new passkey and return the fields to store.
pub fn verify_registration(
    rp: &RelyingParty,
    credential: &Value,
    challenge: &[u8],
) -> Result<StoredPasskey, PasskeyError> {
    let Envelope { id, raw_id, client_data, response } = open(rp, credential)?;
    let attestation_object = bytes(response, "attestationObject")?;
    let (format, key) = attested_key(&attestation_object)?;
    if !ATTESTATION_FORMATS.contains(&format.as_str()) {
        return Err(PasskeyError::AttestationFormat(format));
    }
    if let Key::EdDsa(_) = parse_key(key.clone())? {
        let state = passkey_auth::RegistrationState {
            challenge: Challenge(challenge.to_vec()),
            user_id: vec![],
            created_at: 0, // we expire challenges ourselves
        };
        let response = passkey_auth::RegistrationResponse {
            id,
            transports: vec![],
            attestation_object: URL_SAFE_NO_PAD.encode(attestation_object),
            client_data_json: URL_SAFE_NO_PAD.encode(client_data),
        };
        let verified = eddsa_core(rp)?.finish_registration(&state, &response)?;
        return Ok(StoredPasskey {
            id: URL_SAFE_NO_PAD.encode(verified.id.0),
            key: URL_SAFE_NO_PAD.encode(verified.public_key_cose.0),
            count: verified.counter,
        });
    }
    let response = RegisterPublicKeyCredential {
        id,
        raw_id,
        response: AuthenticatorAttestationResponseRaw {
            attestation_object,
            client_data_json: client_data,
            transports: None,
        },
        type_: "public-key".into(),
        extensions: Default::default(),
    };

    let core = core(rp)?;
    let builder = core
        .new_challenge_register_builder(b"unused", "unused", "unused")?
        .user_verification_policy(UserVerificationPolicy::Required)
        .credential_algorithms(ALGORITHMS.to_vec())
        .require_resident_key(true);
    let (_, state) = core.generate_challenge_register(builder)?;
    let state: RegistrationState = with_challenge(&state, challenge)?;
    let verified = core.register_credential(&response, &state, None)?;
    Ok(StoredPasskey {
        id: URL_SAFE_NO_PAD.encode(&verified.cred_id),
        key: URL_SAFE_NO_PAD.encode(key),
        count: verified.counter,
    })
}

/// The attestation format and raw COSE key. `webauthn-rs-core` returns only a parsed key, but `users.json` stores the raw one.
fn attested_key(attestation_object: &[u8]) -> Result<(String, Vec<u8>), PasskeyError> {
    use serde_cbor_2::Value as Cbor;
    let Ok(Cbor::Map(object)) = serde_cbor_2::from_slice(attestation_object) else {
        return Err(PasskeyError::Malformed);
    };
    let field = |name: &str| object.get(&Cbor::Text(name.into()));
    let (Some(Cbor::Text(format)), Some(Cbor::Bytes(auth_data))) = (field("fmt"), field("authData")) else {
        return Err(PasskeyError::Malformed);
    };
    // RP ID hash (32), flags (1), count (4), AAGUID (16), credential ID length (2), credential ID, then the key
    let id_len = auth_data.get(53..55).ok_or(PasskeyError::Malformed)?;
    let start = 55 + usize::from(u16::from_be_bytes([id_len[0], id_len[1]]));
    let rest = auth_data.get(start..).ok_or(PasskeyError::Malformed)?;
    let mut keys = serde_cbor_2::Deserializer::from_slice(rest).into_iter::<Cbor>();
    keys.next().and_then(Result::ok).ok_or(PasskeyError::Malformed)?;
    Ok((format.clone(), rest[..keys.byte_offset()].to_vec()))
}

// ---------- challenges ----------

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Purpose {
    Login,
    Add,
}

const CHALLENGE_SECONDS: f64 = 300.0;

struct Issued {
    purpose: Purpose,
    /// The account adding a passkey. Nobody is signed in yet when signing in.
    user: Option<String>,
    expires: f64,
}

/// Challenges waiting for a response. Times are in seconds.
#[derive(Default)]
pub struct Challenges {
    issued: Mutex<HashMap<Vec<u8>, Issued>>,
}

impl Challenges {
    #[cfg(test)]
    fn len(&self) -> usize {
        self.issued.lock().unwrap().len()
    }

    pub fn issue(&self, purpose: Purpose, user: Option<&str>, now: f64) -> Result<[u8; 32], AppError> {
        let challenge = random::<32>()?;
        let mut issued = self.issued.lock().unwrap_or_else(PoisonError::into_inner);
        issued.retain(|_, entry| entry.expires >= now);
        let entry = Issued { purpose, user: user.map(Into::into), expires: now + CHALLENGE_SECONDS };
        issued.insert(challenge.to_vec(), entry);
        Ok(challenge)
    }

    /// The challenge this response answers, if it was issued for this purpose and account. Any answer uses it up.
    pub fn take(
        &self,
        credential: &Value,
        purpose: Purpose,
        user: Option<&str>,
        now: f64,
    ) -> Result<Option<Vec<u8>>, PasskeyError> {
        let response = credential.get("response").ok_or(PasskeyError::Malformed)?;
        let client = bytes(response, "clientDataJSON")?;
        let client: Value = serde_json::from_slice(&client).map_err(|_| PasskeyError::Malformed)?;
        let challenge = bytes(&client, "challenge")?;
        let entry = self.issued.lock().unwrap_or_else(PoisonError::into_inner).remove(&challenge);
        let valid = entry.is_some_and(|e| e.purpose == purpose && e.user.as_deref() == user && e.expires >= now);
        Ok(valid.then_some(challenge))
    }
}

/// The passkey domain and origin: the address the browser used, as Caddy passed it on.
pub fn relying_party(headers: &HeaderMap) -> RelyingParty {
    let host = headers.get(header::HOST).and_then(|host| host.to_str().ok()).unwrap_or_default();
    let address = host.rsplit('@').next().unwrap_or_default();
    let name = match address.strip_prefix('[') {
        Some(ipv6) => ipv6.split(']').next(),
        None => address.split(':').next(),
    };
    let scheme = if is_https(headers) { "https" } else { "http" };
    RelyingParty { id: name.unwrap_or_default().to_lowercase(), origin: format!("{scheme}://{host}") }
}

// ---------- routes ----------

pub async fn route(
    app: &AppState,
    peer: SocketAddr,
    headers: &HeaderMap,
    body: Body,
    action: &str,
    user: Option<User>,
) -> Reply {
    let rp = relying_party(headers);
    match action {
        "passkey-login-options" => return login_options(app, &rp),
        "passkey-login" => return login(app, peer, &rp, headers, body).await,
        _ => {}
    }
    let user = user.ok_or_else(AppError::sign_in)?;
    match action {
        "passkey-options" => add_options(app, &rp, &user),
        "passkey-add" => add(app, &rp, &user, headers, body).await,
        "passkey-remove" => remove(app, &user, headers, body).await,
        _ => Err(AppError::not_found("not found")),
    }
}

fn malformed(_: PasskeyError) -> AppError {
    AppError::bad_request("That passkey response is malformed.")
}

fn expired() -> AppError {
    AppError::bad_request("The passkey request expired. Try again.")
}

fn passkeys(user: &Value) -> impl Iterator<Item = &Value> {
    user.get("passkeys").and_then(Value::as_array).into_iter().flatten()
}

fn login_options(app: &AppState, rp: &RelyingParty) -> Reply {
    let challenge = app.challenges.issue(Purpose::Login, None, now())?;
    Ok(json_reply(
        StatusCode::OK,
        &json!({
            "challenge": URL_SAFE_NO_PAD.encode(challenge),
            "timeout": 60000,
            "rpId": rp.id,
            "allowCredentials": [],
            "userVerification": "required", // Face ID, fingerprint or device PIN every time
        }),
    ))
}

async fn login(app: &AppState, peer: SocketAddr, rp: &RelyingParty, headers: &HeaderMap, body: Body) -> Reply {
    let ip = client_ip(headers, peer);
    check_throttle(app, &ip)?;
    let fields = json_body(headers, body).await?;
    let credential = fields.get("credential").unwrap_or(&Value::Null);
    let challenge = app.challenges.take(credential, Purpose::Login, None, now()).map_err(malformed)?;
    let challenge = challenge.ok_or_else(expired)?;

    let failed = |message: &str| {
        app.throttle.note_failure(&ip, now());
        AppError::new(StatusCode::UNAUTHORIZED, message)
    };
    let unknown = || failed("This passkey isn't set up here. Sign in with your password, then add it under Account.");
    let unverified = || failed("That passkey couldn't be verified. Try again, or sign in with your password.");

    let users = app.store.read(JsonFile::Users)?;
    let id = credential.get("id").filter(|id| id.is_string());
    let found = users.iter().find_map(|(key, user)| Some((key, passkeys(user).find(|pk| pk.get("id") == id)?)));
    let (key, passkey) = found.filter(|_| id.is_some()).ok_or_else(unknown)?;
    let verified = StoredPasskey::from_json(passkey)
        .ok_or_else(|| rejected("the stored passkey is invalid"))
        .and_then(|stored| verify_login(rp, credential, &challenge, &stored));
    let new_count = verified.map_err(|e| {
        eprintln!("passkey sign-in rejected: {e}");
        unverified()
    })?;

    let user = app.store.update(|tx| {
        // The file may have changed since: the passkey may be gone, or another sign-in may have raised its count.
        let record = tx.edit(JsonFile::Users)?.get_mut(key).and_then(Value::as_object_mut).ok_or_else(unknown)?;
        let stored = record.get_mut("passkeys").and_then(Value::as_array_mut);
        let stored = stored.into_iter().flatten().find(|pk| pk.get("id") == id).ok_or_else(unknown)?;
        let count = stored["count"].as_u64().unwrap_or(0);
        if (count > 0 || new_count > 0) && u64::from(new_count) <= count {
            return Err(unverified());
        }
        stored["count"] = new_count.into();
        stored["lastUsed"] = now_ms().into();
        Ok(User { key: key.clone(), record: record.clone() })
    })?;
    start_session(app, &user, headers)
}

fn add_options(app: &AppState, rp: &RelyingParty, user: &User) -> Reply {
    let challenge = app.challenges.issue(Purpose::Add, Some(user.id()), now())?;
    let record = Value::Object(user.record.clone());
    let existing: Vec<Value> = passkeys(&record).map(|pk| json!({"id": pk["id"], "type": "public-key"})).collect();
    let algorithms = ALGORITHMS.map(|alg| json!({"type": "public-key", "alg": alg as i64}));
    Ok(json_reply(
        StatusCode::OK,
        &json!({
            "rp": {"name": "Context Reader", "id": rp.id},
            "user": {"id": URL_SAFE_NO_PAD.encode(user.id()), "name": user.name(), "displayName": user.name()},
            "challenge": URL_SAFE_NO_PAD.encode(challenge),
            "pubKeyCredParams": algorithms,
            "timeout": 60000,
            "excludeCredentials": existing,
            "authenticatorSelection": {
                "residentKey": "required",
                "requireResidentKey": true,
                "userVerification": "required",
            },
            "attestation": "none",
        }),
    ))
}

async fn add(app: &AppState, rp: &RelyingParty, user: &User, headers: &HeaderMap, body: Body) -> Reply {
    let fields = json_body(headers, body).await?;
    let credential = fields.get("credential").unwrap_or(&Value::Null);
    let challenge = app.challenges.take(credential, Purpose::Add, Some(user.id()), now()).map_err(malformed)?;
    let new = verify_registration(rp, credential, &challenge.ok_or_else(expired)?).map_err(|e| {
        eprintln!("passkey not added: {e}");
        AppError::bad_request("That passkey couldn't be added. Try again.")
    })?;
    let name = match fields.get("name") {
        None | Some(Value::Null) => String::new(),
        Some(_) => field(&fields, "name"),
    };
    let name = if name.is_empty() { "Passkey" } else { strip(&name) };
    let name: String = name.chars().take(40).collect();
    change_user(app, user, |users, key| {
        if users.values().flat_map(passkeys).any(|pk| pk["id"] == new.id) {
            return Err(AppError::new(StatusCode::CONFLICT, "This passkey is already set up."));
        }
        let passkey = json!({"id": new.id, "key": new.key, "count": new.count, "name": name, "created": now_ms()});
        let record = users.get_mut(key).and_then(Value::as_object_mut).ok_or_else(AppError::sign_in)?;
        match record.entry("passkeys").or_insert_with(|| json!([])) {
            Value::Array(list) => list.push(passkey),
            _ => return Err(AppError::Internal("an account's passkeys in users.json aren't a list".into())),
        }
        Ok(())
    })
}

async fn remove(app: &AppState, user: &User, headers: &HeaderMap, body: Body) -> Reply {
    let id = field(&json_body(headers, body).await?, "id");
    change_user(app, user, |users, key| {
        let record = users.get_mut(key).and_then(Value::as_object_mut).ok_or_else(AppError::sign_in)?;
        if let Some(list) = record.entry("passkeys").or_insert_with(|| json!([])).as_array_mut() {
            list.retain(|pk| pk["id"] != id);
        }
        Ok(())
    })
}

/// Change users.json, then reply with this account as it is now.
fn change_user(app: &AppState, user: &User, change: impl FnOnce(&mut Records, &str) -> Result<(), AppError>) -> Reply {
    let record = app.store.update(|tx| {
        let users = tx.edit(JsonFile::Users)?;
        change(users, &user.key)?;
        users.get(&user.key).and_then(Value::as_object).cloned().ok_or_else(AppError::sign_in)
    })?;
    let user = User { key: user.key.clone(), record };
    Ok(json_reply(StatusCode::OK, &json!({"user": user.public()})))
}

#[cfg(test)]
mod tests;
