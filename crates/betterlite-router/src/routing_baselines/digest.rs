use std::fmt::Write as _;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use sha2::{Digest as _, Sha256};

// _digest: sha256 over compact JSON with every object's keys sorted, as json.dumps(sort_keys=True) writes it.
#[must_use]
pub fn canonical_sha256(value: &Json) -> String {
    let mut text = String::new();
    write_json(value, &mut text);
    hex::encode(Sha256::digest(text.as_bytes()))
}

fn write_json(value: &Json, out: &mut String) {
    match value {
        Json::Null => out.push_str("null"),
        Json::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
        Json::Number(number) => out.push_str(&number.to_string()),
        Json::Text(text) => out.push_str(&quoted(text)),
        Json::List(items) => write_list(items, out),
        Json::Object(fields) => write_object(fields, out),
    }
}

fn write_list(items: &[Json], out: &mut String) {
    out.push('[');
    for (index, entry) in items.iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        write_json(entry, out);
    }
    out.push(']');
}

fn write_object(fields: &JsonObject, out: &mut String) {
    let mut entries: Vec<(&String, &Json)> = fields.iter().collect();
    entries.sort_unstable_by(|left, right| left.0.cmp(right.0));
    out.push('{');
    for (index, (key, field_value)) in entries.into_iter().enumerate() {
        if index > 0 {
            out.push(',');
        }
        out.push_str(&quoted(key));
        out.push(':');
        write_json(field_value, out);
    }
    out.push('}');
}

// json.dumps escapes every non-ASCII code point by default, so a digest of a non-ASCII value still matches.
fn quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len().saturating_add(2));
    out.push('"');
    for source in text.chars() {
        match source {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            symbol if !(0x20..=0x7e).contains(&u32::from(symbol)) => {
                push_escaped(symbol, &mut out);
            }
            symbol => out.push(symbol),
        }
    }
    out.push('"');
    out
}

fn push_escaped(character: char, out: &mut String) {
    let mut buffer = [0_u16; 2];
    for code_unit in character.encode_utf16(&mut buffer).iter().copied() {
        if write!(out, "\\u{code_unit:04x}").is_err() {
            return;
        }
    }
}
