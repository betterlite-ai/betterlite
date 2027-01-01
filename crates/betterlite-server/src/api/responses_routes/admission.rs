use super::failed::pre_call_failed;
use super::handler::{CreateCaller, CreateState};
use super::{blocked, polling, processing};
use crate::api::request_payload::{RequestJson, request_json};
use crate::api::responses_read_routes::error::{failure_response, internal};
use crate::api::responses_read_routes::processor::ProviderFailure;
use crate::app::inference::gateway_compaction::GatewayCompaction;
use crate::app::mcp::transport::admission::with_network;
use crate::auth::auth_context_sources::rewrite::Markers;
use crate::auth::auth_identity::AuthContext;
use crate::auth::body_buffering::{BufferError, max_body_bytes, read_body};
use crate::auth::failures::{body_too_large_response, unreadable_body_response};
use crate::management_effects::wrapper::default_management_auth;
use crate::messages_call::steps::{mock_params_disallowed, required_param_missing};
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCallInput, PreCallOutput};
use axum::extract::{Extension, Request, State};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::trusted_network::request::get_mcp_client_ip;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::envelope::WireField;
use betterlite_openai::openai_base_config::Object;
use betterlite_tokenizer::count::Counter;
use http::request::Parts;
use std::sync::{Arc, Mutex};

pub(crate) async fn create(
    State(state): State<Arc<CreateState>>,
    caller: Option<Extension<AuthContext>>,
    request: Request,
) -> Response {
    let context = caller.map(|Extension(value)| value);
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
    let mut prepared = match run_pre_call(&state, data, &parts, &auth).await {
        Ok(prepared) => prepared,
        Err(response) => return *response,
    };
    prepared.data.remove("enable_tag_filtering");
    if let Some(response) = validate(&state, &prepared) {
        return response;
    }
    let network = &state.server.trusted_network.settings;
    let caller = CreateCaller {
        address: with_network(&parts, network, get_mcp_client_ip),
        context,
        client_model,
        counter: parts.extensions.get::<Arc<Counter>>().cloned(),
        headers: parts.headers.clone(),
        polled: poll,
        // The background worker runs outside the client request.
        compaction: if poll {
            GatewayCompaction::default()
        } else {
            GatewayCompaction::from(&parts)
        },
    };
    if poll {
        return Box::pin(polling::admit(Arc::clone(&state), prepared, caller, &parts)).await;
    }
    match Box::pin(guardrail_answer(&state, prepared, &auth)).await {
        Ok(passed) => processing::respond(Arc::clone(&state), passed, caller).await,
        Err(response) => *response,
    }
}

async fn run_pre_call(
    state: &CreateState,
    data: Object,
    parts: &Parts,
    auth: &UserAPIKeyAuth,
) -> Result<PreCallOutput, Box<Response>> {
    let input = PreCallInput {
        data,
        request: parts,
        key: auth,
        route_type: RouteType::Responses,
        version: Some(&state.read.version),
        model: None,
        skip_guardrails: false,
    };
    match state.pre_call.pre_call(input).await {
        Ok(prepared) => Ok(prepared),
        Err(error) => Err(Box::new(
            Box::pin(pre_call_failed(state, error, auth)).await,
        )),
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

// the create handler's ModifyResponseException branch: a blocked request answers here with its own logging object
async fn guardrail_answer(
    state: &CreateState,
    prepared: PreCallOutput,
    auth: &UserAPIKeyAuth,
) -> Result<PreCallOutput, Box<Response>> {
    let Some(guardrail) = state.guardrail.as_ref() else {
        return Ok(prepared);
    };
    let checked = guardrail.check(&prepared.data).await;
    let Err(error) = checked else {
        return Ok(prepared);
    };
    let stream = prepared
        .data
        .get("stream")
        .is_some_and(|value| value.as_bool() == Some(true));
    let logging = Arc::new(Mutex::new(prepared.logging));
    let answered = blocked::answer(state, &error, stream, auth, &logging).await;
    Err(Box::new(answered))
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
