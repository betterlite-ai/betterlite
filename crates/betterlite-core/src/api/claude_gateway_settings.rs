use betterlite_config::sections::claude_gateway_policy::ManagedSettings;
use betterlite_logging::python_json;
use betterlite_models::decisions::Json;
use sha2::{Digest as _, Sha256};

mod tests;

const CHECKSUM_PREFIX: &str = "sha256:";

// managed_settings reads request.headers.If-None-Match with no default: an absent header is None, and any value compares verbatim
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClaudeGatewaySettingsInput<'settings> {
    pub managed_settings: Option<&'settings ManagedSettings>,
    pub if_none_match: Option<&'settings str>,
}

// _ManagedSettingsBody: uuid and checksum both carry the checksum, and settings keep their configured order
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagedSettingsRecord {
    pub uuid: String,
    pub checksum: String,
    pub settings: ManagedSettings,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClaudeGatewaySettingsResult {
    NotConfigured,
    NotModified { etag: String },
    Configured { body: String, etag: String },
}

impl ManagedSettingsRecord {
    // _ManagedSettingsBody.model_dump_json(): compact separators, raw UTF-8 and Python's number text
    fn json_text(&self) -> String {
        let mut out = String::new();
        out.push_str("{\"uuid\":");
        out.push_str(&python_json::dumps(&Json::Text(self.uuid.clone())));
        out.push_str(",\"checksum\":");
        out.push_str(&python_json::dumps(&Json::Text(self.checksum.clone())));
        out.push_str(",\"settings\":");
        Render::Body.object(&mut out, &self.settings);
        out.push('}');
        out
    }
}

impl ClaudeGatewaySettingsInput<'_> {
    // managed_settings: a configured mapping answers its record, an absent one the bodyless 404
    #[must_use]
    pub fn run(&self) -> ClaudeGatewaySettingsResult {
        let Some(settings) = self.managed_settings else {
            return ClaudeGatewaySettingsResult::NotConfigured;
        };
        let checksum = checksum_text(settings);
        let etag = format!("\"{checksum}\"");
        if self.if_none_match == Some(etag.as_str()) {
            return ClaudeGatewaySettingsResult::NotModified { etag };
        }
        let record = ManagedSettingsRecord {
            uuid: checksum.clone(),
            checksum,
            settings: settings.clone(),
        };
        ClaudeGatewaySettingsResult::Configured {
            body: record.json_text(),
            etag,
        }
    }
}

// json.dumps(settings, sort_keys=True, separators=(",", ":")): the text hashlib.sha256 hashes
fn checksum_text(settings: &ManagedSettings) -> String {
    let mut canonical = String::new();
    Render::Canonical.object(&mut canonical, settings);
    let digest = Sha256::digest(canonical.as_bytes());
    format!("{CHECKSUM_PREFIX}{}", hex::encode(digest))
}

// one traversal renders both spellings: Canonical sorts each object and ascii-escapes text, Body keeps configured order and raw UTF-8
#[derive(Clone, Copy)]
enum Render {
    Canonical,
    Body,
}

impl Render {
    fn text(self, out: &mut String, text: &str) {
        match self {
            Render::Canonical => out.push_str(&python_json::dumps(&Json::Text(text.to_owned()))),
            Render::Body => push_raw_text(out, text),
        }
    }

    fn object(self, out: &mut String, fields: &ManagedSettings) {
        let mut ordered: Vec<(&String, &Json)> = fields.iter().collect();
        if let Render::Canonical = self {
            ordered.sort_unstable_by(|left, right| left.0.cmp(right.0));
        }
        out.push('{');
        for (position, (key, value)) in ordered.into_iter().enumerate() {
            if position != 0_usize {
                out.push(',');
            }
            self.text(out, key);
            out.push(':');
            self.value(out, value);
        }
        out.push('}');
    }

    fn value(self, out: &mut String, value: &Json) {
        match value {
            Json::Object(fields) => self.object(out, fields),
            Json::List(items) => self.list(out, items),
            Json::Text(text) => self.text(out, text),
            Json::Null | Json::Bool(_) | Json::Number(_) => {
                out.push_str(&python_json::dumps(value))
            }
        }
    }

    fn list(self, out: &mut String, items: &[Json]) {
        out.push('[');
        for (position, item) in items.iter().enumerate() {
            if position != 0_usize {
                out.push(',');
            }
            self.value(out, item);
        }
        out.push(']');
    }
}

// json.dumps(ensure_ascii=False): the escape set pydantic's model_dump_json writes, and every other character raw
fn push_raw_text(out: &mut String, text: &str) {
    out.push('"');
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            other if other < ' ' => {
                out.push_str("\\u");
                for shift in [12_u32, 8_u32, 4_u32, 0_u32] {
                    out.extend(char::from_digit((u32::from(other) >> shift) & 0xf_u32, 16));
                }
            }
            other => out.push(other),
        }
    }
    out.push('"');
}
