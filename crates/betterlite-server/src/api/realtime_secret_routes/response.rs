use axum::body::Body;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::Response;
use betterlite_core::api::realtime_contracts::decode::{
    RealtimeContract, RealtimeContractKind, decode_realtime_contract,
};
use betterlite_core::api::realtime_contracts::error::RealtimeContractError;
use betterlite_core::api::realtime_ephemeral_ids::session::RealtimeSessionType;
use betterlite_core::api::realtime_ephemeral_ids::token::{
    RealtimeTokenFields, encode_realtime_token_payload,
};
use betterlite_models::decisions::Json;
use betterlite_secrets::error::SecretError;
use betterlite_secrets::secret_codec::StoredValue;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Number;

use crate::auth::auth_identity::AuthContext;
use crate::cache_settings_read::route::stored_cipher;

use super::errors::internal_answer;
use super::hooks::JsonObject;
use super::state::RouteState;
use super::wire::DECODE_LIMITS;

// What the provider exchange answered, with the routing facts the token payload names
pub(crate) struct UpstreamAnswer {
    pub(crate) status: u16,
    pub(crate) body: Vec<u8>,
    pub(crate) model: String,
    pub(crate) session_type: RealtimeSessionType,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum WrapError {
    #[error("the provider answer is not a JSON object")]
    NotAnObject,
    #[error("the provider answer is not the expected realtime record")]
    Shape,
    #[error("the sealed token is not text")]
    NotText,
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Contract(#[from] RealtimeContractError),
    #[error(transparent)]
    Secret(#[from] SecretError),
}

pub(crate) fn client_secret(
    state: &RouteState,
    auth: &AuthContext,
    upstream: UpstreamAnswer,
) -> Response {
    if upstream.status != 200 {
        return json_answer(upstream.status, upstream.body);
    }
    match wrap_client_secret(state, auth, &upstream) {
        Ok(body) => json_answer(200, body),
        Err(_error) => internal_answer(),
    }
}

pub(crate) fn transcription(
    state: &RouteState,
    auth: &AuthContext,
    upstream: UpstreamAnswer,
) -> Response {
    if upstream.status != 200 {
        return json_answer(upstream.status, upstream.body);
    }
    match wrap_transcription(state, auth, &upstream) {
        Ok(body) => json_answer(200, body),
        Err(_error) => internal_answer(),
    }
}

// A pass-through answer keeps the upstream bytes and status, and no upstream header
pub(crate) fn json_answer(status: u16, body: Vec<u8>) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

fn wrap_client_secret(
    state: &RouteState,
    auth: &AuthContext,
    upstream: &UpstreamAnswer,
) -> Result<Vec<u8>, WrapError> {
    let Json::Object(mut fields) = serde_json::from_slice::<Json>(&upstream.body)? else {
        return Err(WrapError::NotAnObject);
    };
    let raw_value = fields
        .get("value")
        .cloned()
        .unwrap_or(Json::Text(String::new()));
    let expires_at = fields.get("expires_at").cloned();
    let (user_id, team_id) = owner_ids(auth)?;
    let token_payload = encode_realtime_token_payload(&RealtimeTokenFields {
        ephemeral_key: &raw_value,
        model_id: &upstream.model,
        user_id: user_id.as_deref(),
        team_id: team_id.as_deref(),
        expires_at: &payload_expiry(expires_at.as_ref()),
        session_type: upstream.session_type.as_str(),
    });
    let encrypted_token = encrypt(state, &token_payload)?;
    fields.insert(String::from("value"), Json::Text(encrypted_token.clone()));
    if let Some(Json::Object(session)) = fields.get_mut("session")
        && let Some(Json::Object(secret)) = session.get_mut("client_secret")
        && secret.contains_key("value")
    {
        secret.insert(String::from("value"), Json::Text(encrypted_token));
    }
    normalize_public_expiry(&mut fields);
    validate_client_secret(&fields)
}

fn wrap_transcription(
    state: &RouteState,
    auth: &AuthContext,
    upstream: &UpstreamAnswer,
) -> Result<Vec<u8>, WrapError> {
    let Json::Object(mut fields) = serde_json::from_slice::<Json>(&upstream.body)? else {
        return Err(WrapError::NotAnObject);
    };
    if let Some(Json::Object(secret)) = fields.get_mut("client_secret")
        && secret.contains_key("value")
    {
        let raw_value = secret
            .get("value")
            .cloned()
            .unwrap_or(Json::Text(String::new()));
        let expires_at = secret.get("expires_at").cloned();
        let (user_id, team_id) = owner_ids(auth)?;
        let token_payload = encode_realtime_token_payload(&RealtimeTokenFields {
            ephemeral_key: &raw_value,
            model_id: &upstream.model,
            user_id: user_id.as_deref(),
            team_id: team_id.as_deref(),
            expires_at: &payload_expiry(expires_at.as_ref()),
            session_type: "transcription",
        });
        let encrypted_token = encrypt(state, &token_payload)?;
        secret.insert(String::from("value"), Json::Text(encrypted_token));
    }
    validate_transcription(&fields)
}

fn validate_client_secret(fields: &JsonObject) -> Result<Vec<u8>, WrapError> {
    let encoded = serde_json::to_vec(&Json::Object(fields.clone()))?;
    match decode_realtime_contract(
        &encoded,
        RealtimeContractKind::ClientSecretResponse,
        DECODE_LIMITS,
    )? {
        // the pydantic model ignores unknown top-level fields, so the answer keeps only its own
        RealtimeContract::ClientSecretResponse(record) => Ok(serde_json::to_vec(&record)?),
        RealtimeContract::Expiry(_)
        | RealtimeContract::Session(_)
        | RealtimeContract::ClientSecretRequest(_)
        | RealtimeContract::TranscriptionRequest(_)
        | RealtimeContract::TranscriptionResponse(_) => Err(WrapError::Shape),
    }
}

fn validate_transcription(fields: &JsonObject) -> Result<Vec<u8>, WrapError> {
    let encoded = serde_json::to_vec(&Json::Object(fields.clone()))?;
    match decode_realtime_contract(
        &encoded,
        RealtimeContractKind::TranscriptionResponse,
        DECODE_LIMITS,
    )? {
        // this pydantic model allows extra fields, and the record flattens them back unchanged
        RealtimeContract::TranscriptionResponse(record) => Ok(serde_json::to_vec(&record)?),
        RealtimeContract::Expiry(_)
        | RealtimeContract::Session(_)
        | RealtimeContract::ClientSecretRequest(_)
        | RealtimeContract::ClientSecretResponse(_)
        | RealtimeContract::TranscriptionRequest(_) => Err(WrapError::Shape),
    }
}

// _encode_realtime_token_payload writes the expiry only when isinstance(value, int), which includes bool
fn payload_expiry(value: Option<&Json>) -> Json {
    match value {
        Some(value @ Json::Bool(_)) => value.clone(),
        Some(value @ Json::Number(number)) if number.is_i64() || number.is_u64() => value.clone(),
        Some(Json::Number(_) | Json::Null | Json::Text(_) | Json::List(_) | Json::Object(_))
        | None => Json::Null,
    }
}

// The response model's lax int coercion for the public expires_at, which the payload check does not apply
fn normalize_public_expiry(fields: &mut JsonObject) {
    let Some(value) = fields.get("expires_at") else {
        return;
    };
    let normalized = match value {
        Json::Bool(flag) => Some(Json::Number(Number::from(i64::from(*flag)))),
        Json::Text(text) => text
            .trim()
            .parse::<i64>()
            .ok()
            .map(Number::from)
            .map(Json::Number),
        Json::Number(number) if number.is_i64() || number.is_u64() => None,
        Json::Number(number) => integral(number),
        Json::Null | Json::List(_) | Json::Object(_) => None,
    };
    if let Some(normalized) = normalized {
        fields.insert(String::from("expires_at"), normalized);
    }
}

fn integral(number: &Number) -> Option<Json> {
    let value = number.as_f64()?;
    if !value.is_finite() || value.fract() != 0.0_f64 {
        return None;
    }
    value
        .to_string()
        .parse::<i64>()
        .ok()
        .map(Number::from)
        .map(Json::Number)
}

fn owner_ids(auth: &AuthContext) -> Result<(Option<String>, Option<String>), WrapError> {
    let Some(key) = auth.principal.source_key.0.as_ref() else {
        return Ok((None, None));
    };
    let viewed = serde_json::from_value::<Json>(serde_json::to_value(key)?)?;
    let Json::Object(fields) = viewed else {
        return Ok((None, None));
    };
    Ok((
        text_field(&fields, "user_id"),
        text_field(&fields, "team_id"),
    ))
}

fn text_field(fields: &JsonObject, name: &str) -> Option<String> {
    match fields.get(name) {
        Some(Json::Text(text)) => Some(text.clone()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

// encrypt_value_helper over the configured signing key
fn encrypt(state: &RouteState, payload: &str) -> Result<String, WrapError> {
    let cipher = stored_cipher(state.server.config.general_settings.cipher.clone());
    let sealed = cipher.encrypt_value(
        StoredValue::<()>::Text(SecretString::from(payload.to_owned())),
        None,
    )?;
    match sealed {
        StoredValue::Text(secret) => Ok(secret.expose_secret().to_owned()),
        StoredValue::Other(()) => Err(WrapError::NotText),
    }
}
