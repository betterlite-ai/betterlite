use super::handler::CreateState;
use super::{blocked, polling, processing};
use crate::api::anthropic_messages_routes::errors::answer::missing_key_response;
use crate::api::request_payload::{RequestJson, request_json};
use crate::api::responses_read_routes::error::{failure_response, internal};
use crate::api::responses_read_routes::processor::ProviderFailure;
use crate::auth::auth_context_sources::rewrite::Markers;
use crate::auth::auth_identity::AuthContext;
use crate::auth::auth_key_lookup::key_headers::extract_key;
use crate::auth::body_buffering::{BufferError, max_body_bytes, read_body};
use crate::auth::failures::{body_too_large_response, unreadable_body_response};
use crate::management_effects::wrapper::default_management_auth;
use crate::messages_call::steps::{mock_params_disallowed, required_param_missing};
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::{PreCallInput, PreCallOutput};
use axum::Json;
use axum::extract::{Extension, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::envelope::{ErrorObject, ErrorResponse, WireField};
use betterlite_openai::openai_base_config::Object;
use http::request::Parts;
use secrecy::ExposeSecret as _;
use std::sync::Arc;

pub(crate) async fn create(
    State(state): State<Arc<CreateState>>,
    caller: Option<Extension<AuthContext>>,
    request: Request,
) -> Response {
    let context = caller.map(|Extension(value)| value);
    if state.server.config.general_settings.master_key.is_some() && context.is_none() {
        return key_failure(request.headers());
    }
    let source_key = context
        .as_ref()
        .and_then(|value| value.principal.source_key.0.as_ref());
    let Ok(auth) = default_management_auth(source_key) else {
        return internal("invalid admitted key");
    };
    let (parts, data) = match body(&state, request).await {
        Ok(decoded) => decoded,
        Err(response) => return *response,
    };
    Box::pin(admitted(state, context, auth, parts, data)).await
}

async fn body(state: &CreateState, request: Request) -> Result<(Parts, Object), Box<Response>> {
    let limit = max_body_bytes(&request);
    let (parts, body) = request.into_parts();
    let bytes = match read_body(body, limit).await {
        Ok(bytes) => bytes,
        Err(BufferError::TooLarge { observed }) => {
            return Err(Box::new(body_too_large_response(observed, limit)));
        }
        Err(BufferError::Unreadable(_error)) => return Err(Box::new(unreadable_body_response())),
    };
    let data = match request_json(&parts, &bytes, &state.read.request_body, &state.read.limits) {
        Ok(RequestJson::Object(data)) => data,
        Ok(RequestJson::NonObject(_kind)) => return Err(Box::new(internal("expected an object"))),
        Err(response) => return Err(response),
    };
    Ok((parts, data))
}

async fn admitted(
    state: Arc<CreateState>,
    context: Option<AuthContext>,
    auth: UserAPIKeyAuth,
    parts: Parts,
    data: Object,
) -> Response {
    let poll = polling::selected(&state, &data);
    // LiteLLM reads the client model before its pre-call rewrites and keeps the pre-alias name
    let client_model = requested_client_model(&parts, &data);
    let input = call_input(&state, data, &parts, &auth);
    match state.pre_call.pre_call(input).await {
        Ok(mut prepared) => {
            prepared.data.remove("enable_tag_filtering");
            if let Some(response) = validate(&state, &prepared) {
                return response;
            }
            if poll {
                return Box::pin(polling::admit(
                    Arc::clone(&state),
                    prepared,
                    context,
                    &parts,
                    client_model,
                ))
                .await;
            }
            if let Some(response) = guardrail_answer(&state, &prepared, &auth).await {
                return response;
            }
            processing::respond(Arc::clone(&state), prepared, context, client_model).await
        }
        Err(error) => processing::admission_failure(error),
    }
}

fn call_input<'input>(
    state: &'input CreateState,
    data: Object,
    parts: &'input Parts,
    auth: &'input UserAPIKeyAuth,
) -> PreCallInput<'input, UserAPIKeyAuth> {
    PreCallInput {
        data,
        request: parts,
        key: auth,
        route_type: RouteType::Responses,
        version: Some(&state.read.version),
        model: None,
        skip_guardrails: false,
    }
}

fn requested_client_model(parts: &Parts, data: &Object) -> Option<String> {
    parts
        .extensions
        .get::<Markers>()
        .and_then(|markers| markers.client_model.clone())
        .or_else(|| {
            data.get("model")
                .and_then(JsonValue::as_str)
                .map(str::to_owned)
        })
}

async fn guardrail_answer(
    state: &CreateState,
    prepared: &PreCallOutput,
    auth: &UserAPIKeyAuth,
) -> Option<Response> {
    let guardrail = state.guardrail.as_ref()?;
    let error = guardrail.check(&prepared.data).await.err()?;
    let stream = prepared
        .data
        .get("stream")
        .is_some_and(|value| value.as_bool() == Some(true));
    Some(blocked::answer(&error, stream, auth, state.failure.as_deref()).await)
}

// The auth dependency's answer for a presented key whose Authorization value is not a bearer token
fn malformed_key_response() -> Response {
    let body = ErrorResponse {
        error: ErrorObject {
            message: String::from(
                "Authentication Error, Malformed API Key passed in. Ensure Key has `Bearer ` prefix.",
            ),
            error_type: WireField::Text(String::from("auth_error")),
            param: WireField::MISSING,
            code: WireField::Text(String::from("401")),
        },
    };
    (StatusCode::UNAUTHORIZED, Json(body)).into_response()
}

// user_api_key_auth tells a missing key from a malformed one; the shared stage in front of this route does not
pub(super) fn key_failure(headers: &HeaderMap) -> Response {
    match extract_key(headers) {
        Some(key) if key.expose_secret().is_empty() => malformed_key_response(),
        Some(_) | None => missing_key_response(),
    }
}

fn validate(state: &CreateState, prepared: &PreCallOutput) -> Option<Response> {
    let call_id = prepared.logging.litellm_call_id.as_str();
    if let Err(error) = required_param_missing("aresponses", &prepared.data) {
        let mut failure = ProviderFailure::status(400, error.to_string());
        failure.param = WireField::Text(String::from("input"));
        return Some(failure_response(&failure, Some(call_id)));
    }
    if let Err(error) = mock_params_disallowed(
        &prepared.data,
        state.server.config.sections.mock_testing_params.allowed,
    ) {
        return Some(failure_response(
            &ProviderFailure::status(400, error.to_string()),
            Some(call_id),
        ));
    }
    None
}
