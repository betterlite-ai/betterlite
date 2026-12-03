use axum::Json;
use axum::extract::Request;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_id_security::ADDRESSED_RESPONSE_ID_FIELD;
use betterlite_core::api::responses_id_security::error::ResponsesIdSecurityError;
use betterlite_models::decisions::Json as DecisionJson;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use betterlite_openai::openai_base_config::Object as JsonMap;
use indexmap::IndexMap;

use super::{responses_call, route_type};
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::anthropic_messages_routes::restamp;
use crate::api::request_payload::{RequestJson, request_json};
use crate::api::responses_read_routes::error::{
    denial_response, failure_response, internal, pre_call_failure,
};
use crate::api::responses_read_routes::processor::{
    ProviderBody, ProviderOperation, ProviderOutcome, ProviderRequest,
};
use crate::api::responses_read_routes::state::ResponsesReadState;
use crate::auth::auth_context_sources::rewrite::Markers;
use crate::auth::auth_identity::AuthContext;
use crate::auth::body_buffering::{BufferError, max_body_bytes, read_body};
use crate::auth::failures::{body_too_large_response, unreadable_body_response};
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::CustomHeadersInput;
use crate::management_effects::wrapper::default_management_auth;
use crate::pre_call_step::{PreCallInput, PreCallOutput};

pub(super) async fn provider_flow(
    state: &ResponsesReadState,
    context: AuthContext,
    response_id: String,
    request: Request,
    operation: ProviderOperation,
) -> Response {
    let (data, parts, key, client_model) =
        match prepare_request(state, &context, response_id, request).await {
            Ok(prepared) => prepared,
            Err(response) => return *response,
        };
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
    finish_provider(
        state,
        ProviderCompletion {
            context: &context,
            key: &key,
            operation,
            client_model,
        },
        output,
    )
    .await
}

async fn prepare_request(
    state: &ResponsesReadState,
    context: &AuthContext,
    response_id: String,
    request: Request,
) -> Result<(JsonMap, Parts, MessagesKey, Option<String>), Box<Response>> {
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
    let client_model = client_model(&parts, &parsed);
    let data = request_data(parsed, &response_id, &parts);
    Ok((data, parts, key, client_model))
}

fn client_model(parts: &Parts, parsed: &JsonMap) -> Option<String> {
    parts
        .extensions
        .get::<Markers>()
        .and_then(|markers| markers.client_model.clone())
        .or_else(|| {
            parsed
                .get("model")
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
        })
}

struct ProviderCompletion<'context> {
    context: &'context AuthContext,
    key: &'context MessagesKey,
    operation: ProviderOperation,
    client_model: Option<String>,
}

async fn finish_provider(
    state: &ResponsesReadState,
    completion: ProviderCompletion<'_>,
    output: PreCallOutput,
) -> Response {
    let ProviderCompletion {
        context,
        key,
        operation,
        client_model,
    } = completion;
    let call_id = output.logging.litellm_call_id.clone();
    let routed = match authorize(state, context, output.data, operation) {
        Ok(routed) => routed,
        Err(error) => {
            return denial_response(error.to_string(), error.status_code(), Some(&call_id));
        }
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
    body_response(BodyResponse {
        state,
        key,
        call_id: &call_id,
        context,
        operation,
        outcome: &outcome,
        request_data: header_data,
        client_model,
    })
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

fn authorize(
    state: &ResponsesReadState,
    context: &AuthContext,
    mut data: JsonMap,
    operation: ProviderOperation,
) -> Result<JsonMap, ResponsesIdSecurityError> {
    let mut decision = IndexMap::new();
    for name in ["response_id", ADDRESSED_RESPONSE_ID_FIELD] {
        if let Some(JsonValue::String(value)) = data.get(name)
            && !value.is_empty()
        {
            decision.insert(String::from(name), DecisionJson::Text(value.clone()));
        }
    }
    state
        .policy
        .authorize(responses_call(operation), &mut decision, &context.principal)?;
    for (name, decision_value) in decision {
        if let DecisionJson::Text(value) = decision_value {
            data.insert(name, JsonValue::String(value));
        }
    }
    Ok(data)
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
}

fn body_response(input: BodyResponse<'_>) -> Response {
    let body = response_body(&input);
    let BodyResponse {
        state,
        key,
        call_id,
        outcome,
        request_data,
        ..
    } = input;
    let headers_input = CustomHeadersInput {
        key: key.headers.clone(),
        call_id: Some(call_id.to_owned()),
        model_id: Some(outcome.model_id.clone()),
        cache_key: None,
        api_base: Some(outcome.api_base.clone()),
        version: Some(state.version.clone()),
        model_region: None,
        response_cost: None,
        hidden_params: JsonMap::new(),
        fastest_batch: None,
        request_data,
        timeout: None,
        logging: None,
        read_timing_from_logging: false,
        extra: Vec::new(),
    };
    let headers = custom_headers(&headers_input, state.detailed_timing);
    let mut response = body;
    response.headers_mut().extend(headers);
    response
}

fn response_body(input: &BodyResponse<'_>) -> Response {
    match &input.outcome.body {
        ProviderBody::Response(response) => {
            let mut answer = (**response).clone();
            if input.operation == ProviderOperation::Get
                || input.operation == ProviderOperation::Cancel
            {
                override_response_model(
                    &mut answer,
                    &input.request_data,
                    input.client_model.as_deref(),
                );
                if let Err(error) = input
                    .state
                    .policy
                    .encrypt(&mut answer, &input.context.principal)
                {
                    return denial_response(
                        error.to_string(),
                        error.status_code(),
                        Some(input.call_id),
                    );
                }
            }
            Json(answer).into_response()
        }
        ProviderBody::Delete(result) => Json(result.clone()).into_response(),
        ProviderBody::InputItems(items) => Json(items.clone()).into_response(),
    }
}

fn override_response_model(
    answer: &mut ResponsesApiResponse,
    request_data: &JsonMap,
    client_model: Option<&str>,
) {
    let Some(provider_model) = answer.model.as_ref() else {
        return;
    };
    let model_value = JsonValue::String(provider_model.clone());
    let mut body = JsonMap::from_iter([("model".to_owned(), model_value)]);
    let hidden = JsonMap::new();
    restamp::override_model(&mut body, &hidden, request_data, client_model);
    if let Some(JsonValue::String(model)) = body.get("model") {
        answer.model = Some(model.clone());
    }
}
