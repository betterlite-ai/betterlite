use std::sync::Arc;

use super::stream;
use crate::first_byte_sse::ProducedResponse;
use crate::sse_data_generator::types::SseDataGenerator;
use axum::Json;
use axum::body::Body;
use axum::extract::{Extension, Request, State};
use axum::http::HeaderValue;
use axum::response::{IntoResponse as _, Response};
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_create::bridge::Created;
use betterlite_core::api::responses_create::call::ResponsesCreateCall;
use betterlite_core::api::responses_id_security::ResponsesCall;
use betterlite_error::envelope::WireField;
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::env::{
    DebugSettings, GlobalFlags, PrePostEnv, TracingSink,
};
use betterlite_logging::logging_privacy::request::Decision;
use betterlite_models::decisions::Json as DecisionJson;
use betterlite_openai::openai_base_config::Object;
use indexmap::IndexMap;

use super::provider::Provider;
use crate::api::anthropic_messages_routes::errors::answer::missing_key_response;
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::request_payload::{RequestJson, request_json};
use crate::api::responses_read_routes::error::{
    denial_response, failure_response, internal, pre_call_failure,
};
use crate::api::responses_read_routes::processor::ProviderFailure;
use crate::api::responses_read_routes::state::ResponsesReadState;
use crate::auth::auth_identity::AuthContext;
use crate::auth::body_buffering::{BufferError, max_body_bytes, read_body};
use crate::auth::failures::{body_too_large_response, unreadable_body_response};
use crate::management_effects::wrapper::default_management_auth;
use crate::messages_call::steps::{mock_params_disallowed, required_param_missing};
use crate::pre_call::route_type::RouteType;
use crate::pre_call_step::{PreCallInput, PreCallOutput};
use crate::routing::simple_shuffle::pick_deployment;
use crate::state::ServerState;

pub(crate) struct CreateState {
    pub(crate) server: Arc<ServerState>,
    pub(crate) read: ResponsesReadState,
    pub(crate) generator: SseDataGenerator<()>,
}

pub(crate) async fn create(
    State(state): State<Arc<CreateState>>,
    caller: Option<Extension<AuthContext>>,
    request: Request,
) -> Response {
    let context = caller.map(|Extension(value)| value);
    if state.server.config.general_settings.master_key.is_some() && context.is_none() {
        return missing_key_response();
    }
    let source_key = context
        .as_ref()
        .and_then(|value| value.principal.source_key.0.as_ref());
    let Ok(auth) = default_management_auth(source_key) else {
        return internal("invalid admitted key");
    };
    let Ok(key) = MessagesKey::new(&auth) else {
        return internal("invalid key fields");
    };
    let limit = max_body_bytes(&request);
    let (parts, body) = request.into_parts();
    let bytes = match read_body(body, limit).await {
        Ok(bytes) => bytes,
        Err(BufferError::TooLarge { observed }) => return body_too_large_response(observed, limit),
        Err(BufferError::Unreadable(_error)) => return unreadable_body_response(),
    };
    let data = match request_json(&parts, &bytes, &state.read.request_body, &state.read.limits) {
        Ok(RequestJson::Object(data)) => data,
        Ok(RequestJson::NonObject(_kind)) => return internal("expected an object"),
        Err(response) => return *response,
    };
    let input = PreCallInput {
        data,
        request: &parts,
        key: &key,
        route_type: RouteType::Responses,
        version: Some(&state.read.version),
        model: None,
        skip_guardrails: false,
    };
    match state.read.pre_call.pre_call(input).await {
        Ok(prepared) => execute(&state, prepared, context).await,
        Err(error) => pre_call_failure(error),
    }
}

async fn execute(
    state: &CreateState,
    mut prepared: PreCallOutput,
    context: Option<AuthContext>,
) -> Response {
    let call_id = prepared.logging.litellm_call_id.clone();
    if let Err(error) = required_param_missing("aresponses", &prepared.data) {
        let mut failure = ProviderFailure::status(400, error.to_string());
        failure.param = WireField::Text(String::from("input"));
        return failure_response(&failure, Some(&call_id));
    }
    if let Err(error) = mock_params_disallowed(
        &prepared.data,
        state.server.config.sections.mock_testing_params.allowed,
    ) {
        return failure_response(
            &ProviderFailure::status(400, error.to_string()),
            Some(&call_id),
        );
    }
    let call = match prepare_call(state, &mut prepared.data, context.as_ref()) {
        Ok(call) => call,
        Err(response) => return *response,
    };
    let provider = Provider {
        server: Arc::clone(&state.server),
    };
    let env = PrePostEnv {
        debug: DebugSettings::default(),
        globals: GlobalFlags::default(),
        decision: Decision {
            content: false,
            key_info: false,
        },
        redactor: &state.server.executor.redactor,
        log: &TracingSink,
        input_callbacks: &[],
        sentry: None,
        logger_fn: None,
        now: prepared.logging.start_time,
    };
    let mut log = LogContext {
        state: &mut prepared.logging,
        env: &env,
    };
    let mut response = match provider.invoke(&call, &mut log).await {
        Ok(created) => {
            answer(
                state,
                created,
                context.as_ref(),
                call.background == Some(true),
            )
            .await
        }
        Err(error) => {
            let failure = error.sdk_failure(&state.server.executor.redactor);
            failure_response(
                &ProviderFailure::status(failure.status, failure.message),
                Some(&call_id),
            )
        }
    };
    if let Ok(value) = HeaderValue::from_str(&call_id) {
        response.headers_mut().insert("x-litellm-call-id", value);
    }
    response
}

fn prepare_call(
    state: &CreateState,
    data: &mut Object,
    context: Option<&AuthContext>,
) -> Result<ResponsesCreateCall, Box<Response>> {
    if let Some(context) = context {
        let mut fields: IndexMap<String, DecisionJson> =
            transcode(data).map_err(|error| Box::new(internal(&error.to_string())))?;
        state
            .read
            .policy
            .authorize(ResponsesCall::Create, &mut fields, &context.principal)
            .map_err(|error| {
                Box::new(denial_response(
                    error.to_string(),
                    error.status_code(),
                    None,
                ))
            })?;
        *data = transcode(&fields).map_err(|error| Box::new(internal(&error.to_string())))?;
    }
    let mut call: ResponsesCreateCall = transcode(data).map_err(|error| {
        Box::new(failure_response(
            &ProviderFailure::status(400, error.to_string()),
            None,
        ))
    })?;
    let deployment = pick_deployment(&state.server.executor, &call.model).map_err(|_error| {
        Box::new(failure_response(
            &ProviderFailure::deployment(Some(&call.model)),
            None,
        ))
    })?;
    call.model = deployment.litellm_model.clone();
    call.api_base = Some(deployment.api_base.clone());
    call.api_key = deployment.api_key.clone();
    call.timeout = Some(deployment.timeout_seconds);
    Ok(call)
}

async fn answer(
    state: &CreateState,
    created: Created<()>,
    context: Option<&AuthContext>,
    background: bool,
) -> Response {
    match created {
        Created::Responses(mut stamped) => {
            if background
                && matches!(
                    stamped.response.status.as_deref(),
                    Some("queued" | "in_progress")
                )
            {
                let missing = format!("No module named '{}{}'", "litellm_", "enterprise");
                return failure_response(&ProviderFailure::status(500, missing), None);
            }
            if let Some(context) = context
                && let Err(error) = state
                    .read
                    .policy
                    .encrypt(&mut stamped.response, &context.principal)
            {
                return denial_response(error.to_string(), error.status_code(), None);
            }
            Json(stamped.response).into_response()
        }
        Created::Raw(raw) => Json(raw).into_response(),
        Created::Live(live) => match stream::answer(*live, &state.generator).await {
            ProducedResponse::Plain(response) => response,
            ProducedResponse::Streaming(streamed) => (
                streamed.status,
                streamed.headers,
                Body::from_stream(streamed.body),
            )
                .into_response(),
        },
        Created::Synthetic(_) | Created::Chat(_) => internal("stream composition is unavailable"),
    }
}
