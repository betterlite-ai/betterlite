use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::{collections::VecDeque, mem::take};

use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_create::call::ResponsesCreateCall;
use betterlite_core::api::responses_create_http::service::StreamSetup;
use betterlite_core::api::responses_routes::public_dispatch::{PublicSignature, public_request};
use betterlite_core::operation::responses::ResponsesResult;
use betterlite_error::error::ErrorClass;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::openai_base_config::Object;
use betterlite_redact::secret::Redactor;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::hooks::pre_call_deployment_hook;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::GenericRequest;
use betterlite_sdk::router_call_contract::error::GenericError;
use opentelemetry::Context;
use tokio::sync::Mutex as AsyncMutex;

use super::cached::{self, Looked, Lookup, StreamCache};
use super::chat::BridgedReply;
use super::continuation::Continuation;
use super::dispatch::Dispatched;
use super::failed::attempt_failed;
use super::handler::{placed, request_tool_calls};
use super::provider::Provider;
use super::{processing, stream};
use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::response_cache::{CacheStepSlot, cache_step};
use crate::app::inference::sdk_hooks::{SdkHooks, messages::status_class, responses::CALL_TYPE};
use crate::management_effects::wrapper::default_management_auth;
use crate::routes::chat::streaming::ChatCalls;
use crate::server::error::ChatCallsError;
use crate::state::ServerState;

pub(super) mod events;
pub(crate) mod policy;
mod tests;
use self::events::Events;

// The cache write, stream setup and bridged reply cannot travel in router kwargs or client headers.
pub(super) struct Attempts {
    pub(super) chat: Result<Arc<ChatCalls>, Arc<ChatCallsError>>,
    pub(super) cache: CacheStepSlot,
    pub(super) failure: Arc<FailureExit>,
    pub(super) state: AsyncMutex<State>,
    pub(super) logged: Arc<AtomicBool>,
    pub(super) call_id: String,
    pub(super) logging: Arc<Mutex<LoggingState>>,
}

#[derive(Default)]
pub(super) struct State {
    pub(super) kept: Option<Kept>,
    outputs: VecDeque<Vec<u8>>,
    walk: Option<policy::Walk>,
    pending: Option<(ErrorClass, String)>,
}

pub(super) struct Kept {
    pub(super) bridged: BridgedReply,
    pub(super) cache: StreamCache,
    pub(super) shape: Shape,
}

pub(super) enum Shape {
    Body(ResponsesResult),
    Stream(Arc<StreamSetup>),
}

type Reply = Result<(Answer, HiddenParams), GenericError>;

pub(crate) enum Answer {
    Body(Json),
    Events(Box<Events>),
}

pub(crate) async fn create(
    server: Arc<ServerState>,
    deployment: ChatDeployment,
    request: &GenericRequest,
) -> Reply {
    let context = Context::current();
    let attempts = context.get::<Arc<Attempts>>().map(Arc::as_ref);
    if let Some(steps) = attempts
        && request.args.contains_key("fallback_depth")
        && let Some((_, run, _)) = &mut steps.state.lock().await.walk
    {
        let group = Json::Text(deployment.model_group.clone());
        run.request.insert("model".to_owned(), group);
        for key in ["fallback_depth", "input", "litellm_metadata"] {
            if let Some(value) = request.args.get(key) {
                run.request.insert(key.to_owned(), value.clone());
            }
        }
    }
    let caller = request.caller.as_deref();
    let sdk = SdkHooks::snapshot(&server.sdk_callbacks, &server.shared.proxy_logging)
        .map_err(|error| plain_error(&error.to_string()))?;
    let provider = Provider {
        stream_headers: Arc::default(),
        auth: default_management_auth(caller).map_err(|error| plain_error(&error.to_string()))?,
        chat: attempts.map_or_else(|| server.chat_calls(), |steps| steps.chat.clone()),
        tool_calls: request_tool_calls(&server, caller),
        server,
        deployment,
        bridged: BridgedReply::default(),
        sdk: Arc::new(sdk),
    };
    let result = invoke(provider, request, attempts).await;
    if let (Err(error), Some(steps)) = (&result, attempts) {
        attempt_failed(&steps.failure, &steps.logging, error).await;
    }
    result
}

async fn invoke(
    provider: Provider,
    request: &GenericRequest,
    attempts: Option<&Attempts>,
) -> Reply {
    let sdk = &provider.sdk;
    let args = pre_call_deployment_hook(&sdk.deployment, &request.args, CALL_TYPE)
        .await
        .map_err(|error| plain_error(&error.to_string()))?;
    let call = placed(project(&args)?, &provider.deployment);
    let data = transcode(&args).map_err(|error| plain_error(&error.to_string()))?;
    let logging = request.logging.as_ref().map(|log| Arc::clone(&log.state));
    let looked = if let Some(steps) = attempts {
        let input = Lookup {
            step: cache_step(&steps.cache, &provider.server).await,
            deployment: &provider.deployment,
            data: &data,
            streaming: call.stream == Some(true),
        };
        cached::look_up(input, &steps.logging).await
    } else {
        Looked::Call(None)
    };
    let call_id = attempts.map_or_else(String::new, |steps| steps.call_id.clone());
    let seed = Continuation {
        provider: provider.clone(),
        call_id,
    }
    .logging(&call.model)
    .map_err(|error| plain_error(&error.to_string()))?;
    let dispatched = Dispatched::new(provider.clone(), seed, logging);
    let looked_cache = looked.stream_cache();
    let result = cached::create(looked, &dispatched, call, sdk, &args)
        .await
        .map_err(|error| dispatched.raised(&error))?;
    finish(provider, result, looked_cache, attempts, &data).await
}

async fn finish(
    provider: Provider,
    result: ResponsesResult,
    cache: StreamCache,
    attempts: Option<&Attempts>,
    data: &Object,
) -> Reply {
    let row = &provider.deployment;
    let server = &provider.server;
    let deployments = &server.executor.deployments;
    let index = deployments
        .iter()
        .position(|item| item.model_id == row.model_id);
    let priced = Box::pin(processing::priced(server, result, index, data)).await;
    let mut hidden = HiddenParams::new();
    let (answer, shape) = project_reply(priced, Arc::clone(&server.redactor), &mut hidden).await?;
    if let Some(headers) = provider.stream_headers.get() {
        let additional = Json::Object(headers.clone());
        hidden.insert("additional_headers".to_owned(), additional);
    }
    hidden.insert("model_id".to_owned(), Json::Text(row.model_id.clone()));
    hidden.insert("api_base".to_owned(), Json::Text(row.api_base.clone()));
    let timeout =
        transcode(&row.timeout_seconds).map_err(|error| plain_error(&error.to_string()))?;
    hidden.insert("timeout".to_owned(), timeout);
    if let Some(steps) = attempts {
        let mut state = steps.state.lock().await;
        state.outputs.clear();
        steps.logged.store(false, Ordering::Relaxed);
        state.kept = Some(Kept {
            bridged: provider.bridged,
            cache,
            shape,
        });
    }
    Ok((answer, hidden))
}

fn project(args: &RequestMap) -> Result<ResponsesCreateCall, GenericError> {
    let fields = transcode(args).map_err(|error| plain_error(&error.to_string()))?;
    public_request(PublicSignature::Async, &[], &fields)
        .and_then(|projection| projection.create_call())
        .map_err(|error| {
            let message = format!("{error:?}");
            GenericError::from(status_class(400, &message).unwrap_or_else(|| plain_error(&message)))
        })
}

async fn project_reply(
    mut created: ResponsesResult,
    redactor: Arc<Redactor>,
    hidden: &mut HiddenParams,
) -> Result<(Answer, Shape), GenericError> {
    let body = match created {
        ResponsesResult::Responses(ref mut stamped) => {
            *hidden = take(&mut stamped.hidden);
            transcode(&stamped.response).map_err(|error| plain_error(&error.to_string()))?
        }
        ResponsesResult::Raw(ref raw) => {
            serde_json::from_str(raw.get()).map_err(|error| plain_error(&error.to_string()))?
        }
        ResponsesResult::Live(stream) => return Ok(Events::project(*stream, redactor)),
        ResponsesResult::Synthetic(value) => {
            let live = stream::synthetic(*value)
                .await
                .map_err(|error| plain_error(&error.to_string()))?;
            return Ok(Events::project(live, redactor));
        }
        ResponsesResult::Chat(_) => {
            return Err(GenericError::from(plain_error(
                "unexpected unadapted chat response",
            )));
        }
    };
    Ok((Answer::Body(body), Shape::Body(created)))
}
