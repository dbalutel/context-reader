//! Passkey (WebAuthn) checks on the fields stored in `users.json`.
//!
//! `webauthn-rs-core` checks ES256 and RS256 passkeys. It rejects every EdDSA key, so `passkey-auth`, a much newer
//! library pinned to the version we reviewed, checks those and nothing else.

use std::time::Duration;

use base64::{
    Engine, alphabet,
    engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig, general_purpose::URL_SAFE_NO_PAD},
};
use passkey_auth::{Challenge, CosePublicKey, CredentialId, PasskeyCredential, Webauthn};
use serde_json::Value;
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

fn eddsa_core(rp: &RelyingParty) -> Webauthn {
    Webauthn::new(&rp.id, "Context Reader", &rp.origin).require_user_verification(true)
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
            return Ok(eddsa_core(rp).finish_authentication(&state, &response, &known)?.new_counter);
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
        let verified = eddsa_core(rp).finish_registration(&state, &response)?;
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

#[cfg(test)]
mod tests;
