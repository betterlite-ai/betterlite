use betterlite_models::decisions::Json;
use betterlite_redact::structured::{REDACTED, SensitiveDataMasker, mask_credentials_in_payload};
use indexmap::IndexMap;
use percent_encoding::percent_decode_str;
use serde::Serialize;

const API_BASE_MASK: &str = "*****";
const URL_IGNORED: [char; 3] = ['\t', '\r', '\n'];
const SHORT_VALUE_MASK: &str = "*****";
const MIDDLE_MASK: &str = "****";
const UNMASKED_CHARS: usize = 4;
const EDGE_CHARS: usize = 2;
const NESTING_LIMIT: usize = 20;
const SENSITIVE_KEYWORDS: [&str; 8] = [
    "authorization",
    "token",
    "key",
    "secret",
    "vertex_credentials",
    "credentials",
    "password",
    "passwd",
];

// LiteLLM slices by code point, so the tail is taken by chars and never by bytes
fn last_chars(text: &str, count: usize) -> String {
    let mut tail: Vec<char> = text.chars().rev().take(count).collect();
    tail.reverse();
    tail.into_iter().collect()
}

#[must_use]
pub fn mask_api_base(api_base: &str) -> String {
    // Re-serializing a parsed URL would normalize the host, port and escapes and miss malformed bases.
    let (base, fragment) = api_base.split_at(api_base.find('#').unwrap_or(api_base.len()));
    if !base.contains(['=', '@']) {
        return api_base.to_owned();
    }
    let mut masked = String::with_capacity(api_base.len());
    let starts_with_fields = base
        .split_once('=')
        .is_some_and(|(name, _)| !name.contains([':', '/', '?']));
    if starts_with_fields {
        append_query(&mut masked, base, false);
    } else if let Some((location, query)) = base.split_once('?') {
        append_location(&mut masked, location);
        masked.push('?');
        append_query(&mut masked, query, true);
    } else {
        append_location(&mut masked, base);
    }
    masked.push_str(fragment);
    masked
}

fn append_location(masked: &mut String, location: &str) {
    let trimmed = location.trim_start_matches(|character| character <= ' ');
    let (scheme, tail) = trimmed
        .split_once(':')
        .filter(|(candidate, _)| !candidate.contains('/'))
        .unwrap_or(("", trimmed));
    let clean_scheme = scheme.replace(URL_IGNORED, "");
    // URL parsers accept any number of slashes and backslashes before these schemes' hosts.
    let special = ["http", "https", "ws", "wss", "ftp"]
        .iter()
        .any(|name| clean_scheme.eq_ignore_ascii_case(name));
    let rest = if special {
        tail.trim_start_matches(['/', '\\', '\t', '\r', '\n'])
    } else if let Some(after_slashes) = tail
        .trim_start_matches(URL_IGNORED)
        .strip_prefix('/')
        .and_then(|next| next.trim_start_matches(URL_IGNORED).strip_prefix('/'))
    {
        after_slashes
    } else {
        masked.push_str(location);
        return;
    };
    let end = if special || clean_scheme.eq_ignore_ascii_case("file") {
        rest.find(['/', '\\'])
    } else {
        rest.find('/')
    };
    let (authority, path) = rest.split_at(end.unwrap_or(rest.len()));
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    masked.push_str(location.strip_suffix(rest).unwrap_or_default());
    masked.push_str(host);
    masked.push_str(path);
}

fn sensitive_name(name: &str, classifier: &SensitiveDataMasker) -> bool {
    let clean = name.replace(URL_IGNORED, "");
    let decoded = percent_decode_str(&clean).decode_utf8_lossy();
    classifier.is_sensitive_key(&decoded, &[])
}

fn credential_value<'field>(
    field: &'field str,
    classifier: &SensitiveDataMasker,
) -> Option<&'field str> {
    let mut pending = vec![field];
    while let Some(assignment) = pending.pop() {
        let (name, value) = assignment.split_once('=')?;
        if sensitive_name(name, classifier) {
            return Some(value);
        }
        if let Some((_, query)) = value.split_once('?') {
            pending.push(query);
        }
    }
    None
}

fn append_credential(masked: &mut String, field: &str, value: &str) {
    masked.push_str(field.strip_suffix(value).unwrap_or_default());
    masked.push_str(API_BASE_MASK);
}

fn append_bare_credential(masked: &mut String, suffix: &str, classifier: &SensitiveDataMasker) {
    // A bare credential can precede a query, but its own suffix must stay hidden.
    let Some((name, value)) = suffix.split_once('=') else {
        return;
    };
    if sensitive_name(name, classifier) {
        masked.push('?');
        append_credential(masked, suffix, value);
    }
}

fn append_query(masked: &mut String, query: &str, mut in_query: bool) {
    let classifier =
        SensitiveDataMasker::with_patterns(["apikey", "sig", "signature"], Vec::<String>::new());
    for (index, field) in query.split('&').enumerate() {
        if index != 0 {
            masked.push('&');
        }
        let assignment = if let Some((prefix, suffix)) = field.split_once('?').filter(|_| !in_query)
        {
            in_query = true;
            if let Some(value) = credential_value(prefix, &classifier) {
                append_credential(masked, prefix, value);
                append_bare_credential(masked, suffix, &classifier);
                continue;
            }
            masked.push_str(prefix);
            masked.push('?');
            suffix
        } else {
            field
        };
        if let Some(value) = credential_value(assignment, &classifier) {
            append_credential(masked, assignment, value);
        } else {
            masked.push_str(assignment);
        }
    }
}

fn mask_value(value: &Json, depth: usize) -> Json {
    match value {
        Json::Object(_) if depth >= NESTING_LIMIT => value.clone(),
        Json::Object(inner) => Json::Object(mask_level(inner, depth.saturating_add(1))),
        Json::Text(text) if text.chars().count() <= UNMASKED_CHARS => {
            Json::Text(SHORT_VALUE_MASK.to_owned())
        }
        Json::Text(text) => Json::Text(format!(
            "{}{MIDDLE_MASK}{}",
            text.chars().take(EDGE_CHARS).collect::<String>(),
            last_chars(text, EDGE_CHARS)
        )),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) => value.clone(),
    }
}

fn mask_level(values: &IndexMap<String, Json>, depth: usize) -> IndexMap<String, Json> {
    let mut masked = IndexMap::new();
    for (name, value) in values {
        let lowered = name.to_lowercase();
        let sensitive = SENSITIVE_KEYWORDS
            .iter()
            .any(|keyword| lowered.contains(keyword));
        let shown = if sensitive {
            mask_value(value, depth)
        } else {
            value.clone()
        };
        masked.insert(name.clone(), shown);
    }
    masked
}

#[must_use]
pub fn masked_headers(
    headers: &IndexMap<String, Json>,
    ignore_sensitive_headers: bool,
) -> IndexMap<String, Json> {
    if ignore_sensitive_headers {
        return headers.clone();
    }
    mask_level(headers, 0)
}

fn masked_payload<Entry>(entry: &Entry) -> Result<Json, serde_json::Error>
where
    Entry: Serialize,
{
    let encoded = serde_json::to_value(entry)?;
    // decoding through text keeps an integer past u64 that the untagged enum refuses from a value
    let masked = mask_credentials_in_payload(&encoded);
    serde_json::from_str(&serde_json::to_string(&masked)?)
}

// serde_json sorts the keys of what the payload masker returns, so an entry with no credential keeps its own order
fn mask_entry(entry: &mut Json) -> Result<(), serde_json::Error> {
    let masked = masked_payload(entry)?;
    if masked != *entry {
        *entry = masked;
    }
    Ok(())
}

pub(super) fn masked_extra_field(name: &str, value: &Json) -> Result<Json, serde_json::Error> {
    // Include the name for top-level credentials. Past the work limit the whole wrapper is redacted.
    if let Json::Object(mut fields) = masked_payload(&IndexMap::from([(name, value)]))?
        && let Some(shown) = fields.shift_remove(name)
    {
        return Ok(shown);
    }
    Ok(Json::Text(REDACTED.to_owned()))
}

// Providers merge extra_body before logging, so use the original names but the final values.
pub fn mask_extra_fields<'name, Names>(
    body: &mut IndexMap<String, Json>,
    names: Names,
) -> Result<(), serde_json::Error>
where
    Names: IntoIterator<Item = &'name String>,
{
    for name in names {
        let Some(value) = body.get_mut(name) else {
            continue;
        };
        if name == "tools" || name == "mcp_servers" {
            mask_listed_entries(name, value)?;
            continue;
        }
        let shown = masked_extra_field(name, value)?;
        if shown != *value {
            *value = shown;
        }
    }
    Ok(())
}

// The logged optional_params keep extra_body's names after a provider merged its fields into the body
pub fn mask_logged_extra_fields(
    body: &mut IndexMap<String, Json>,
    optional_params: &IndexMap<String, Json>,
) -> Result<(), serde_json::Error> {
    if let Some(Json::Object(extra)) = optional_params.get("extra_body") {
        mask_extra_fields(body, extra.keys())?;
    }
    Ok(())
}

// Function tools carry deep schemas rather than credentials, and the masker collapses anything past depth 10
fn mask_listed_entries(name: &str, value: &mut Json) -> Result<(), serde_json::Error> {
    let Json::List(entries) = value else {
        return Ok(());
    };
    let mcp = Json::Text("mcp".to_owned());
    for entry in entries {
        let Json::Object(fields) = &*entry else {
            continue;
        };
        let credential_entry = match name {
            "tools" => fields.get("type") == Some(&mcp),
            "mcp_servers" => true,
            _ => false,
        };
        if credential_entry {
            mask_entry(entry)?;
        }
    }
    Ok(())
}

pub fn masked_tool_credentials(
    params: &IndexMap<String, Json>,
) -> Result<IndexMap<String, Json>, serde_json::Error> {
    let mut masked = params.clone();
    for (name, value) in &mut masked {
        if name == "extra_body" {
            mask_entry(value)?;
        } else {
            mask_listed_entries(name, value)?;
        }
    }
    Ok(masked)
}
