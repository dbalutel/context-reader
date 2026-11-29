//! Text rules that have to match Python's, because names and searches already depend on them.

use icu_casemap::CaseMapper;
use serde_json::{Map, Value};

/// Python's `str.casefold()`: full Unicode case folding, so "Straße" and "STRASSE" are the same.
pub fn casefold(text: &str) -> String {
    CaseMapper::new().fold_string(text).into_owned()
}

/// Python's `str.isspace()`, which also counts four old control characters that Rust doesn't.
pub fn is_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

pub fn strip(text: &str) -> &str {
    text.trim_matches(is_space)
}

/// A JSON field as text, or "" when it's missing. Like Python's `str()`, this accepts other simple values too.
pub fn field(fields: &Map<String, Value>, name: &str) -> String {
    match fields.get(name) {
        None => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) => "None".into(),
        Some(Value::Bool(true)) => "True".into(),
        Some(Value::Bool(false)) => "False".into(),
        Some(other) => other.to_string(),
    }
}

/// Whether a field has a value that Python counts as true: not missing, null, false, zero or empty.
pub fn is_set(fields: &Map<String, Value>, name: &str) -> bool {
    match fields.get(name) {
        None | Some(Value::Null | Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(Value::Number(number)) => number.as_f64() != Some(0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(fields)) => !fields.is_empty(),
    }
}

/// A field as text, or `default` if it isn't set.
pub fn field_or(fields: &Map<String, Value>, name: &str, default: &str) -> String {
    if is_set(fields, name) { field(fields, name) } else { default.into() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn spaces_match_python() {
        let python = [
            0x9, 0xa, 0xb, 0xc, 0xd, 0x1c, 0x1d, 0x1e, 0x1f, 0x20, 0x85, 0xa0, 0x1680, 0x2000, 0x2001, 0x2002, 0x2003,
            0x2004, 0x2005, 0x2006, 0x2007, 0x2008, 0x2009, 0x200a, 0x2028, 0x2029, 0x202f, 0x205f, 0x3000,
        ];
        let ours: Vec<u32> = (0..0x3001).filter(|&c| char::from_u32(c).is_some_and(is_space)).collect();
        assert_eq!(ours, python);
        assert_eq!(strip("\u{1c} a b\u{a0}\n"), "a b");
    }

    #[test]
    fn fields_become_text() {
        let json = json!({"text": " a ", "number": 12, "null": null, "yes": true});
        let fields = json.as_object().unwrap();
        let got: Vec<String> = ["text", "number", "null", "yes", "missing"].map(|name| field(fields, name)).into();
        assert_eq!(got, [" a ", "12", "None", "True", ""]);
    }
}
