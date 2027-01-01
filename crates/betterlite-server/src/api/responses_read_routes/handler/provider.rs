use std::sync::{Mutex, PoisonError};

use axum::Json;
use axum::extract::Request;
use axum::http::HeaderMap;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::response_id_traversal::response_id::ResponseRewriteError;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::request_payload::{RequestJson, request_json};
use crate::api::response_tail::{finish_body, header_cost, header_input, header_view};
use crate::api::responses_read_routes::error::{denial_response, internal};
use crate::api::responses_read_routes::processor::{
    ProviderBody, ProviderOperation, ProviderOutcome,
};
use crate::api::responses_read_routes::state::ResponsesReadState;
use crate::app::inference::handler_hooks::with_hidden;
use crate::auth::auth_identity::AuthContext;
use crate::auth::body_buffering::{BufferError, max_body_bytes, read_body};
use crate::auth::failures::{body_too_large_response, unreadable_body_response};
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::CustomHeadersInput;
use crate::management_effects::wrapper::default_management_auth;
use crate::pre_call::step_port::PreCallInput;

mod authorize;
mod hooked;
mod model;

pub(super) async fn provider_flow(
    state: &ResponsesReadState,
    context: AuthContext,
    response_id: String,
    request: Request,
    operation: ProviderOperation,
) -> Response {
    let Prepared {
        data,
        parts,
        auth,
        key,
        client_model,
    } = match prepare_request(state, &context, response_id, request).await {
        Ok(prepared) => prepared,
        Err(response) => return *response,
    };
    let input = PreCallInput {
        data,
        request: &parts,
        key: &key,
        route_type: operation.route_type(),
        version: Some(state.version.as_str()),
        model: None,
        skip_guardrails: false,
    };
    let output = match state.pre_call.pre_call(input).await {
        Ok(output) => output,
        Err(error) => return state.processor.rejected(error, &auth).await,
    };
    Box::pin(hooked::finish_provider(
        state,
        ProviderCompletion {
            context: &context,
            auth: &auth,
            key: &key,
            operation,
            client_model,
            request_headers: &parts.headers,
        },
        output,
    ))
    .await
}

struct Prepared {
    data: JsonMap,
    parts: Parts,
    auth: UserAPIKeyAuth,
    key: MessagesKey,
    client_model: Option<String>,
}

async fn prepare_request(
    state: &ResponsesReadState,
    context: &AuthContext,
    response_id: String,
    request: Request,
) -> Result<Prepared, Box<Response>> {
    let source_key = context.principal.source_key.0.as_ref();
    let Ok(auth) = default_management_auth(source_key) else {
        return Err(Box::new(internal("the caller's key cannot be rebuilt")));
    };
    let Ok(key) = MessagesKey::new(&auth) else {
        return Err(Box::new(internal("the caller's key fields cannot be read")));
    };
    let limit = max_body_bytes(&request);
    let (parts, body) = request.into_parts();
    let bytes = match read_body(body, limit).await {
        Ok(bytes) => bytes,
        Err(BufferError::TooLarge { observed }) => {
            return Err(Box::new(body_too_large_response(observed, limit)));
        }
        Err(BufferError::Unreadable(error)) => {
            tracing::warn!(%error, "the request body could not be read");
            return Err(Box::new(unreadable_body_response()));
        }
    };
    let parsed = match request_json(&parts, &bytes, &state.request_body, &state.limits) {
        Ok(RequestJson::Object(object)) => object,
        Ok(RequestJson::NonObject(kind)) => {
            tracing::warn!(kind, "the responses body is not a JSON object");
            return Err(Box::new(internal("the request body is not a JSON object")));
        }
        Err(response) => return Err(Box::new(*response)),
    };
    let client_model = model::client_model(&parts, &parsed);
    let data = request_data(parsed, &response_id, &parts);
    Ok(Prepared {
        data,
        parts,
        auth,
        key,
        client_model,
    })
}

struct ProviderCompletion<'context> {
    context: &'context AuthContext,
    auth: &'context UserAPIKeyAuth,
    key: &'context MessagesKey,
    operation: ProviderOperation,
    client_model: Option<String>,
    request_headers: &'context HeaderMap,
}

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

fn query_api_version(raw_query: Option<&str>) -> Option<String> {
    let query_text = raw_query?;
    form_urlencoded::parse(query_text.as_bytes())
        .find_map(|(name, value)| (name == "api-version").then(|| value.into_owned()))
}

struct BodyResponse<'response> {
    state: &'response ResponsesReadState,
    key: &'response MessagesKey,
    call_id: &'response str,
    context: &'response AuthContext,
    operation: ProviderOperation,
    outcome: &'response ProviderOutcome,
    request_data: JsonMap,
    client_model: Option<String>,
    auth: &'response UserAPIKeyAuth,
    request_headers: &'response HeaderMap,
    logging: &'response Mutex<LoggingState>,
}

async fn body_response(input: &BodyResponse<'_>) -> Response {
    let body = match response_body(input) {
        Ok(body) => body,
        Err(response) => return *response,
    };
    match Box::pin(answer(input, &body)).await {
        Ok(response) => response,
        Err(error) => internal(&error.to_string()),
    }
}

async fn answer(
    input: &BodyResponse<'_>,
    body: &ProviderBody,
) -> Result<Response, ResponseRewriteError> {
    let mut sent = hooked::provider_json(body)?;
    let custom = headers_input(input)?;
    let mut headers = custom_headers(&custom, input.state.detailed_timing);
    let data = &input.request_data;
    if let JsonValue::Object(fields) = &mut sent {
        finish_body(fields, data);
    }
    let hooks = &input.state.hooks;
    // only a typed ResponsesAPIResponse keeps _hidden_params; a delete result or an item page reaches the hook as sent
    let hidden = matches!(body, ProviderBody::Response(_)).then_some(&input.outcome.hidden);
    let view = hidden.map_or_else(|| sent.clone(), |params| with_hidden(sent.clone(), params));
    let added = hooks.response_headers(data, input.auth, &view, input.request_headers);
    headers.extend(added.await);
    let mut response = Json(sent).into_response();
    response.headers_mut().extend(headers);
    Ok(response)
}

fn headers_input(input: &BodyResponse<'_>) -> Result<CustomHeadersInput, ResponseRewriteError> {
    let outcome = input.outcome;
    let data = &input.request_data;
    let cost = header_cost(&outcome.hidden, data);
    let key = input.key.headers.clone();
    let mut custom = header_input(key, Some(input.call_id), &outcome.hidden, data, cost);
    if !outcome.model_id.is_empty() {
        custom.model_id = Some(outcome.model_id.clone());
    }
    custom.api_base = Some(outcome.api_base.clone());
    custom.version = Some(input.state.version.clone());
    let held = input.logging.lock().unwrap_or_else(PoisonError::into_inner);
    custom.logging = Some(header_view(&held)?);
    drop(held);
    Ok(custom)
}

fn response_body(input: &BodyResponse<'_>) -> Result<ProviderBody, Box<Response>> {
    match &input.outcome.body {
        ProviderBody::Response(response) => {
            let mut answer = (**response).clone();
            if input.operation == ProviderOperation::Get
                || input.operation == ProviderOperation::Cancel
            {
                model::override_response_model(
                    &mut answer,
                    &input.request_data,
                    &input.outcome.hidden,
                    input.client_model.as_deref(),
                );
                if let Err(error) = input
                    .state
                    .policy
                    .encrypt(&mut answer, &input.context.principal)
                {
                    return Err(Box::new(denial_response(
                        error.to_string(),
                        error.status_code(),
                        Some(input.call_id),
                    )));
                }
            }
            Ok(ProviderBody::Response(Box::new(answer)))
        }
        ProviderBody::Delete(result) => Ok(ProviderBody::Delete(result.clone())),
        ProviderBody::InputItems(items) => Ok(ProviderBody::InputItems(items.clone())),
    }
}
