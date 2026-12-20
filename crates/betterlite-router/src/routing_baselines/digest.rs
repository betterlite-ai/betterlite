use betterlite_models::decisions::Json;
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
        Json::List(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_json(item, out);
            }
            out.push(']');
        }
        Json::Object(fields) => {
            let mut keys: Vec<&String> = fields.keys().collect();
            keys.sort_unstable();
            out.push('{');
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&quoted(key));
                out.push(':');
                write_json(&fields[key.as_str()], out);
            }
            out.push('}');
        }
    }
}

// json.dumps escapes every non-ASCII code point by default, so a digest of a non-ASCII value still matches.
fn quoted(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            character if (character as u32) < 0x20 || (character as u32) > 0x7e => {
                let mut units = [0_u16; 2];
                for unit in character.encode_utf16(&mut units).iter().copied() {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
            character => out.push(character),
        }
    }
    out.push('"');
    out
}
