use std::collections::VecDeque;
use std::mem::take;
use std::sync::{Arc, PoisonError};

use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_create_http::service::StreamSetup;
use betterlite_core::{operation::responses::ResponsesResult, routes::CallType};
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_openai::{chat::deployment::ChatDeployment, openai_base_config::Object};
use betterlite_redact::secret::Redactor;
use betterlite_sdk::call_wrapper::{error::plain_error, state::LoggingHandle};
use betterlite_sdk::router_call_contract::{GenericRequest, GenericStream, error::GenericError};
use opentelemetry::Context;
use tokio::sync::Mutex as AsyncMutex;

use self::events::Events;
use super::cached::{self, Looked, Lookup, StreamCache};
use super::{chat::BridgedReply, continuation, dispatch::Dispatched, handler, processing, stream};
use super::{hooked::deployment_hooked, provider::Provider};
use crate::app::inference::failure_logging::FailureExit;
use crate::app::inference::response_cache::{CacheStepSlot, cache_step};
use crate::app::mcp::transport::responses::Caller;
use crate::{routes::chat::streaming::ChatCalls, server::error::ChatCallsError};
use crate::{sse_data_generator::types::StreamFailure, state::ServerState};

pub(super) mod events;
pub(crate) mod policy;
mod tests;

// The MCP caller, cache write, stream setup and bridged reply cannot travel in router kwargs or client headers.
pub(super) struct Attempts {
    pub(super) caller: Option<Caller>,
    pub(super) chat: Result<Arc<ChatCalls>, Arc<ChatCallsError>>,
    pub(super) cache: CacheStepSlot,
    pub(super) failure: Arc<FailureExit>,
    pub(super) state: AsyncMutex<State>,
    pub(super) call_id: String,
    pub(super) logging: LoggingHandle,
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
    let scope = context.get::<Arc<Attempts>>().map(Arc::as_ref);
    let provider = handler::provider(server, deployment, request.caller.as_deref(), scope)?;
    let (call, args, data) = deployment_hooked(&provider, &request.args).await?;
    if let (Some(handle), Some(stream)) = (&request.logging, call.stream) {
        let mut state = handle.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.stream = Some(stream);
    }
    let logging = request.logging.as_ref().map(|log| Arc::clone(&log.state));
    let looked = if let Some(steps) = scope {
        let input = Lookup {
            step: cache_step(&steps.cache, &provider.server).await,
            deployment: &provider.deployment,
            data: &data,
            streaming: call.stream == Some(true),
        };
        cached::look_up(input, &steps.logging.state).await
    } else {
        Looked::Call(None)
    };
    let call_id = scope.map(|steps| steps.call_id.as_str());
    let seed = continuation::logging(&provider.server, &call.model, CallType::Aresponses, call_id)
        .map_err(|error| plain_error(&error.to_string()))?;
    let dispatched = Dispatched::new(provider.clone(), seed, logging);
    let looked_cache = looked.stream_cache();
    let result = cached::create(looked, &dispatched, call, &provider.sdk, &args)
        .await
        .map_err(|error| dispatched.raised(error))?;
    Box::pin(finish(provider, result, looked_cache, scope, &data)).await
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

async fn project_reply(
    created: ResponsesResult,
    redactor: Arc<Redactor>,
    hidden: &mut HiddenParams,
) -> Result<(Answer, Shape), GenericError> {
    let (body, kept) = match created {
        ResponsesResult::Responses(mut stamped) => {
            *hidden = take(&mut stamped.hidden);
            let body =
                transcode(&stamped.response).map_err(|error| plain_error(&error.to_string()))?;
            (body, ResponsesResult::Responses(stamped))
        }
        ResponsesResult::Raw(raw) => {
            let body =
                serde_json::from_str(raw.get()).map_err(|error| plain_error(&error.to_string()))?;
            (body, ResponsesResult::Raw(raw))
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
    Ok((Answer::Body(body), Shape::Body(kept)))
}
