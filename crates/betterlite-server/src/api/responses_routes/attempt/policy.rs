use super::{Attempts, processing::text};
use crate::app::inference::router_routing::{failure::stream_failure, take_hidden_params};
use crate::app::inference::sdk_hooks::responses::CALL_TYPE;
use crate::{sse_data_generator::types::ItemStream, stream_chunks::StreamItem};
use async_trait::async_trait;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_router::responses_stream_fallback::continuation::continuation_input;
use betterlite_router_ports::call_ports::fallbacks::GenericFallbacksAdapter as Fallbacks;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericStream, error::GenericError};
use betterlite_sdk::router_call_types::ports::Answer;
use betterlite_sdk::router_completion::types::{FallbackRun, RouterError};
use betterlite_sdk::router_generic::ports::{GenericAttempt, GenericFallbacks};
use bytes::Bytes;
use futures_util::stream::{self, BoxStream, StreamExt as _};
use opentelemetry::Context;
use std::{mem::take, sync::Arc};

pub(crate) struct Walks(pub(crate) Arc<Fallbacks>);

pub(super) type Walk = (Arc<Fallbacks>, Box<FallbackRun>, Arc<dyn GenericAttempt>);

// The generic retry walk drops its stream marker. Let it annotate a copy of the live headers instead.
struct Hop(Arc<dyn GenericAttempt>, Arc<Attempts>);

#[async_trait]
impl GenericAttempt for Hop {
    async fn call(&self, request: RequestMap) -> Answer {
        let reply = self.0.call(request).await?;
        let GenericOutcome::Stream(reader) = reply else {
            return Ok(reply);
        };
        let params = Json::Object(reader.hidden_params());
        self.1.state.lock().await.reader = Some(reader);
        let marker = RequestMap::from([("_hidden_params".to_owned(), params)]);
        Ok(GenericOutcome::Json(Json::Object(marker)))
    }
}

#[async_trait]
impl GenericFallbacks for Walks {
    fn update(&self, model: &str, request: &mut RequestMap, key: &str) -> Result<(), RouterError> {
        self.0.update(model, request, key)
    }
    async fn run(&self, run: Box<FallbackRun>, attempt: Arc<dyn GenericAttempt>) -> Answer {
        if text(run.request.get("original_generic_function")) == Some(CALL_TYPE)
            && matches!(run.request.get("stream"), Some(Json::Bool(true)))
            && let Some(steps) = Context::current().get::<Arc<Attempts>>()
        {
            let hop = Arc::new(Hop(Arc::clone(&attempt), Arc::clone(steps)));
            steps.state.lock().await.walk = Some((Arc::clone(&self.0), run.clone(), attempt));
            let mut answer = self.0.run(run, hop).await?;
            let mut state = steps.state.lock().await;
            if let GenericOutcome::Json(Json::Object(fields)) = &mut answer
                && let Some(reader) = state.reader.take()
            {
                state.annotated = Some(take_hidden_params(fields));
                return Ok(GenericOutcome::Stream(reader));
            }
            return Ok(answer);
        }
        self.0.run(run, attempt).await
    }
}

// GenericStream carries one class. Resume a policy failure with the original class and the same router attempt.
async fn resume() -> Option<Answer> {
    let context = Context::current();
    let attempts = context.get::<Arc<Attempts>>()?;
    let mut state = attempts.state.lock().await;
    let (class, text) = state.pending.take()?;
    let (engine, mut run, attempt) = state.walk.clone()?;
    drop(state);
    if !text.is_empty() {
        match continuation_input(run.request.get("input"), &text) {
            Ok(input) => {
                run.request.insert("input".to_owned(), input);
            }
            Err(error) => return Some(Err(GenericError::from(plain_error(&error.to_string())))),
        }
    }
    Some(engine.walk(run, attempt, Some(class)).await)
}

type Frame = Result<(Vec<u8>, HiddenParams), GenericError>;

fn frames(mut reader: Box<dyn GenericStream>) -> BoxStream<'static, Frame> {
    // A held lifecycle event can be the first indication of a failure. Check before exposing it or the headers.
    async_stream::try_stream! {
        let mut unopened = true;
        loop {
            let item = reader.next_chunk().await;
            if let Some(result) = resume().await {
                match result {
                    Ok(GenericOutcome::Stream(next)) => { reader = next; continue; }
                    Ok(GenericOutcome::Json(Json::Object(mut body))) => {
                        let params = take_hidden_params(&mut body);
                        let bytes = serde_json::to_vec(&body).map_err(|error| plain_error(&error.to_string()))?;
                        yield (bytes, params);
                        break;
                    }
                    Ok(GenericOutcome::Bytes(_) | GenericOutcome::Http(_) | GenericOutcome::Json(_)) => Err(plain_error("expected a Responses answer"))?,
                    // On exhaustion the wrapper drains held events before raising its pending exception.
                    Err(_) if matches!(item, Ok(Some(_))) => {}
                    Err(error) => Err(error)?,
                }
            }
            let Some(bytes) = item? else { break };
            let params = if unopened { reader.hidden_params() } else { HiddenParams::new() };
            unopened = false;
            yield (bytes, params);
        }
    }.boxed()
}

pub(crate) async fn open(reader: Box<dyn GenericStream>) -> (ItemStream, HiddenParams) {
    let initial = reader.hidden_params();
    let mut items = frames(reader);
    let mut first = items.next().await;
    let hidden = if let Some(steps) = Context::current().get::<Arc<Attempts>>()
        && let Some(params) = steps.state.lock().await.annotated.take()
    {
        params
    } else if let Some(Ok((_, params))) = &mut first {
        take(params)
    } else {
        initial
    };
    let source = stream::iter(first).chain(items).map(|result| {
        result
            .map(|(bytes, _)| StreamItem::Bytes(Bytes::from(bytes)))
            .map_err(|error| stream_failure(error.to_string()))
    });
    (source.boxed(), hidden)
}
