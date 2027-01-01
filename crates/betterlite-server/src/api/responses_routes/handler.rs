use std::{collections::BTreeMap, io, sync::Arc};

pub(crate) use super::admission::create;
use super::answer::{AnswerRequest, CalledRequest};
use super::{blocked, hooked, processing, provider::Provider};
use super::{chat::BridgedReply, failed::CreateExit, stream::StreamCall};
use crate::app::inference::failure_logging::{FailureExit, FailureSlot, route_exit};
use crate::app::inference::response_cache::CacheStepSlot;
use crate::app::inference::{sdk_hooks::SdkHooks, success_logging::SuccessExit};
use crate::app::mcp::transport::responses::Caller;
use crate::custom_headers::{custom_headers, input::CustomHeadersInput};
use crate::sse_data_generator::types::StreamSource;
use crate::{data_generator_select::AsyncDataGenerator, first_byte_sse::ProducedResponse};
use axum::{http::HeaderMap, response::Response};
use betterlite_config::sections::settings::JsonValue as WireValue;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_create::call::ResponsesCreateCall;
use betterlite_core::api::responses_id_security::ResponsesCall;
use betterlite_core::api::responses_routes::public_dispatch::{PublicSignature, public_request};
use betterlite_core::{operation::responses::ResponsesResult, routes::CallType};
use betterlite_logging::logging_pre_post::masking::mask_api_base;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::spend_bodies::redaction::should_redact_message_logging;
use betterlite_models::decisions::Json;
use betterlite_models::{controls::json_value::JsonValue, model_registration::JsonObject};
use betterlite_openai::request::is_credential_header;
use betterlite_openai::{chat::deployment::ChatDeployment, openai_base_config::Object};
use bytes::Bytes;
use futures_util::stream::BoxStream;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;

use super::attempt::Attempts;
use crate::api::responses_read_routes::error::{denial_response, internal};
use crate::api::responses_read_routes::state::ResponsesReadState;
use crate::app::inference::sdk_hooks::messages::status_class;
use crate::auth::auth_identity::AuthContext;
use crate::management_effects::wrapper::default_management_auth;
use crate::pre_call::step_port::{PreCall, PreCallOutput};
use crate::proxy_logging::session_hooks::fields::caller_tool_calls;
use crate::routes::chat::{call_hooks::RouteHooks, streaming::ChatCalls};
use crate::{server::error::ChatCallsError, state::ServerState};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_tokenizer::count::Counter;

pub(crate) struct CreateState {
    pub(crate) server: Arc<ServerState>,
    pub(crate) read: ResponsesReadState,
    pub(crate) pre_call: Arc<dyn PreCall<UserAPIKeyAuth>>,
    pub(crate) generator: Arc<
        dyn AsyncDataGenerator<
                StreamCall,
                Response = StreamSource,
                Stream = BoxStream<'static, Result<Bytes, io::Error>>,
            > + Send
            + Sync,
    >,
    pub(crate) guardrail: Option<Arc<dyn blocked::CreateGuardrail>>,
    pub(crate) failure: Option<Arc<dyn blocked::FailureDispatch>>,
    // built once per mount, like the Messages gateway keeps its chat; a setup error answers at request time
    pub(crate) chat: Result<Arc<ChatCalls>, Arc<ChatCallsError>>,
    pub(crate) cache: CacheStepSlot,
    pub(crate) failures: FailureSlot,
}

// what the route read from the request beside the pre-call step's output; the headers are what the headers hook receives
#[derive(Clone)]
pub(super) struct CreateCaller {
    pub(super) address: Option<String>,
    pub(super) context: Option<AuthContext>,
    pub(super) client_model: Option<String>,
    pub(super) counter: Option<Arc<Counter>>,
    pub(super) headers: HeaderMap,
    // the polling worker runs this create, so a failed call runs no failure hook
    pub(super) polled: bool,
}

pub(super) struct Planned {
    pub(super) caller: Option<Caller>,
    pub(super) exit: SuccessExit,
    pub(super) hooks: RouteHooks,
    pub(super) failure: CreateExit,
}

pub(super) fn request_tool_calls(
    server: &ServerState,
    source_key: Option<&UserAPIKeyAuth>,
) -> Arc<DualLocalCache> {
    caller_tool_calls(
        &server.shared.tool_calls,
        server.config.general_settings.master_key.is_some(),
        source_key,
    )
}

pub(super) async fn execute(
    state: &CreateState,
    mut prepared: PreCallOutput,
    caller: CreateCaller,
) -> ProducedResponse {
    let context = caller.context.as_ref();
    let source_key = context.and_then(|value| value.principal.source_key.0.as_ref());
    let mut headers = match processing::headers(&state.read.version, &prepared, source_key) {
        Ok(headers) => headers,
        Err(error) => return ProducedResponse::Plain(internal(&error.to_string())),
    };
    let failure = match route_exit(&state.failures, &state.server).await {
        Ok(exit) => exit,
        Err(error) => return ProducedResponse::Plain(internal(&error.to_string())),
    };
    let planned = match plan(state, &mut prepared.data, &caller, failure) {
        Ok(selected) => selected,
        Err(mut response) => {
            let target = response.headers_mut();
            target.extend(custom_headers(&headers, state.read.detailed_timing));
            return ProducedResponse::Plain(*response);
        }
    };
    let request = AnswerRequest {
        context,
        background: prepared.data.get("background").and_then(WireValue::as_bool) == Some(true),
        client_model: caller.client_model.as_deref(),
        counter: caller.counter.as_ref(),
    };
    let outcome = Box::pin(hooked::call(planned, prepared, state)).await;
    Box::pin(complete(state, outcome, &mut headers, &request)).await
}

async fn complete(
    state: &CreateState,
    called: Result<(ResponsesResult, CalledRequest, Object), Box<Response>>,
    headers: &mut CustomHeadersInput,
    request: &AnswerRequest<'_>,
) -> ProducedResponse {
    let (mut response, hook_headers) = match called {
        Ok((created, mut served, hidden)) => {
            headers.hidden_params = hidden;
            let produced =
                processing::answered(state, created, headers, request, &mut served).await;
            // get_custom_headers reads the key a cache hit stamped, on the hidden params or beside a replayed stream
            headers.cache_key = served.cache_key;
            (produced, served.headers)
        }
        Err(failure) => (ProducedResponse::Plain(*failure), HeaderMap::new()),
    };
    let target = match &mut response {
        ProducedResponse::Plain(plain) => plain.headers_mut(),
        ProducedResponse::Streaming(streamed) => &mut streamed.headers,
    };
    target.extend(custom_headers(headers, state.read.detailed_timing));
    // the headers hook's answer goes over the route's own headers
    target.extend(hook_headers);
    response
}

fn plan(
    state: &CreateState,
    data: &mut Object,
    caller: &CreateCaller,
    failure: Arc<FailureExit>,
) -> Result<Planned, Box<Response>> {
    let context = caller.context.as_ref();
    authorize(state, data, context)?;
    let server = &state.server;
    let source_key = context.and_then(|value| value.principal.source_key.0.as_ref());
    let exit =
        SuccessExit::for_server(server).map_err(|error| Box::new(internal(&error.to_string())))?;
    let key = default_management_auth(source_key)
        .map_err(|error| Box::new(internal(&error.to_string())))?;
    let hooks = RouteHooks::for_key(server, key, &caller.headers, CallType::Aresponses);
    Ok(Planned {
        caller: source_key.map(|auth| Caller {
            auth: Arc::new(auth.clone()),
            address: caller.address.clone(),
        }),
        exit,
        hooks,
        failure: CreateExit {
            exit: failure,
            server: Arc::clone(server),
            polled: caller.polled,
        },
    })
}

pub(super) fn provider(
    server: Arc<ServerState>,
    deployment: ChatDeployment,
    source_key: Option<&UserAPIKeyAuth>,
    attempts: Option<&Attempts>,
) -> Result<Provider, GenericError> {
    let sdk = SdkHooks::snapshot(&server.sdk_callbacks, &server.shared.proxy_logging)
        .map_err(|error| plain_error(&error.to_string()))?;
    Ok(Provider {
        caller: attempts.and_then(|steps| steps.caller.clone()),
        rejection: Arc::default(),
        stream_headers: Arc::default(),
        auth: default_management_auth(source_key)
            .map_err(|error| plain_error(&error.to_string()))?,
        chat: attempts.map_or_else(|| server.chat_calls(), |steps| steps.chat.clone()),
        tool_calls: request_tool_calls(&server, source_key),
        server,
        deployment,
        bridged: BridgedReply::default(),
        sdk: Arc::new(sdk),
    })
}

pub(super) fn projected(
    fields: &BTreeMap<String, JsonValue>,
) -> Result<ResponsesCreateCall, GenericError> {
    let projection = public_request(PublicSignature::Async, &[], fields)
        .map_err(|error| plain_error(&format!("{error:?}")))?;
    projection.create_call().map_err(|error| {
        let message = format!("{error:?}");
        GenericError::from(status_class(400, &message).unwrap_or_else(|| plain_error(&message)))
    })
}

// the router's merge of the picked deployment: its model, base, key and timeout over the client's call
pub(super) fn placed(
    mut call: ResponsesCreateCall,
    deployment: &ChatDeployment,
) -> ResponsesCreateCall {
    call.model.clone_from(&deployment.litellm_model);
    call.api_base = Some(deployment.api_base.clone());
    call.api_key.clone_from(&deployment.api_key);
    call.timeout = Some(deployment.timeout_seconds);
    // HTTPX builds Basic from the base's userinfo when it sends, over any Authorization the headers carry
    if let Some(basic) = &deployment.authorization {
        let headers = call.extra_headers.get_or_insert_default();
        headers.retain(|name, _| !name.eq_ignore_ascii_case("authorization"));
        let value = basic.expose_secret().to_owned();
        headers.insert(String::from("Authorization"), value);
    }
    call
}

pub(crate) fn redact_messages(state: &LoggingState, exit: &SuccessExit) -> bool {
    should_redact_message_logging(
        Some(&state.litellm_params),
        Some(&state.callback_dynamic_params),
        exit.handler.privacy.current().turn_off_message_logging,
    )
}

pub(crate) fn retain_log_headers<Value>(headers: &mut IndexMap<String, Value>) {
    headers.retain(|name, _| {
        let lower = name.to_ascii_lowercase();
        !is_credential_header(lower.trim_start_matches("llm_provider-"))
    });
}

// Only the logged copy changes, since the route also uses the router's hidden params to serve the reply.
pub(super) fn protect_hidden(hidden: &mut JsonObject, redact: bool) {
    if let Some(Json::Text(base)) = hidden.get_mut("api_base") {
        *base = mask_api_base(base);
    }
    for key in ["headers", "additional_headers"] {
        if let Some(Json::Object(headers)) = hidden.get_mut(key) {
            retain_log_headers(headers);
        }
    }
    if redact {
        hidden.shift_remove("original_response");
    }
}

fn authorize(
    state: &CreateState,
    data: &mut Object,
    context: Option<&AuthContext>,
) -> Result<(), Box<Response>> {
    if let Some(caller) = context {
        let mut fields: JsonObject =
            transcode(data).map_err(|error| Box::new(internal(&error.to_string())))?;
        let policy = &state.read.policy;
        if let Err(error) = policy.authorize(ResponsesCall::Create, &mut fields, &caller.principal)
        {
            let denied = denial_response(error.to_string(), error.status_code(), None);
            return Err(Box::new(denied));
        }
        *data = transcode(&fields).map_err(|error| Box::new(internal(&error.to_string())))?;
    }
    Ok(())
}
