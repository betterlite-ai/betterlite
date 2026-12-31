use std::collections::VecDeque;
use std::mem::take;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_create::call::ResponsesCreateCall;
use betterlite_core::api::responses_create_http::service::StreamSetup;
use betterlite_core::api::responses_routes::public_dispatch::{PublicSignature, public_request};
use betterlite_core::operation::responses::ResponsesResult;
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
mod tests;
use self::events::Events;

// The cache write, stream setup and bridged reply cannot travel in router kwargs or client headers.
pub(super) struct Attempts {
    pub(super) chat: Result<Arc<ChatCalls>, Arc<ChatCallsError>>,
    pub(super) cache: CacheStepSlot,
    pub(super) failure: Arc<FailureExit>,
    pub(super) kept: Mutex<Option<Kept>>,
    pub(super) logging: Arc<Mutex<LoggingState>>,
    pub(super) outputs: Mutex<VecDeque<Vec<u8>>>,
}

pub(super) struct Kept {
    pub(super) bridged: BridgedReply,
    pub(super) cache: StreamCache,
    pub(super) shape: Shape,
}

pub(super) enum Shape {
    Body(ResponsesResult),
    Stream(Box<StreamSetup>),
}

pub(crate) struct Reply {
    pub(crate) answer: Answer,
    pub(crate) hidden: HiddenParams,
}

pub(crate) enum Answer {
    Body(Json),
    Events(Box<Events>),
}

pub(crate) async fn create(
    server: Arc<ServerState>,
    deployment: ChatDeployment,
    request: &GenericRequest,
) -> Result<Reply, GenericError> {
    let context = Context::current();
    let attempts = context.get::<Arc<Attempts>>().map(Arc::as_ref);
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
) -> Result<Reply, GenericError> {
    let sdk = &provider.sdk;
    let args = pre_call_deployment_hook(&sdk.deployment, &request.args, CALL_TYPE)
        .await
        .map_err(|error| plain_error(&error.to_string()))?;
    let call = placed(project(&args)?, &provider.deployment);
    let data = transcode(&args).map_err(|error| plain_error(&error.to_string()))?;
    let logging = request.logging.as_ref().map(|log| Arc::clone(&log.state));
    let streaming = call.stream == Some(true);
    let looked = lookup(&provider, request, attempts, &data, streaming).await;
    let call_id = logging.as_ref().map_or_else(String::new, |log| {
        log.lock()
            .unwrap_or_else(PoisonError::into_inner)
            .litellm_call_id
            .clone()
    });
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

async fn lookup(
    provider: &Provider,
    request: &GenericRequest,
    attempts: Option<&Attempts>,
    data: &Object,
    streaming: bool,
) -> Looked {
    let (Some(steps), Some(logging)) = (attempts, &request.logging) else {
        return Looked::Call(None);
    };
    let input = Lookup {
        step: cache_step(&steps.cache, &provider.server).await,
        deployment: &provider.deployment,
        data,
        streaming,
    };
    cached::look_up(input, &logging.state).await
}

async fn finish(
    provider: Provider,
    result: ResponsesResult,
    cache: StreamCache,
    attempts: Option<&Attempts>,
    data: &Object,
) -> Result<Reply, GenericError> {
    let row = &provider.deployment;
    let server = &provider.server;
    let index = server
        .executor
        .deployments
        .iter()
        .position(|item| item.model_id == row.model_id);
    let priced = Box::pin(processing::priced(server, result, index, data)).await;
    let (mut reply, shape) = project_reply(priced, Arc::clone(&server.redactor)).await?;
    let hidden = &mut reply.hidden;
    if let Some(headers) = provider.stream_headers.get() {
        hidden.insert(
            "additional_headers".to_owned(),
            Json::Object(headers.clone()),
        );
    }
    hidden.insert("model_id".to_owned(), Json::Text(row.model_id.clone()));
    hidden.insert("api_base".to_owned(), Json::Text(row.api_base.clone()));
    hidden.insert(
        "timeout".to_owned(),
        transcode(&row.timeout_seconds).map_err(|error| plain_error(&error.to_string()))?,
    );
    if let Some(steps) = attempts {
        steps
            .outputs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        *steps.kept.lock().unwrap_or_else(PoisonError::into_inner) = Some(Kept {
            bridged: provider.bridged,
            cache,
            shape,
        });
    }
    Ok(reply)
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
    created: ResponsesResult,
    redactor: Arc<Redactor>,
) -> Result<(Reply, Shape), GenericError> {
    let mut hidden = HiddenParams::new();
    let (answer, shape) = match created {
        ResponsesResult::Responses(mut stamped) => {
            let body =
                transcode(&stamped.response).map_err(|error| plain_error(&error.to_string()))?;
            hidden = take(&mut stamped.hidden);
            (
                Answer::Body(body),
                Shape::Body(ResponsesResult::Responses(stamped)),
            )
        }
        ResponsesResult::Raw(raw) => {
            let body =
                serde_json::from_str(raw.get()).map_err(|error| plain_error(&error.to_string()))?;
            (Answer::Body(body), Shape::Body(ResponsesResult::Raw(raw)))
        }
        ResponsesResult::Chat(_) => {
            return Err(GenericError::from(plain_error(
                "unexpected unadapted chat response",
            )));
        }
        ResponsesResult::Live(stream) => Events::project(*stream, redactor),
        ResponsesResult::Synthetic(value) => {
            let live = stream::synthetic(*value)
                .await
                .map_err(|error| plain_error(&error.to_string()))?;
            Events::project(live, redactor)
        }
    };
    Ok((Reply { answer, hidden }, shape))
}
