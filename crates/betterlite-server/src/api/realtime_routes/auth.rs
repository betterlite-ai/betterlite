use axum::Json;
use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_core::api::realtime_ephemeral_ids::session::{
    DEFAULT_REALTIME_MODEL, RealtimeSessionType, set_transcription_model,
};
use betterlite_core::api::realtime_ephemeral_ids::token::{
    DecodedRealtimeToken, TokenDecodeLimits, decode_realtime_token_payload,
};
use betterlite_core::api::request_intake::input::IntakePrincipal;
use betterlite_core::api::request_principal_metadata::PrincipalFacts;
use betterlite_models::decisions::Json as DecisionsJson;
use betterlite_secrets::secret_codec::decrypt_if_encrypted_with;
use bytes::Bytes;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};

use super::RealtimeCallsData;

const BEARER_PREFIX: &str = "Bearer ";
const TOKEN_DECODE_MAX_BYTES: usize = 1 << 20;

// The request the handler builds once the Bearer token is opened; before the try block in LiteLLM.
pub(crate) struct PreparedCalls {
    pub(crate) data: RealtimeCallsData,
    pub(crate) principal: IntakePrincipal,
}

// The three plain JSON-string answers the handler writes before the try block.
pub(crate) enum AuthRejection {
    MissingHeader,
    InvalidToken,
    Expired,
}

impl AuthRejection {
    pub(crate) fn response(self) -> Response {
        let message = match self {
            Self::MissingHeader => "Missing or invalid Authorization header",
            Self::InvalidToken => "Invalid or expired token",
            Self::Expired => "Token has expired",
        };
        (
            StatusCode::UNAUTHORIZED,
            Json(StringError { error: message }),
        )
            .into_response()
    }
}

#[derive(serde::Serialize)]
struct StringError {
    error: &'static str,
}

// The header must start with exact "Bearer "; the remainder is the ciphertext under the salt key.
pub(crate) fn decrypt(
    headers: &HeaderMap,
    signing_key: Option<&SecretString>,
) -> Result<SecretString, AuthRejection> {
    let value = headers
        .get(AUTHORIZATION)
        .and_then(|entry| entry.to_str().ok());
    let Some(header) = value else {
        return Err(AuthRejection::MissingHeader);
    };
    let Some(remainder) = header.strip_prefix(BEARER_PREFIX) else {
        return Err(AuthRejection::MissingHeader);
    };
    let token = remainder.trim();
    let Some(key) = signing_key else {
        return Err(AuthRejection::InvalidToken);
    };
    match decrypt_if_encrypted_with(token, key) {
        Some(plaintext) if !plaintext.expose_secret().is_empty() => Ok(plaintext),
        Some(_) | None => Err(AuthRejection::InvalidToken),
    }
}

// _decode_realtime_token_payload and the model/session/principal choices after the body was read.
pub(crate) fn prepare(
    decrypted: &SecretString,
    query: Option<&str>,
    sdp_body: Bytes,
    now: f64,
) -> Result<PreparedCalls, AuthRejection> {
    let pairs = query_pairs(query);
    let decoded = decode_realtime_token_payload(
        decrypted.expose_secret().as_bytes(),
        TokenDecodeLimits {
            max_bytes: TOKEN_DECODE_MAX_BYTES,
        },
    );
    match decoded {
        Some(token) => versioned_calls(token, &pairs, sdp_body, now),
        None => Ok(legacy_calls(decrypted, &pairs, sdp_body)),
    }
}

fn versioned_calls(
    decoded: DecodedRealtimeToken,
    pairs: &[(String, String)],
    sdp_body: Bytes,
    now: f64,
) -> Result<PreparedCalls, AuthRejection> {
    check_expiry(&decoded, now)?;
    let model = versioned_model(&decoded, pairs);
    let session_type =
        RealtimeSessionType::from_request(decoded.fields.get("session_type").and_then(text_of));
    let facts = principal_facts(&decoded.fields);
    Ok(prepared(
        model,
        decoded.ephemeral_key,
        session_type,
        facts,
        sdp_body,
    ))
}

// isinstance(expires_at, int) and time.time() > expires_at: an equality passes, and every other JSON type is unchecked.
fn check_expiry(decoded: &DecodedRealtimeToken, now: f64) -> Result<(), AuthRejection> {
    if let Some(expires_at) = decoded.fields.get("expires_at").and_then(integer_expiry)
        && now > expires_at
    {
        return Err(AuthRejection::Expired);
    }
    Ok(())
}

// A nonempty model_id first, then a nonempty query model, then the default.
fn versioned_model(decoded: &DecodedRealtimeToken, pairs: &[(String, String)]) -> String {
    let query_model = query_value(pairs, "model").filter(|text| !text.is_empty());
    non_empty(decoded.model_id.as_str())
        .or(query_model)
        .unwrap_or(DEFAULT_REALTIME_MODEL)
        .to_owned()
}

// The minimal UserAPIKeyAuth: only the token's two IDs, each kept only when it is a nonempty string.
fn principal_facts(fields: &IndexMap<String, DecisionsJson>) -> PrincipalFacts {
    PrincipalFacts {
        user_id: principal_id(fields, "user_id"),
        team_id: principal_id(fields, "team_id"),
        // ast-grep-ignore: no-default-struct-update - the minimal UserAPIKeyAuth sets only the token's two IDs
        ..PrincipalFacts::default()
    }
}

fn principal_id(fields: &IndexMap<String, DecisionsJson>, name: &str) -> Option<String> {
    fields
        .get(name)
        .and_then(text_of)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

// Backward compatibility: the decrypted text is the upstream key and the query names the model.
fn legacy_calls(
    decrypted: &SecretString,
    pairs: &[(String, String)],
    sdp_body: Bytes,
) -> PreparedCalls {
    let model = query_value(pairs, "model")
        .unwrap_or(DEFAULT_REALTIME_MODEL)
        .to_owned();
    prepared(
        model,
        decrypted.expose_secret().to_owned(),
        RealtimeSessionType::Realtime,
        PrincipalFacts::default(),
        sdp_body,
    )
}

fn prepared(
    model: String,
    ephemeral_key: String,
    session_type: RealtimeSessionType,
    facts: PrincipalFacts,
    sdp_body: Bytes,
) -> PreparedCalls {
    let mut session = IndexMap::new();
    session.insert(
        String::from("type"),
        DecisionsJson::Text(session_type.as_str().to_owned()),
    );
    match session_type {
        RealtimeSessionType::Transcription => {
            set_transcription_model(&mut session, &model, true);
        }
        RealtimeSessionType::Realtime => {
            session.insert(String::from("model"), DecisionsJson::Text(model.clone()));
        }
    }
    let mut fields = IndexMap::new();
    fields.insert(String::from("model"), DecisionsJson::Text(model));
    fields.insert(
        String::from("openai_ephemeral_key"),
        DecisionsJson::Text(ephemeral_key),
    );
    fields.insert(String::from("session"), DecisionsJson::Object(session));
    PreparedCalls {
        data: RealtimeCallsData { fields, sdp_body },
        principal: IntakePrincipal {
            facts,
            // ast-grep-ignore: no-default-struct-update - the token carries no aliases, budgets or spans
            ..IntakePrincipal::default()
        },
    }
}

// isinstance(expires_at, int): a bool behaves as 0 or 1, a float and every other JSON value go unchecked.
fn integer_expiry(value: &DecisionsJson) -> Option<f64> {
    match value {
        DecisionsJson::Bool(flag) => Some(if *flag { 1.0_f64 } else { 0.0_f64 }),
        DecisionsJson::Number(number) if number.is_i64() || number.is_u64() => number.as_f64(),
        DecisionsJson::Number(_)
        | DecisionsJson::Null
        | DecisionsJson::Text(_)
        | DecisionsJson::List(_)
        | DecisionsJson::Object(_) => None,
    }
}

fn text_of(value: &DecisionsJson) -> Option<&str> {
    match value {
        DecisionsJson::Text(text) => Some(text.as_str()),
        DecisionsJson::Null
        | DecisionsJson::Bool(_)
        | DecisionsJson::Number(_)
        | DecisionsJson::List(_)
        | DecisionsJson::Object(_) => None,
    }
}

fn non_empty(text: &str) -> Option<&str> {
    if text.is_empty() { None } else { Some(text) }
}

// Starlette's QueryParams: '+' and percent escapes decode, and a repeated name keeps its last value.
pub(super) fn query_pairs(query: Option<&str>) -> Vec<(String, String)> {
    query.map_or_else(Vec::new, |text| {
        form_urlencoded::parse(text.as_bytes())
            .map(|(name, value)| (name.into_owned(), value.into_owned()))
            .collect()
    })
}

fn query_value<'pairs>(pairs: &'pairs [(String, String)], name: &str) -> Option<&'pairs str> {
    pairs
        .iter()
        .rev()
        .find(|(key, _value)| key == name)
        .map(|(_key, value)| value.as_str())
}
