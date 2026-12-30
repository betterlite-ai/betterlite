use crate::normalize::NormalizeError;
use betterlite_redact::error::RedactionError;
use std::collections::BTreeMap;

mod tests;

// the externally tagged default: a fieldless variant serializes to its own name as a bare string
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum NoneMarker {
    #[serde(rename = "None")]
    None,
}

// mirrors getattr(e, field, "None"): attribute missing, present and null, or present with text
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(untagged)]
pub enum WireField {
    Missing(NoneMarker),
    Null,
    Text(String),
}

impl WireField {
    pub const MISSING: Self = Self::Missing(NoneMarker::None);
}

// never the Debug dump of the underlying cause
#[derive(Debug, Clone, serde::Serialize)]
pub struct ErrorObject {
    pub message: String,
    #[serde(rename = "type")]
    pub error_type: WireField,
    pub param: WireField,
    pub code: WireField,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct ErrorResponse {
    pub error: ErrorObject,
}

// FastAPI's exception handlers put an HTTPException's detail or the validation errors under one "detail" key
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DetailBody<T> {
    pub detail: T,
}

pub const BARE_RATE_LIMIT_HEADERS: [&str; 4] = [
    "x-ratelimit-limit-requests",
    "x-ratelimit-remaining-requests",
    "x-ratelimit-limit-tokens",
    "x-ratelimit-remaining-tokens",
];

const HTTP_FRAMING_HEADERS: [&str; 8] = [
    "content-length",
    "transfer-encoding",
    "content-encoding",
    "content-type",
    "set-cookie",
    "cookie",
    "proxy-authenticate",
    "proxy-authorization",
];

const BROWSER_SECURITY_HEADERS: [&str; 13] = [
    "access-control-allow-origin",
    "access-control-allow-credentials",
    "access-control-allow-methods",
    "access-control-allow-headers",
    "access-control-expose-headers",
    "content-security-policy",
    "content-security-policy-report-only",
    "clear-site-data",
    "strict-transport-security",
    "x-frame-options",
    "cross-origin-opener-policy",
    "cross-origin-embedder-policy",
    "cross-origin-resource-policy",
];

// the B184 deviation: also dropped once llm_provider- prefixed, unlike the rest of HTTP_FRAMING_HEADERS/BROWSER_SECURITY_HEADERS
const COOKIE_AND_CORS_HEADERS: [&str; 7] = [
    "set-cookie",
    "cookie",
    "access-control-allow-origin",
    "access-control-allow-credentials",
    "access-control-allow-methods",
    "access-control-allow-headers",
    "access-control-expose-headers",
];

const LLM_PROVIDER_MARKER: &str = "llm_provider";
const LLM_PROVIDER_PREFIX: &str = "llm_provider-";

// a name already containing "llm_provider" is not prefixed again, matching _get_llm_provider_headers
#[must_use]
pub fn project_provider_headers(
    response_headers: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut projected = BTreeMap::new();
    for (name, value) in response_headers {
        if name.contains(LLM_PROVIDER_MARKER) {
            projected.insert(name.clone(), value.clone());
        } else {
            projected.insert(format!("{LLM_PROVIDER_PREFIX}{name}"), value.clone());
        }
    }
    for name in BARE_RATE_LIMIT_HEADERS {
        if let Some(value) = response_headers.get(name) {
            projected.insert(name.to_owned(), value.clone());
        }
    }
    projected
}

// UNSAFE_PROXY_RESPONSE_HEADERS, plus the raw-and-prefixed cookie/CORS deviation
#[must_use]
pub fn is_unsafe_header_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    let unsafe_raw = HTTP_FRAMING_HEADERS.contains(&lower.as_str())
        || BROWSER_SECURITY_HEADERS.contains(&lower.as_str());
    let unsafe_prefixed = lower
        .strip_prefix(LLM_PROVIDER_PREFIX)
        .is_some_and(|rest| COOKIE_AND_CORS_HEADERS.contains(&rest));
    unsafe_raw || unsafe_prefixed
}

// explicit_headers (a headers= kwarg, e.g. RateLimitError) bypasses projection and an empty map counts as missing, same as getattr(e, "headers", None) or {}
#[must_use]
pub fn allowed_response_headers(
    explicit_headers: &BTreeMap<String, String>,
    response_headers: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let raw = if explicit_headers.is_empty() {
        project_provider_headers(response_headers)
    } else {
        explicit_headers.clone()
    };
    raw.into_iter()
        .filter(|(name, _)| !is_unsafe_header_name(name))
        .collect()
}

#[must_use]
pub fn error_body_call_id(enabled: bool, call_id: Option<&str>) -> Option<&str> {
    if enabled {
        call_id.filter(|id| !id.is_empty())
    } else {
        None
    }
}

#[derive(Debug, thiserror::Error)]
pub enum EnvelopeError {
    #[error(transparent)]
    Normalize {
        #[from]
        source: NormalizeError,
    },
    #[error(transparent)]
    Redaction {
        #[from]
        source: RedactionError,
    },
}
