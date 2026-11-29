//! Commands for whoever runs the server.

use std::{fs, path::Path};

use serde_json::Value;

use crate::{
    accounts::{NAME_RULE, PASSWORD_RULE, new_password, new_user, valid_name, valid_password},
    http::AppError,
    passkeys::{StoredPasskey, load_key},
    storage::{JsonFile, Records, Store},
    text::casefold,
};

type Outcome = Result<(), String>;

impl From<AppError> for String {
    fn from(e: AppError) -> Self {
        match e {
            AppError::Reply(_, message) | AppError::Internal(message) => message,
        }
    }
}

/// Ask for a password in the terminal without showing it.
fn ask(prompt: &str) -> Result<String, String> {
    rpassword::prompt_password(prompt).map_err(|e| format!("Couldn't read the password: {e}"))
}

pub fn add_user(data: &Path, name: &str) -> Outcome {
    if !valid_name(name) {
        return Err(format!("{NAME_RULE} the name."));
    }
    let store = Store::new(data);
    let key = casefold(name);
    let exists =
        || AppError::bad_request(format!("'{name}' already exists. To reset its password: set-password {name}"));
    if store.read(JsonFile::Users).map_err(AppError::from)?.contains_key(&key) {
        return Err(exists().into());
    }
    let password = ask(&format!("Password for {name}: "))?;
    if !valid_password(&password) {
        return Err(PASSWORD_RULE.into());
    }
    if ask("Same password again: ")? != password {
        return Err("The passwords don't match.".into());
    }
    let (salt, hash) = new_password(&password)?;
    let user = new_user(name, salt, hash)?;
    fs::create_dir_all(data).map_err(|e| format!("{}: {e}", data.display()))?;
    store.update(|tx| {
        let users = tx.edit(JsonFile::Users)?;
        if users.contains_key(&key) {
            return Err(exists()); // created in the app while we were asking
        }
        users.insert(key, user.into());
        Ok(())
    })?;
    println!("Created {name}. They can sign in now, then add a passkey under Account.");
    Ok(())
}

pub fn set_password(data: &Path, name: &str) -> Outcome {
    let store = Store::new(data);
    let key = casefold(name);
    let missing = || AppError::bad_request(format!("No account named '{name}'."));
    let users = store.read(JsonFile::Users).map_err(AppError::from)?;
    let user = users.get(&key).ok_or_else(missing)?;
    let password = ask(&format!("New password for {}: ", user["name"].as_str().unwrap_or(name)))?;
    if !valid_password(&password) {
        return Err(PASSWORD_RULE.into());
    }
    let (salt, hash) = new_password(&password)?;
    store.update(|tx| {
        let user = tx.edit(JsonFile::Users)?.get_mut(&key).and_then(Value::as_object_mut).ok_or_else(missing)?;
        user.insert("salt".into(), salt.into());
        user.insert("hash".into(), hash.into());
        let id = user.get("id").cloned();
        // sign the account out everywhere
        tx.edit(JsonFile::Sessions)?.retain(|_, session| session.get("user") != id.as_ref());
        Ok::<_, AppError>(())
    })?;
    println!("Password changed. Sign in again on each device.");
    Ok(())
}

/// Check that this server can use the data, without changing it. Never prints hashes, keys or session data.
pub fn check_data(data: &Path) -> Outcome {
    let store = Store::new(data);
    let mut problems = Vec::new();
    let mut read = |file| {
        store.read(file).unwrap_or_else(|e| {
            problems.push(e.to_string());
            Records::new()
        })
    };
    let (users, sessions, library) = (read(JsonFile::Users), read(JsonFile::Sessions), read(JsonFile::Library));
    let mut passkeys = 0;
    for (key, user) in &users {
        let text = |name: &str| user.get(name).and_then(Value::as_str);
        if text("id").is_none() || text("name").is_none() {
            problems.push(format!("account '{key}' has no ID or name"));
        }
        if [text("salt"), text("hash")].iter().any(|part| part.is_none_or(|hex| hex::decode(hex).is_err())) {
            problems.push(format!("account '{key}' has no valid password"));
        }
        for passkey in user.get("passkeys").and_then(Value::as_array).into_iter().flatten() {
            passkeys += 1;
            if !StoredPasskey::from_json(passkey).is_some_and(|stored| load_key(&stored).is_ok()) {
                let name = passkey.get("name").and_then(Value::as_str).unwrap_or("unnamed");
                problems.push(format!("account '{key}': the passkey '{name}' can't be used"));
            }
        }
    }
    let count = |n: usize, what: &str| format!("{n} {what}{}", if n == 1 { "" } else { "s" });
    println!("{}, {}", count(users.len(), "account"), count(passkeys, "passkey"));
    println!("{}, {}", count(sessions.len(), "session"), count(library.len(), "book"));
    if problems.is_empty() {
        println!("No problems found.");
        return Ok(());
    }
    Err(format!("{}:\n  {}", count(problems.len(), "problem"), problems.join("\n  ")))
}
