use std::{collections::BTreeMap, io, ptr, sync::Arc};

pub(crate) use super::admission::create;
use super::answer::{AnswerRequest, CalledRequest};
use super::{blocked, hooked, processing, provider::Provider};
use super::{chat::BridgedReply, failed::CreateExit, stream::StreamCall};
use crate::app::inference::failure_logging::{FailureExit, FailureSlot, route_exit};
use crate::app::inference::response_cache::{CacheStepSlot, cache_step};
use crate::app::inference::{sdk_hooks::SdkHooks, success_logging::SuccessExit};
use crate::custom_headers::{custom_headers, input::CustomHeadersInput};
use crate::sse_data_generator::types::StreamSource;
use crate::{data_generator_select::AsyncDataGenerator, first_byte_sse::ProducedResponse};
use axum::{http::HeaderMap, response::Response};
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_create::call::ResponsesCreateCall;
use betterlite_core::api::responses_id_security::ResponsesCall;
use betterlite_core::api::responses_routes::public_dispatch::{PublicSignature, public_request};
use betterlite_core::{operation::responses::ResponsesResult, routes::CallType};
use betterlite_logging::logging_state::pricing::takes_custom_pricing;
use betterlite_models::{controls::json_value::JsonValue, model_registration::JsonObject};
use betterlite_openai::{chat::deployment::ChatDeployment, openai_base_config::Object};
use betterlite_router::deployment_catalog::scope::litellm_model;
use bytes::Bytes;
use futures_util::stream::BoxStream;

use crate::api::responses_read_routes::error::{denial_response, failure_response, internal};
use crate::api::responses_read_routes::{processor::ProviderFailure, state::ResponsesReadState};
use crate::management_effects::wrapper::default_management_auth;
use crate::pre_call::step_port::{PreCall, PreCallOutput};
use crate::proxy_logging::session_hooks::fields::caller_tool_calls;
use crate::routes::chat::{call_hooks::RouteHooks, streaming::ChatCalls};
use crate::{auth::auth_identity::AuthContext, routing::simple_shuffle::pick_deployment};
use crate::{server::error::ChatCallsError, state::ServerState};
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
    pub(crate) cache: CacheStepSlot,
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
            let sections = &state.server.config.sections;
            let rows = &state.server.executor.deployments;
            let index = rows.iter().position(|row| ptr::addr_eq(row, deployment));
            let dispatch = &sections.vertex_embedding_dispatch.deployments;
            let params = index.and_then(|slot| dispatch.get(slot));
            let info = index.and_then(|slot| sections.model_info_v1.deployments.get(slot));
            let pricing = processing::Pricing {
                deployment,
                base_model: processing::text(params.and_then(|row| row.0.get("base_model")))
                    .or_else(|| info?.base_model.as_deref()),
                rates: index.and_then(|slot| pricing_for(&state.server, deployment, slot)),
            };
            let data = &served.hooked.data;
            let priced = Box::pin(processing::priced(state, created, &pricing, data)).await;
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

// The router also registers model_info prices and inherited cache, tier and output rates.
fn pricing_for(server: &ServerState, picked: &ChatDeployment, index: usize) -> Option<JsonObject> {
    let service = server.cost_service.service.as_ref().ok()?;
    let builtin = server.shared.model_cost.load();
    let key = |name: &str| processing::registration_key(&service.lookup, &builtin.cost_map, name);
    let router = server.shared.router_views.handle.get();
    let snapshot = router.as_ref().map(|active| active.catalog_snapshot());
    if let (Some(active), Some(catalog)) = (router, snapshot)
        && let Some(listed) = server.config.model_list.get(index)
        && let Some(spec) = catalog.models.get(index)
        && let Some(id) = spec.id()
        && (listed.model_info.id.is_none() || id == picked.model_id)
        && catalog.id_index.get(id) == Some(&index)
        && spec.model_name == picked.model_group
        && litellm_model(spec) == picked.litellm_model
        && (takes_custom_pricing(&spec.litellm_params)
            || takes_custom_pricing(&spec.model_info)
            || spec.model_info.contains_key("off_peak_pricing"))
        && let Some(raw) = active.cost_map_snapshot().entries.get(&key(id))
    {
        return serde_json::from_str(raw.get()).ok();
    }
    let sections = &server.config.sections;
    let prices = &sections.deployment_pricing_params;
    let info = sections.quality_router.deployments.get(index);
    let row = prices.configured_prices(index, info.and_then(|entry| entry.input_cost_per_token))?;
    let rates: JsonObject = transcode(&row)
        .inspect_err(|error| tracing::warn!(%error, "invalid deployment prices"))
        .ok()?;
    if row.inherits_base_rates()
        && let Some(raw) = builtin.cost_map.entries.get(&key(&picked.litellm_model))
    {
        let mut backend: JsonObject = serde_json::from_str(raw.get()).ok()?;
        backend.extend(rates);
        return Some(backend);
    }
    (!rates.is_empty()).then_some(rates)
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
        let failure = ProviderFailure::deployment(Some(&call.model));
        Box::new(failure_response(&failure, None))
    })?;
    Ok((placed(call, deployment), deployment))
}

pub(super) fn projected(
    fields: &BTreeMap<String, JsonValue>,
) -> Result<ResponsesCreateCall, Box<Response>> {
    let projection = public_request(PublicSignature::Async, &[], fields)
        .map_err(|error| Box::new(internal(&format!("{error:?}"))))?;
    projection.create_call().map_err(|error| {
        let failure = ProviderFailure::status(400, format!("{error:?}"));
        Box::new(failure_response(&failure, None))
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
