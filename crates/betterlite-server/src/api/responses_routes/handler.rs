use std::ptr;
use std::sync::Arc;

pub(crate) use super::admission::create;
use super::answer::{AnswerRequest, CalledRequest};
use super::chat::BridgedReply;
use super::failed::CreateExit;
use super::stream::StreamCall;
use super::{blocked, hooked, processing};
use crate::app::inference::failure_logging::{FailureExit, FailureSlot, route_exit};
use crate::app::inference::response_cache::{CacheStepSlot, cache_step};
use crate::app::inference::sdk_hooks::SdkHooks;
use crate::app::inference::success_logging::SuccessExit;
use crate::custom_headers::{custom_headers, input::CustomHeadersInput};
use crate::data_generator_select::AsyncDataGenerator;
use crate::first_byte_sse::ProducedResponse;
use crate::sse_data_generator::types::StreamSource;
use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_create::call::ResponsesCreateCall;
use betterlite_core::api::responses_id_security::ResponsesCall;
use betterlite_core::api::responses_routes::public_dispatch::{PublicSignature, public_request};
use betterlite_core::operation::responses::ResponsesResult;
use betterlite_core::routes::CallType;
use betterlite_logging::logging_state::pricing::takes_custom_pricing;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json as DecisionJson;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object;
use bytes::Bytes;
use futures_util::stream::BoxStream;
use indexmap::IndexMap;
use std::collections::BTreeMap;
use std::io;

use super::provider::Provider;
use crate::api::responses_read_routes::error::{denial_response, failure_response, internal};
use crate::api::responses_read_routes::processor::ProviderFailure;
use crate::api::responses_read_routes::state::ResponsesReadState;
use crate::auth::auth_identity::AuthContext;
use crate::management_effects::wrapper::default_management_auth;
use crate::pre_call::step_port::{PreCall, PreCallOutput};
use crate::proxy_logging::session_hooks::fields::caller_tool_calls;
use crate::routes::chat::call_hooks::RouteHooks;
use crate::routes::chat::streaming::ChatCalls;
use crate::routing::simple_shuffle::pick_deployment;
use crate::server::error::ChatCallsError;
use crate::state::ServerState;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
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
    // B9560's cache step, built on the first create that needs it
    pub(crate) cache: CacheStepSlot,
    // B10353's failure exit, built on the first create that needs it
    pub(crate) failures: FailureSlot,
}

// what the route read from the request beside the pre-call step's output; the headers are what the headers hook receives
#[derive(Clone)]
pub(super) struct CreateCaller {
    pub(super) context: Option<AuthContext>,
    pub(super) client_model: Option<String>,
    pub(super) counter: Option<Arc<Counter>>,
    pub(super) headers: HeaderMap,
    // the polling worker runs this create, so a failed call runs no failure hook
    pub(super) polled: bool,
}

// the create built from the request data, its deployment's provider, the exit that logs its success and B8803's hooks around it
pub(super) struct Planned {
    pub(super) create: ResponsesCreateCall,
    pub(super) provider: Provider,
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
    let (planned, deployment) = match plan(state, &mut prepared.data, &caller, failure) {
        Ok(selected) => selected,
        Err(mut response) => {
            let target = response.headers_mut();
            target.extend(custom_headers(&headers, state.read.detailed_timing));
            return ProducedResponse::Plain(*response);
        }
    };
    headers.api_base = Some(deployment.api_base.clone());
    headers.model_id = Some(deployment.model_id.clone());
    headers.timeout = Some(deployment.timeout_seconds);
    let request = AnswerRequest {
        context,
        background: planned.create.background == Some(true),
        client_model: caller.client_model.as_deref(),
        counter: caller.counter.as_ref(),
    };
    let step = cache_step(&state.cache, &state.server).await;
    let outcome = Box::pin(hooked::call(planned, prepared, step)).await;
    Box::pin(complete(state, outcome, &mut headers, &request, deployment)).await
}

async fn complete(
    state: &CreateState,
    called: Result<(ResponsesResult, CalledRequest), Box<Response>>,
    headers: &mut CustomHeadersInput,
    request: &AnswerRequest<'_>,
    deployment: &ChatDeployment,
) -> ProducedResponse {
    let (mut response, hook_headers) = match called {
        Ok((created, mut served)) => {
            // The router borrows the selected row, so repeated names cannot select another row's prices.
            let rows = &state.server.config.sections.deployment_pricing_params;
            let deployments = &state.server.executor.deployments;
            let rates = deployments
                .iter()
                .position(|candidate| ptr::addr_eq(candidate, deployment))
                .and_then(|index| rows.deployments.get(index))
                .and_then(|row| {
                    transcode(row)
                        .inspect_err(|error| tracing::warn!(%error, "invalid deployment prices"))
                        .ok()
                })
                .filter(takes_custom_pricing);
            let data = &served.hooked.data;
            let priced =
                Box::pin(processing::priced(state, created, deployment, rates, data)).await;
            let produced = processing::answered(state, priced, headers, request, &mut served).await;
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

fn plan<'state>(
    state: &'state CreateState,
    data: &mut Object,
    caller: &CreateCaller,
    failure: Arc<FailureExit>,
) -> Result<(Planned, &'state ChatDeployment), Box<Response>> {
    let context = caller.context.as_ref();
    let (create, deployment) = prepare_call(state, data, context)?;
    let server = &state.server;
    let source_key = context.and_then(|value| value.principal.source_key.0.as_ref());
    // built before the call, so a logging wiring that fails to start costs no provider call
    let exit =
        SuccessExit::for_server(server).map_err(|error| Box::new(internal(&error.to_string())))?;
    let key = default_management_auth(source_key)
        .map_err(|error| Box::new(internal(&error.to_string())))?;
    let hooks = RouteHooks::for_key(server, key, &caller.headers, CallType::Aresponses);
    // one read of the SDK callback list per request, shared by the attempt and its agentic follow-ups
    let sdk = SdkHooks::snapshot(&server.sdk_callbacks, &server.shared.proxy_logging)
        .map_err(|error| Box::new(internal(&error.to_string())))?;
    let provider = Provider {
        server: Arc::clone(server),
        deployment: deployment.clone(),
        chat: state.chat.clone(),
        tool_calls: request_tool_calls(server, source_key),
        bridged: BridgedReply::default(),
        sdk: Arc::new(sdk),
    };
    let planned = Planned {
        create,
        provider,
        exit,
        hooks,
        failure: CreateExit {
            exit: failure,
            server: Arc::clone(server),
            polled: caller.polled,
        },
    };
    Ok((planned, deployment))
}

fn prepare_call<'state>(
    state: &'state CreateState,
    data: &mut Object,
    context: Option<&AuthContext>,
) -> Result<(ResponsesCreateCall, &'state ChatDeployment), Box<Response>> {
    authorize(state, data, context)?;
    let fields = transcode(data).map_err(|error| Box::new(internal(&error.to_string())))?;
    let call = projected(&fields)?;
    let deployment = pick_deployment(&state.server.executor, &call.model).map_err(|_error| {
        Box::new(failure_response(
            &ProviderFailure::deployment(Some(&call.model)),
            None,
        ))
    })?;
    Ok((placed(call, deployment), deployment))
}

// the create call aresponses' signature binds from the request fields
pub(super) fn projected(
    fields: &BTreeMap<String, JsonValue>,
) -> Result<ResponsesCreateCall, Box<Response>> {
    let projection = public_request(PublicSignature::Async, &[], fields)
        .map_err(|error| Box::new(internal(&format!("{error:?}"))))?;
    projection.create_call().map_err(|error| {
        Box::new(failure_response(
            &ProviderFailure::status(400, format!("{error:?}")),
            None,
        ))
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
    call
}

fn authorize(
    state: &CreateState,
    data: &mut Object,
    context: Option<&AuthContext>,
) -> Result<(), Box<Response>> {
    if let Some(caller) = context {
        let mut fields: IndexMap<String, DecisionJson> =
            transcode(data).map_err(|error| Box::new(internal(&error.to_string())))?;
        state
            .read
            .policy
            .authorize(ResponsesCall::Create, &mut fields, &caller.principal)
            .map_err(|error| {
                Box::new(denial_response(
                    error.to_string(),
                    error.status_code(),
                    None,
                ))
            })?;
        *data = transcode(&fields).map_err(|error| Box::new(internal(&error.to_string())))?;
    }
    Ok(())
}
