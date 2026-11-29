//! Cases come from tests/compat/make_passkeys.py, which checks them against Python. Needs .venv (see README).

use std::{process::Command, sync::LazyLock};

use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

/// Made once per test run. Not saved in the repo, where random keys look like leaked secrets.
fn cases() -> Value {
    static CASES: LazyLock<Value> = LazyLock::new(|| {
        let root = env!("CARGO_MANIFEST_DIR");
        let output = Command::new(format!("{root}/.venv/bin/python"))
            .arg(format!("{root}/tests/compat/make_passkeys.py"))
            .output()
            .expect("couldn't run .venv/bin/python");
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        serde_json::from_slice(&output.stdout).unwrap()
    });
    CASES.clone()
}

fn rp(cases: &Value) -> RelyingParty {
    RelyingParty { id: cases["rpId"].as_str().unwrap().into(), origin: cases["origin"].as_str().unwrap().into() }
}

fn stored(value: &Value) -> StoredPasskey {
    StoredPasskey {
        id: value["id"].as_str().unwrap().into(),
        key: value["key"].as_str().unwrap().into(),
        count: value["count"].as_u64().unwrap() as u32,
    }
}

fn challenge(case: &Value) -> Vec<u8> {
    URL_SAFE_NO_PAD.decode(case["challenge"].as_str().unwrap()).unwrap()
}

fn login(all: &Value, case: &Value) -> Result<u32, PasskeyError> {
    verify_login(&rp(all), &case["credential"], &challenge(case), &stored(&case["stored"]))
}

fn rejected(name: &str) -> Result<u32, PasskeyError> {
    let all = cases();
    let case = all["rejectedLogins"].as_array().unwrap().iter().find(|c| c["name"] == name);
    login(&all, case.unwrap_or_else(|| panic!("no case {name:?}")))
}

/// Checks the case for every key type, since EdDSA has its own verifier.
fn assert_verifier_refused(name: &str) {
    for alg in ["EdDSA", "ES256", "RS256"] {
        assert_case_refused(&format!("{alg} {name}"));
    }
}

fn assert_case_refused(name: &str) {
    match rejected(name) {
        Err(PasskeyError::Rejected(reason)) => {
            assert_ne!(reason, "not implemented", "{name}");
        }
        other => panic!("{name}: {other:?}"),
    }
}

#[test]
fn python_passkeys_sign_in() {
    let all = cases();
    for case in all["logins"].as_array().unwrap() {
        let expected = case["newCount"].as_u64().unwrap() as u32;
        assert_eq!(login(&all, case), Ok(expected), "{}", case["name"]);
    }
}

#[test]
fn python_keys_load() {
    for case in cases()["logins"].as_array().unwrap() {
        assert!(load_key(&stored(&case["stored"])).is_ok(), "{}", case["name"]);
    }
}

#[test]
fn rejects_changed_login() {
    for name in [
        "changed signature",
        "wrong challenge",
        "wrong type",
        "wrong origin",
        "wrong port",
        "origin with trailing slash",
        "wrong RP ID",
        "user not present",
        "user not verified",
        "different id and rawId",
        "bad token binding",
    ] {
        assert_verifier_refused(name);
    }
}

#[test]
fn rejects_old_count() {
    for name in ["count 5 to 5", "count 5 to 4", "count 5 to 0"] {
        assert_verifier_refused(name);
    }
}

#[test]
fn rejects_backed_up_but_not_eligible() {
    assert_verifier_refused("backed up but not eligible");
}

#[test]
fn rejects_another_passkeys_key() {
    let all = cases();
    let logins = all["logins"].as_array().unwrap();
    let find = |name: &str| logins.iter().find(|c| c["name"] == name).unwrap();
    let (a, b) = (find("ES256"), find("synced ES256"));
    let wrong_key = StoredPasskey { key: stored(&b["stored"]).key, ..stored(&a["stored"]) };
    let result = verify_login(&rp(&all), &a["credential"], &challenge(a), &wrong_key);
    assert!(matches!(&result, Err(PasskeyError::Rejected(r)) if r != "not implemented"), "{result:?}");
}

#[test]
fn malformed_responses_are_errors() {
    let all = cases();
    let good = &all["logins"][1];
    for bad in [json!(null), json!("nope"), json!({}), json!({"id": 1, "response": []})] {
        let result = verify_login(&rp(&all), &bad, &challenge(good), &stored(&good["stored"]));
        assert_eq!(result, Err(PasskeyError::Malformed), "{bad}");
        assert_eq!(verify_registration(&rp(&all), &bad, &challenge(good)), Err(PasskeyError::Malformed), "{bad}");
    }
}

#[test]
fn attestation_policy() {
    let all = cases();
    for case in all["registrations"].as_array().unwrap() {
        let result = verify_registration(&rp(&all), &case["credential"], &challenge(case));
        assert_eq!(result, Ok(stored(&case["stored"])), "{}", case["name"]);
    }
    for case in all["refusedFormats"].as_array().unwrap() {
        let result = verify_registration(&rp(&all), &case["credential"], &challenge(case));
        let format = case["name"].as_str().unwrap().to_string();
        assert_eq!(result, Err(PasskeyError::AttestationFormat(format)));
    }
}

/// Not a check on its own: verify_rust_passkeys.py runs this to register its passkeys in Rust.
#[test]
#[ignore = "run by tests/compat/verify_rust_passkeys.py"]
fn register_for_python() {
    let path = |name| std::env::var(name).unwrap_or_else(|_| panic!("{name} isn't set"));
    let input: Value = serde_json::from_slice(&std::fs::read(path("PASSKEYS_IN")).unwrap()).unwrap();
    let stored: Vec<Value> = input["registrations"]
        .as_array()
        .unwrap()
        .iter()
        .map(|case| {
            let new = verify_registration(&rp(&input), &case["credential"], &challenge(case)).unwrap();
            json!({"id": new.id, "key": new.key, "count": new.count})
        })
        .collect();
    std::fs::write(path("PASSKEYS_OUT"), serde_json::to_vec(&stored).unwrap()).unwrap();
}

/// The part of a browser's response that says which challenge it answers.
fn answering(challenge: &[u8]) -> Value {
    let client = json!({"challenge": URL_SAFE_NO_PAD.encode(challenge)}).to_string();
    json!({"response": {"clientDataJSON": URL_SAFE_NO_PAD.encode(client)}})
}

#[test]
fn challenge_is_single_use_and_expires() {
    use Purpose::{Add, Login};
    let challenges = Challenges::default();
    let ann = Some("ann");
    let issue = |purpose, user| challenges.issue(purpose, user, 1000.0).unwrap();
    let take =
        |challenge: &[u8], purpose, user, now| challenges.take(&answering(challenge), purpose, user, now).unwrap();

    let first = issue(Login, None);
    assert_ne!(first, issue(Login, None));
    assert_eq!(take(&first, Login, None, 1001.0), Some(first.to_vec()));
    assert_eq!(take(&first, Login, None, 1001.0), None, "each works once");

    let last_moment = issue(Add, ann);
    assert_eq!(take(&last_moment, Add, ann, 1300.0), Some(last_moment.to_vec()));
    let expired = issue(Add, ann);
    assert_eq!(take(&expired, Add, ann, 1300.1), None);

    // a wrong purpose or account uses it up too
    for (purpose, user) in [(Login, None), (Login, ann), (Add, Some("bob")), (Add, None)] {
        let challenge = issue(Add, ann);
        assert_eq!(take(&challenge, purpose, user, 1001.0), None, "{purpose:?} {user:?}");
        assert_eq!(take(&challenge, Add, ann, 1001.0), None, "{purpose:?} {user:?}");
    }
    assert_eq!(take(&[7; 32], Login, None, 1001.0), None, "never issued");
}

#[test]
fn expired_challenges_are_forgotten() {
    let challenges = Challenges::default();
    for i in 0..50 {
        challenges.issue(Purpose::Login, None, f64::from(i)).unwrap();
    }
    assert_eq!(challenges.len(), 50);
    challenges.issue(Purpose::Login, None, 325.0).unwrap();
    assert_eq!(challenges.len(), 26, "those issued at 25 to 49 seconds, and the new one");
}

#[test]
fn malformed_challenges_are_errors() {
    let not_json = json!({"response": {"clientDataJSON": URL_SAFE_NO_PAD.encode("nope")}});
    let not_text = json!({"response": {"clientDataJSON": URL_SAFE_NO_PAD.encode(r#"{"challenge": 5}"#)}});
    for bad in [json!(null), json!("nope"), json!({}), json!({"response": {"clientDataJSON": "!"}}), not_json, not_text]
    {
        let result = Challenges::default().take(&bad, Purpose::Login, None, 0.0);
        assert_eq!(result, Err(PasskeyError::Malformed), "{bad}");
    }
}

#[test]
fn relying_party_matches_python() {
    // (Host header, Python's urlsplit(f"//{host}").hostname)
    for (host, id) in [
        ("Reader.Example:8443", "reader.example"),
        ("localhost", "localhost"),
        ("[::1]:80", "::1"),
        ("", ""),
        ("a@b:1", "b"),
    ] {
        for (proto, scheme) in [("https", "https"), ("http", "http"), ("", "http")] {
            let mut headers = HeaderMap::new();
            headers.insert("host", host.parse().unwrap());
            headers.insert("x-forwarded-proto", proto.parse().unwrap());
            let rp = relying_party(&headers);
            assert_eq!((rp.id.as_str(), rp.origin), (id, format!("{scheme}://{host}")));
        }
    }
    assert_eq!(relying_party(&HeaderMap::new()).origin, "http://");
}

#[test]
fn odd_addresses_are_refused() {
    let all = cases();
    for name in ["EdDSA", "ES256"] {
        let case = all["logins"].as_array().unwrap().iter().find(|c| c["name"] == name).unwrap();
        for (id, origin) in [("::1", "https://[::1]"), ("", "https://"), ("a/b", "nonsense")] {
            let rp = RelyingParty { id: id.into(), origin: origin.into() };
            let mut credential = case["credential"].clone();
            let client = json!({"type": "webauthn.get", "challenge": case["challenge"], "origin": origin});
            credential["response"]["clientDataJSON"] = URL_SAFE_NO_PAD.encode(client.to_string()).into();
            let result = verify_login(&rp, &credential, &challenge(case), &stored(&case["stored"]));
            assert!(matches!(result, Err(PasskeyError::Rejected(_))), "{name} {origin}: {result:?}");
        }
    }
}
