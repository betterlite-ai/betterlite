use betterlite_models::decisions::Json;
use betterlite_redact::structured::SensitiveDataMasker;
use indexmap::IndexMap;
use percent_encoding::percent_decode_str;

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
    let classifier =
        SensitiveDataMasker::with_patterns(["apikey", "sig", "signature"], Vec::<String>::new());
    let mut masked = String::with_capacity(api_base.len());
    let starts_with_fields = base
        .split_once('=')
        .is_some_and(|(name, _)| !name.contains([':', '/', '?']));
    if starts_with_fields {
        append_bare_fields(&mut masked, base, &classifier);
    } else if let Some((location, query)) = base.split_once('?') {
        append_location(&mut masked, location);
        masked.push('?');
        append_query(&mut masked, query, &classifier);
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

fn append_bare_fields(masked: &mut String, mut fields: &str, classifier: &SensitiveDataMasker) {
    // A '?' inside a bare credential stays hidden unless it introduces another assignment.
    while let Some((prefix, query)) = fields.match_indices('?').find_map(|(offset, _)| {
        let (before, remainder) = fields.split_at(offset);
        let after = remainder.strip_prefix('?')?;
        let candidate = after.split(['&', '?']).next()?;
        candidate.contains('=').then_some((before, after))
    }) {
        append_query(masked, prefix, classifier);
        masked.push('?');
        fields = query;
    }
    append_query(masked, fields, classifier);
}

fn append_query(masked: &mut String, query: &str, classifier: &SensitiveDataMasker) {
    for (index, field) in query.split('&').enumerate() {
        if index != 0 {
            masked.push('&');
        }
        let Some((name, value)) = field.split_once('=') else {
            masked.push_str(field);
            continue;
        };
        let clean = name.replace(URL_IGNORED, "");
        let decoded = percent_decode_str(&clean).decode_utf8_lossy();
        let shown = if classifier.is_sensitive_key(&decoded, &[]) {
            API_BASE_MASK
        } else {
            value
        };
        masked.push_str(name);
        masked.push('=');
        masked.push_str(shown);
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
