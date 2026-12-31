use super::{Attempts, CALL_TYPE, processing::text};
use crate::app::inference::router_routing::{failure::stream_failure, take_hidden_params};
use crate::sse_data_generator::types::ItemStream;
use crate::stream_chunks::StreamItem;
use async_trait::async_trait;
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_router::responses_stream_fallback::continuation::continuation_input;
use betterlite_router_ports::call_ports::fallbacks::GenericFallbacksAdapter;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericStream, error::GenericError};
use betterlite_sdk::router_call_types::ports::Answer;
use betterlite_sdk::router_completion::types::{FallbackRun, RouterError};
use betterlite_sdk::router_generic::ports::{GenericAttempt, GenericFallbacks};
use bytes::Bytes;
use futures_util::{StreamExt as _, stream};
use opentelemetry::Context;
use std::{mem::take, sync::Arc};

pub(crate) struct Walks(pub(crate) Arc<GenericFallbacksAdapter>);

pub(super) type Walk = (
    Arc<GenericFallbacksAdapter>,
    Box<FallbackRun>,
    Arc<dyn GenericAttempt>,
);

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
            steps.state.lock().await.walk =
                Some((Arc::clone(&self.0), run.clone(), Arc::clone(&attempt)));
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

pub(crate) async fn open(mut reader: Box<dyn GenericStream>) -> (ItemStream, HiddenParams) {
    // A held lifecycle event can be the first indication of a failure. Check before exposing it or the headers.
    let mut items = async_stream::try_stream! {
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
    }.boxed();
    let mut first = items.next().await;
    let hidden = match &mut first {
        Some(Ok((_, params))) => take(params),
        _ => HiddenParams::new(),
    };
    let source = stream::iter(first)
        .chain(items)
        .map(|result: Result<_, GenericError>| {
            result
                .map(|(bytes, _)| StreamItem::Bytes(Bytes::from(bytes)))
                .map_err(|error| stream_failure(error.to_string()))
        });
    (source.boxed(), hidden)
}
