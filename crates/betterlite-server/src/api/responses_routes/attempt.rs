use std::sync::{Arc, Mutex};
use std::{collections::VecDeque, mem::take};

use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_create_http::service::StreamSetup;
use betterlite_core::operation::responses::ResponsesResult;
use betterlite_core::routes::CallType;
use betterlite_logging::{logging_state::LoggingState, payload::response::object_or_empty};
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_openai::{chat::deployment::ChatDeployment, openai_base_config::Object};
use betterlite_redact::secret::Redactor;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::{GenericRequest, GenericStream, error::GenericError};
use opentelemetry::Context;
use tokio::sync::Mutex as AsyncMutex;

use super::cached::{self, Looked, Lookup, StreamCache};
use super::{chat::BridgedReply, continuation, dispatch::Dispatched};
use super::{failed::attempt_failed, hooked::deployment_hooked, provider::Provider};
use super::{handler, processing, stream};
use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::response_cache::{CacheStepSlot, cache_step};
use crate::sse_data_generator::types::StreamFailure;
use crate::state::ServerState;
use crate::{routes::chat::streaming::ChatCalls, server::error::ChatCallsError};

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
    pub(super) call_id: String,
    pub(super) logging: Arc<Mutex<LoggingState>>,
}

#[derive(Default)]
pub(super) struct State {
    pub(super) kept: Option<Kept>,
    outputs: VecDeque<Vec<u8>>,
    pub(super) failure: Option<StreamFailure>,
    pub(super) usage: HiddenParams,
    reader: Option<Box<dyn GenericStream>>,
    pub(super) hidden: HiddenParams,
    pub(super) whole: bool,
    walk: Option<policy::Walk>,
    pending: Option<(policy::Walk, policy::Trigger)>,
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
    let provider = handler::provider(server, deployment, request.caller.as_deref(), attempts)?;
    send(provider, request, attempts).await
}

async fn send(provider: Provider, request: &GenericRequest, scope: Option<&Attempts>) -> Reply {
    let (call, args, data) = deployment_hooked(&provider, &request.args).await?;
    let logging = request.logging.as_ref().map(|log| Arc::clone(&log.state));
    let looked = if let Some(steps) = scope {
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
    let seed = continuation::logging(
        &provider.server,
        &call.model,
        CallType::Aresponses,
        scope.map(|steps| steps.call_id.as_str()),
    )
    .map_err(|error| plain_error(&error.to_string()))?;
    let dispatched = Dispatched::new(provider.clone(), seed, logging);
    let looked_cache = looked.stream_cache();
    let result = cached::create(looked, &dispatched, call, &provider.sdk, &args)
        .await
        .map_err(|error| dispatched.raised(&error))?;
    finish(provider, result, looked_cache, scope, &data).await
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
    let rows = &server.executor.deployments;
    let index = rows.iter().position(|item| item.model_id == row.model_id);
    let priced = Box::pin(processing::priced(server, result, index, data)).await;
    let mut hidden = HiddenParams::new();
    let redactor = Arc::clone(&server.redactor);
    let (answer, mut shape) = project_reply(priced, redactor, &mut hidden).await?;
    stamp_headers(&provider, &mut hidden)?;
    if let Some(steps) = attempts {
        let mut state = steps.state.lock().await;
        state.whole = matches!(shape, Shape::Body(_));
        // A complete fallback is still delivered through the open stream's generator.
        if state.whole {
            state.failure = None;
            shape = state.kept.take().map_or(shape, |kept| kept.shape);
        }
        state.kept = Some(Kept {
            bridged: provider.bridged,
            cache,
            shape,
        });
    }
    Ok((answer, hidden))
}

fn stamp_headers(provider: &Provider, hidden: &mut HiddenParams) -> Result<(), GenericError> {
    let row = &provider.deployment;
    let additional = hidden.get("additional_headers");
    let upstream = provider.stream_headers.get().cloned();
    let mut headers = upstream.unwrap_or_else(|| object_or_empty(additional));
    let group = Json::Text(row.model_group.clone());
    headers.insert("x-litellm-model-group".to_owned(), group);
    hidden.insert("additional_headers".to_owned(), Json::Object(headers));
    hidden.insert("model_id".to_owned(), Json::Text(row.model_id.clone()));
    hidden.insert("api_base".to_owned(), Json::Text(row.api_base.clone()));
    let timeout =
        transcode(&row.timeout_seconds).map_err(|error| plain_error(&error.to_string()))?;
    hidden.insert("timeout".to_owned(), timeout);
    Ok(())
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
        ResponsesResult::Chat(_) => return Err(GenericError::from(plain_error("unadapted chat"))),
    };
    Ok((Answer::Body(body), Shape::Body(created)))
}
