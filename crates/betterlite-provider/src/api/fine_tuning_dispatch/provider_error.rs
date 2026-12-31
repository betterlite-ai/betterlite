use std::borrow::Cow;
use std::collections::BTreeMap;
use std::str::from_utf8;

use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::limits::body_text::{HeaderEncoding, decode_value, header_encoding};
use betterlite_http::proxy::outbound::{OutboundRequest, merge_query};
use betterlite_logging::logging_pre_post::masking::mask_api_base;
use betterlite_models::decisions::Json;
use betterlite_openai::aleph_alpha::adapter::mask_sensitive_info;
use betterlite_openai::request::is_credential_header;
use betterlite_redact::structured::{REDACTED, SensitiveDataMasker};
use betterlite_vertex::google_native_content::map::camel_to_snake;
use http::header::{HeaderMap, HeaderValue};
use percent_encoding::percent_decode_str;
use serde_json::Deserializer;
use serde_json::value::RawValue;

use super::error::{FineTuningDispatchError, ResponseOrigin, WireResponse};

impl From<&OutboundRequest> for WireResponse {
    fn from(request: &OutboundRequest) -> Self {
        let mut url = request.url.clone();
        merge_query(&mut url, &request.query);
        url.set_fragment(None);
        Self {
            url: mask_keys(url.as_str(), &credential_names()),
            method: request.method.clone(),
            bytes: Vec::new(),
        }
    }
}

#[must_use]
pub fn provider_error(
    response: &UpstreamResponse,
    origin: ResponseOrigin,
    mut wire: WireResponse,
) -> FineTuningDispatchError {
    let mut headers = response_headers(&response.headers);
    wire.bytes = masked_content(&response.body);
    if matches!(origin, ResponseOrigin::Vertex) || wire.bytes != response.body {
        headers.remove("content-encoding");
        headers.remove("content-length");
    }
    let body = serde_json::from_slice::<Json>(&wire.bytes).unwrap_or_else(|_source| {
        Json::Text(
            from_utf8(&wire.bytes)
                .map(str::to_owned)
                .unwrap_or_default(),
        )
    });
    FineTuningDispatchError::Provider {
        origin,
        status: response.status,
        body,
        wire: Box::new(wire),
        headers,
    }
}

fn credential_names() -> SensitiveDataMasker {
    SensitiveDataMasker::with_patterns(
        [
            "apikey",
            "sig",
            "signature",
            "accesstoken",
            "refreshtoken",
            "clientsecret",
            "idtoken",
            "bearertoken",
        ],
        Vec::<String>::new(),
    )
}

fn sensitive(name: &str, classifier: &SensitiveDataMasker) -> bool {
    let clean = name.replace(['\t', '\r', '\n'], "");
    let decoded = percent_decode_str(&clean).decode_utf8_lossy();
    let normalized = camel_to_snake(&decoded).replace('-', "_");
    // Usage counters and challenge endpoints describe the request and do not carry a credential.
    if matches!(
        normalized.as_str(),
        "token_count" | "authorization_uri" | "authorization_url" | "authorization_endpoint"
    ) {
        return false;
    }
    if let Some(prefix) = normalized.strip_suffix("_token_count") {
        return classifier.is_sensitive_key(prefix, &[]);
    }
    classifier.is_sensitive_key(&decoded, &[]) || classifier.is_sensitive_key(&normalized, &[])
}

// A field can hold a nested URL. Preserve the original spelling up to the credential value.
fn credential_prefix<'text>(
    field: &'text str,
    classifier: &SensitiveDataMasker,
) -> Option<&'text str> {
    let mut rest = field;
    while let Some((before, value)) = rest.split_once('=') {
        let name = before.rsplit(['?', '#', ';', '&']).next()?.trim();
        let candidate = name.rsplit(char::is_whitespace).next()?;
        if sensitive(candidate, classifier)
            || (name.contains(['\t', '\r', '\n']) && sensitive(name, classifier))
        {
            return field.get(..field.len().checked_sub(value.len())?);
        }
        rest = value;
    }
    None
}

// Decode only for inspection. Bound repeated encoding work and withhold deeper nesting.
fn encoded_credentials(value: &str, classifier: &SensitiveDataMasker) -> bool {
    let mut current = Cow::Borrowed(value);
    for _ in 0..4_u8 {
        let Cow::Owned(decoded) = percent_decode_str(&current).decode_utf8_lossy() else {
            return false;
        };
        if has_userinfo(&decoded) || credential_prefix(&decoded, classifier).is_some() {
            return true;
        }
        current = Cow::Owned(decoded);
    }
    current.contains('%')
}

fn mask_location(text: &str) -> Cow<'_, str> {
    // Use the URL masker for user information. Query classification also accounts for usage metadata.
    let (location, query) = text.split_at(text.find('?').unwrap_or(text.len()));
    if location.contains('@') {
        let mut stripped = mask_api_base(location);
        stripped.push_str(query);
        Cow::Owned(stripped)
    } else {
        Cow::Borrowed(text)
    }
}

// A callback can have its own return URL. Inspect each authority without rescanning the remaining query.
fn has_userinfo(value: &str) -> bool {
    if !value.contains('@') {
        return false;
    }
    mask_location(value) != value
        || value
            .split(['?', '&', '#'])
            .filter_map(|field| field.split_once('='))
            .any(|(_, target)| mask_location(target) != target)
}

fn mask_keys(text: &str, classifier: &SensitiveDataMasker) -> String {
    let base = mask_location(text);
    if !base.contains(['=', '%']) {
        return base.into_owned();
    }
    let mut output = String::with_capacity(base.len());
    for (index, field) in base.split('&').enumerate() {
        if index != 0 {
            output.push('&');
        }
        let (name, value) = field.split_once('=').unwrap_or((field, ""));
        if encoded_credentials(name, classifier) {
            output.push_str("*****");
            continue;
        }
        if has_userinfo(value) || encoded_credentials(value, classifier) {
            output.push_str(&mask_sensitive_info(&format!("{name}=*****")));
        } else if let Some(prefix) = credential_prefix(field, classifier) {
            output.push_str(&mask_sensitive_info(&format!("{prefix}*****")));
        } else {
            output.push_str(&mask_sensitive_info(field));
        }
    }
    output
}

// Serde finds the end of each quoted token, including escapes. A map would already have lost duplicate fields.
fn masked_json(mut rest: &str, classifier: &SensitiveDataMasker) -> Option<Vec<u8>> {
    let mut output = Vec::with_capacity(rest.len());
    while let Some(start) = rest.find('"') {
        let (prefix, token) = rest.split_at_checked(start)?;
        output.extend_from_slice(prefix.as_bytes());
        let mut strings = Deserializer::from_str(token).into_iter::<String>();
        let decoded = strings.next()?.ok()?;
        let (original, tail) = token.split_at_checked(strings.byte_offset())?;
        let sanitized = mask_keys(&decoded, classifier);
        if sanitized == decoded {
            output.extend_from_slice(original.as_bytes());
        } else {
            serde_json::to_writer(&mut output, &sanitized).ok()?;
        }
        rest = tail;
        if let Some(after_colon) = tail.trim_start().strip_prefix(':')
            && sensitive(&decoded, classifier)
        {
            // Skip the entire value, even if it is an object or array of credentials.
            let value = after_colon.trim_start();
            let mut fields = Deserializer::from_str(value).into_iter::<&RawValue>();
            let _raw = fields.next()?.ok()?;
            let separator = tail.len().checked_sub(value.len())?;
            output.extend_from_slice(tail.as_bytes().get(..separator)?);
            serde_json::to_writer(&mut output, REDACTED).ok()?;
            rest = value.get(fields.byte_offset()..)?;
        }
    }
    output.extend_from_slice(rest.as_bytes());
    Some(output)
}

#[must_use]
pub fn masked_content(bytes: &[u8]) -> Vec<u8> {
    if let Ok(text) = from_utf8(bytes) {
        return masked_text(text);
    }
    // Latin-1 would hide the UTF-8 mark from the malformed JSON check.
    let mut payload = bytes;
    while let Some(rest) = payload.trim_ascii_start().strip_prefix(b"\xef\xbb\xbf") {
        payload = rest;
    }
    // Latin-1 maps bytes one to one for inspection only. Never return re-encoded binary data.
    let latin = decode_value(payload, HeaderEncoding::Latin1);
    if masked_text(&latin) == latin.as_bytes() {
        bytes.to_vec()
    } else {
        REDACTED.as_bytes().to_vec()
    }
}

fn masked_text(text: &str) -> Vec<u8> {
    let classifier = credential_names();
    if serde_json::from_str::<&RawValue>(text).is_ok() {
        return masked_json(text, &classifier).unwrap_or_else(|| REDACTED.as_bytes().to_vec());
    }
    let start = text.trim_start_matches(|ch: char| ch.is_whitespace() || ch == '\u{feff}');
    // A truncated object may still contain credentials that a plain-text query masker cannot see.
    if start.starts_with(['{', '[']) && start.contains('"') && start.contains(':') {
        return REDACTED.as_bytes().to_vec();
    }
    mask_keys(text, &classifier).into_bytes()
}

pub(super) fn response_headers(headers: &HeaderMap) -> BTreeMap<String, String> {
    let encoding = header_encoding(headers);
    let classifier = credential_names();
    let mut kept = BTreeMap::new();
    for name in headers.keys() {
        let values = headers.get_all(name);
        let original = name
            .as_str()
            .strip_prefix("llm_provider-")
            .unwrap_or(name.as_str());
        let text = if is_credential_header(original) || values.iter().any(HeaderValue::is_sensitive)
        {
            REDACTED.to_owned()
        } else {
            values
                .iter()
                .map(|value| mask_keys(&decode_value(value.as_bytes(), encoding), &classifier))
                .collect::<Vec<_>>()
                .join(", ")
        };
        kept.insert(name.as_str().to_owned(), text);
    }
    kept
}

// a key-scan of the provider's error object, the shape the openai client reads
#[must_use]
pub fn error_message(body: &Json) -> String {
    let Json::Object(fields) = body else {
        return String::new();
    };
    let Some(Json::Object(error)) = fields.get("error") else {
        return String::new();
    };
    match error.get("message") {
        Some(Json::Text(text)) => text.clone(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => String::new(),
    }
}
