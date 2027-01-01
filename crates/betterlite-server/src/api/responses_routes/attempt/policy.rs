use super::{Attempts, processing::text};
use crate::app::inference::router_routing::{self, failure::stream_failure};
use crate::app::inference::sdk_hooks::responses::CALL_TYPE;
use crate::{sse_data_generator::types::ItemStream, stream_chunks::StreamItem};
use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_router::responses_stream_fallback::continuation::continuation_input;
use betterlite_router_ports::call_ports::fallbacks::GenericFallbacksAdapter as Fallbacks;
use betterlite_router_ports::completion_ports::stamps::stamp_snapshot;
use betterlite_sdk::router_completion::types::{FallbackRun, RouterError};
use betterlite_sdk::router_generic::ports::{
    AttemptFailure, AttemptSuccess, GenericAttempt, GenericFallbacks,
};
use betterlite_sdk::{call_setup::RequestMap, call_wrapper::error::plain_error};
use betterlite_sdk::{router_call_contract::GenericOutcome, router_call_types::ports::Answer};
use bytes::Bytes;
use futures_util::stream::{self, StreamExt as _};
use opentelemetry::Context;
use std::sync::{Arc, PoisonError};

pub(crate) struct Walks(pub(crate) Arc<Fallbacks>);

pub(super) type Trigger = (ErrorClass, String);
pub(super) type Walk = (Arc<Fallbacks>, Box<FallbackRun>, Arc<dyn GenericAttempt>);

// The generic retry walk drops its stream marker. Let it annotate a copy of the live headers instead.
struct Hop(Arc<dyn GenericAttempt>, Arc<Attempts>);

#[async_trait]
impl GenericAttempt for Hop {
    async fn call(&self, request: RequestMap) -> Answer {
        self.call_for_retry(request)
            .await
            .map(|answer| answer.outcome)
            .map_err(|failure| failure.error)
    }

    async fn call_for_retry(&self, request: RequestMap) -> Result<AttemptSuccess, AttemptFailure> {
        // Keep the hop overrides and target history before the executor merges in a deployment.
        if let Some((_, run, _)) = &mut self.1.state.lock().await.walk {
            run.request.extend(request.clone());
        }
        let group = request.get("model").cloned();
        let mut reply = self.0.call_for_retry(request).await?;
        if let GenericOutcome::Stream(reader) = reply.outcome {
            let params = Json::Object(reader.hidden_params());
            let mut state = self.1.state.lock().await;
            if let Some((_, run, _)) = &mut state.walk {
                stamp_snapshot(&mut run.request, &reply.stamps);
            }
            state.reader = Some(reader);
            let marker = RequestMap::from([("_hidden_params".to_owned(), params)]);
            reply.outcome = GenericOutcome::Json(Json::Object(marker));
        }
        if let Some(model) = group
            && let GenericOutcome::Json(Json::Object(body)) = &mut reply.outcome
            && let Some(Json::Object(hidden)) = body.get_mut("_hidden_params")
            && let Some(Json::Object(headers)) = hidden.get_mut("additional_headers")
        {
            headers.insert("x-litellm-model-group".to_owned(), model);
        }
        Ok(reply)
    }
}

#[async_trait]
impl GenericFallbacks for Walks {
    fn update(
        &self,
        model: &str,
        request: &mut RequestMap,
        metadata_key: &str,
    ) -> Result<(), RouterError> {
        self.0.update(model, request, metadata_key)
    }
    async fn run(&self, run: Box<FallbackRun>, attempt: Arc<dyn GenericAttempt>) -> Answer {
        if text(run.request.get("original_generic_function")) == Some(CALL_TYPE)
            && let Some(steps) = Context::current().get::<Arc<Attempts>>()
        {
            let walk = (Arc::clone(&self.0), run, attempt);
            return launch(steps, walk, None).await;
        }
        self.0.run(run, attempt).await
    }
}

async fn launch(steps: &Arc<Attempts>, walk: Walk, pending: Option<Trigger>) -> Answer {
    let (engine, mut run, attempt) = walk;
    if let Some((_, text)) = &pending {
        if !text.is_empty() {
            let input = continuation_input(run.request.get("input"), text)
                .map_err(|error| plain_error(&error.to_string()))?;
            run.request.insert("input".to_owned(), input);
        }
        let logging = &steps.logging.state;
        let mut log = logging.lock().unwrap_or_else(PoisonError::into_inner);
        log.model_call_details.shift_remove("combined_usage_object");
        log.model_call_details.shift_remove("response_cost");
    }
    let hop = Arc::new(Hop(Arc::clone(&attempt), Arc::clone(steps)));
    steps.state.lock().await.walk = Some((Arc::clone(&engine), run.clone(), attempt));
    let failure = pending.map(|(class, _)| class);
    let mut answer = engine.walk(run, hop, failure).await?;
    let mut state = steps.state.lock().await;
    if let GenericOutcome::Json(Json::Object(fields)) = &mut answer
        && let Some(reader) = state.reader.take()
    {
        state.hidden = router_routing::take_hidden_params(fields);
        return Ok(GenericOutcome::Stream(reader));
    }
    Ok(answer)
}

pub(crate) async fn open(mut items: ItemStream, hidden: &mut HiddenParams) -> ItemStream {
    let context = Context::current();
    let Some(steps) = context.get::<Arc<Attempts>>() else {
        return items;
    };
    if steps.state.lock().await.walk.is_none() {
        return items;
    }
    let attempts = Arc::clone(steps);
    let mut frames = async_stream::stream! {
        while let Some(item) = items.next().await {
            let pending = attempts.state.lock().await.pending.take();
            let Some((walk, failure)) = pending else { yield item; continue };
            match launch(&attempts, walk, Some(failure)).await {
                Ok(GenericOutcome::Stream(next)) => { items = router_routing::stream_items(next); continue; }
                Ok(GenericOutcome::Json(Json::Object(mut body))) => {
                    attempts.state.lock().await.hidden = router_routing::take_hidden_params(&mut body);
                    yield serde_json::to_vec(&body).map(|bytes| StreamItem::Bytes(Bytes::from(bytes)))
                        .map_err(|error| stream_failure(error.to_string()));
                }
                Ok(GenericOutcome::Bytes(_) | GenericOutcome::Http(_) | GenericOutcome::Json(_)) => yield Err(stream_failure("expected a Responses answer".to_owned())),
                Err(error) => yield Err(stream_failure(error.to_string())),
            }
            break;
        }
    }.boxed();
    let first = frames.next().await;
    hidden.clone_from(&steps.state.lock().await.hidden);
    stream::iter(first).chain(frames).boxed()
}
