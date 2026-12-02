use axum::Json;
use axum::extract::Request;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_id_security::error::ResponsesIdSecurityError;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use indexmap::IndexMap;

use super::{responses_call, route_type};
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::request_payload::{RequestJson, request_json};
use crate::api::responses_read_routes::error::{
    failure_response, id_denial, internal, pre_call_failure,
};
use crate::api::responses_read_routes::processor::{
    ProviderBody, ProviderOperation, ProviderOutcome, ProviderRequest,
};
use crate::api::responses_read_routes::state::ResponsesReadState;
use crate::auth::auth_identity::AuthContext;
use crate::auth::body_buffering::{BufferError, max_body_bytes, read_body};
use crate::auth::failures::{body_too_large_response, unreadable_body_response};
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::CustomHeadersInput;
use crate::management_effects::wrapper::default_management_auth;
use crate::pre_call_step::PreCallInput;

pub(super) async fn provider_flow(
    state: &ResponsesReadState,
    context: AuthContext,
    response_id: String,
    request: Request,
    operation: ProviderOperation,
) -> Response {
    let source_key = context.principal.source_key.0.as_ref();
    let Ok(auth) = default_management_auth(source_key) else {
        return internal(String::from("the caller's key cannot be rebuilt"));
    };
    let Ok(key) = MessagesKey::new(&auth) else {
        return internal(String::from("the caller's key fields cannot be read"));
    };
    let limit = max_body_bytes(&request);
    let (parts, body) = request.into_parts();
    let bytes = match read_body(body, limit).await {
        Ok(bytes) => bytes,
        Err(BufferError::TooLarge { observed }) => {
            return body_too_large_response(observed, limit);
        }
        Err(BufferError::Unreadable(error)) => {
            tracing::warn!(%error, "the request body could not be read");
            return unreadable_body_response();
        }
    };
    let parsed = match request_json(&parts, &bytes, &state.request_body, &state.limits) {
        Ok(RequestJson::Object(object)) => object,
        Ok(RequestJson::NonObject(kind)) => {
            tracing::warn!(kind, "the responses body is not a JSON object");
            return internal(String::from("the request body is not a JSON object"));
        }
        Err(response) => return *response,
    };
    let data = request_data(parsed, &response_id, &parts);
    let input = PreCallInput {
        data,
        request: &parts,
        key: &key,
        route_type: route_type(operation),
        version: Some(state.version.as_str()),
        model: None,
        skip_guardrails: false,
    };
    let output = match state.pre_call.pre_call(input).await {
        Ok(output) => output,
        Err(error) => return pre_call_failure(error),
    };
    let call_id = output.logging.litellm_call_id.clone();
    let routed = match authorize(state, &context, output.data, operation) {
        Ok(routed) => routed,
        Err(error) => return id_denial(&error, Some(&call_id)),
    };
    let header_data = routed.clone();
    let provider_request = ProviderRequest {
        operation,
        data: routed,
        logging: output.logging,
    };
    let outcome = match state.processor.invoke(provider_request).await {
        Ok(outcome) => outcome,
        Err(failure) => return failure_response(&failure, Some(&call_id)),
    };
    body_response(
        state,
        &key,
        &call_id,
        &context,
        operation,
        &outcome,
        header_data,
    )
}

// _read_request_body runs first, then the path id replaces any body response_id; only api-version travels from the query
fn request_data(mut data: JsonMap, response_id: &str, parts: &Parts) -> JsonMap {
    data.insert(
        String::from("response_id"),
        JsonValue::String(response_id.to_owned()),
    );
    if let Some(version) = query_api_version(parts.uri.query()) {
        data.insert(String::from("api_version"), JsonValue::String(version));
    }
    data
}

fn query_api_version(query: Option<&str>) -> Option<String> {
    let query = query?;
    form_urlencoded::parse(query.as_bytes())
        .find_map(|(name, value)| (name == "api-version").then(|| value.into_owned()))
}

// B929 rewrites a managed provider id to its original before any provider traffic and refuses a foreign owner
fn authorize(
    state: &ResponsesReadState,
    context: &AuthContext,
    data: JsonMap,
    operation: ProviderOperation,
) -> Result<JsonMap, ResponsesIdSecurityError> {
    let mut decision_data: IndexMap<String, Json> = data
        .iter()
        .map(|(name, value)| (name.clone(), to_decision(value)))
        .collect();
    let call = responses_call(operation);
    state
        .policy
        .authorize(call, &mut decision_data, &context.principal)?;
    Ok(decision_data
        .into_iter()
        .map(|(name, value)| (name, to_wire(&value)))
        .collect())
}

fn body_response(
    state: &ResponsesReadState,
    key: &MessagesKey,
    call_id: &str,
    context: &AuthContext,
    operation: ProviderOperation,
    outcome: &ProviderOutcome,
    request_data: JsonMap,
) -> Response {
    let body = match &outcome.body {
        ProviderBody::Response(response) => {
            let mut answer = (**response).clone();
            if operation == ProviderOperation::Get || operation == ProviderOperation::Cancel {
                if let Err(error) = state.policy.encrypt(&mut answer, &context.principal) {
                    return id_denial(&error, Some(call_id));
                }
            }
            Json(answer).into_response()
        }
        ProviderBody::Delete(result) => Json(result.clone()).into_response(),
        ProviderBody::InputItems(items) => Json(items.clone()).into_response(),
    };
    let input = CustomHeadersInput {
        key: key.headers.clone(),
        call_id: Some(call_id.to_owned()),
        model_id: Some(outcome.model_id.clone()),
        api_base: Some(outcome.api_base.clone()),
        version: Some(state.version.clone()),
        request_data,
        ..CustomHeadersInput::default()
    };
    let headers = custom_headers(&input, state.detailed_timing);
    let mut response = body;
    response.headers_mut().extend(headers);
    response
}

fn to_decision(value: &JsonValue) -> Json {
    match value {
        JsonValue::Null => Json::Null,
        JsonValue::Bool(flag) => Json::Bool(*flag),
        JsonValue::Number(number) => Json::Number(number.clone()),
        JsonValue::String(text) => Json::Text(text.clone()),
        JsonValue::Array(items) => Json::List(items.iter().map(to_decision).collect()),
        JsonValue::Object(fields) => Json::Object(
            fields
                .iter()
                .map(|(name, item)| (name.clone(), to_decision(item)))
                .collect(),
        ),
    }
}

fn to_wire(value: &Json) -> JsonValue {
    match value {
        Json::Null => JsonValue::Null,
        Json::Bool(flag) => JsonValue::Bool(*flag),
        Json::Number(number) => JsonValue::Number(number.clone()),
        Json::Text(text) => JsonValue::String(text.clone()),
        Json::List(items) => JsonValue::Array(items.iter().map(to_wire).collect()),
        Json::Object(fields) => JsonValue::Object(
            fields
                .iter()
                .map(|(name, item)| (name.clone(), to_wire(item)))
                .collect(),
        ),
    }
}
