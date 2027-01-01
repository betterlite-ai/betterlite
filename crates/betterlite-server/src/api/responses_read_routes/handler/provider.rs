use axum::Json;
use axum::extract::Request;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::responses_id_security::ADDRESSED_RESPONSE_ID_FIELD;
use betterlite_core::api::responses_id_security::error::ResponsesIdSecurityError;
use betterlite_models::decisions::Json as DecisionJson;
use betterlite_openai::openai_base_config::Object as JsonMap;
use indexmap::IndexMap;

use super::responses_call;
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::request_payload::{RequestJson, request_json};
use crate::api::responses_read_routes::error::{denial_response, internal, pre_call_failure};
use crate::api::responses_read_routes::processor::{
    ProviderBody, ProviderOperation, ProviderOutcome,
};
use crate::api::responses_read_routes::state::ResponsesReadState;
use crate::auth::auth_identity::AuthContext;
use crate::auth::body_buffering::{BufferError, max_body_bytes, read_body};
use crate::auth::failures::{body_too_large_response, unreadable_body_response};
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::CustomHeadersInput;
use crate::management_effects::wrapper::default_management_auth;
use crate::pre_call::step_port::{PreCallInput, PreCallOutput};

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
        Err(error) => return pre_call_failure(error),
    };
    finish_provider(
        state,
        ProviderCompletion {
            context: &context,
            auth: &auth,
            key: &key,
            operation,
            client_model,
        },
        output,
    )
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
}

async fn finish_provider(
    state: &ResponsesReadState,
    completion: ProviderCompletion<'_>,
    output: PreCallOutput,
) -> Response {
    let ProviderCompletion {
        context,
        auth,
        key,
        operation,
        client_model,
    } = completion;
    let call_id = output.logging.litellm_call_id.clone();
    let mut denied_data = output.data.clone();
    denied_data
        .entry(String::from("litellm_call_id"))
        .or_insert_with(|| JsonValue::String(call_id.clone()));
    let routed = match authorize(state, context, output.data, operation) {
        Ok(routed) => routed,
        Err(error) => {
            let answered = state
                .processor
                .denied(error, denied_data, auth, output.logging);
            return answered.await;
        }
    };
    let mut provider_data = routed.clone();
    // add_litellm_data_to_request writes litellm_call_id into data, which the failure answer reads
    provider_data
        .entry(String::from("litellm_call_id"))
        .or_insert_with(|| JsonValue::String(call_id.clone()));
    let answered = state
        .processor
        .invoke(operation, provider_data, auth, output.logging);
    let outcome = match answered.await {
        Ok(outcome) => outcome,
        Err(response) => return *response,
    };
    body_response(BodyResponse {
        state,
        key,
        call_id: &call_id,
        context,
        operation,
        outcome: &outcome,
        request_data: routed,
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
    let hidden = &outcome.hidden;
    let mut extra = Vec::new();
    if let Some(JsonValue::Object(additional)) = hidden.get("additional_headers") {
        extra.extend(additional.clone());
    }
    let headers_input = CustomHeadersInput {
        key: key.headers.clone(),
        call_id: Some(call_id.to_owned()),
        model_id: (!outcome.model_id.is_empty()).then(|| outcome.model_id.clone()),
        cache_key: None,
        api_base: Some(outcome.api_base.clone()),
        version: Some(state.version.clone()),
        model_region: key.headers.allowed_model_region.clone(),
        response_cost: hidden.get("response_cost").cloned(),
        hidden_params: hidden.clone(),
        fastest_batch: None,
        request_data,
        timeout: None,
        logging: None,
        read_timing_from_logging: false,
        extra,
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
