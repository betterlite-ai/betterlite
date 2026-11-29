use std::sync::Arc;

use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::completion::RouterSyncAttempt;
use super::support::{
    PreparedHidden, adopt, apply_to_item, fallbacks_disabled, prepare, text_field,
};
use super::types::{RouterError, SyncAnswer, SyncAttempt, SyncChunkStream};
use super::usage;
use super::{ORIGINAL_FUNCTION, RouterCompletion, SYNC_ATTEMPT};
use crate::call_setup::RequestMap;

struct InstalledFallback {
    stream: Box<dyn SyncChunkStream>,
    prepared: PreparedHidden,
    partial: Option<JsonObject>,
    adopted_once: bool,
}

#[derive(Clone, Copy)]
enum Phase {
    Primary,
    Fallback,
    // a fallback answer that was not a stream yields one empty item
    Empty,
    Finished,
}

// Router._completion_streaming_iterator's SyncFallbackStreamWrapper: the source, repointed when a fallback takes over.
pub struct SyncFallbackStream {
    router: RouterCompletion,
    source: Box<dyn SyncChunkStream>,
    request: RequestMap,
    messages: Json,
    model: String,
    provider: Option<String>,
    hidden: JsonObject,
    history: Vec<Json>,
    fallback: Option<InstalledFallback>,
    phase: Phase,
}

impl RouterCompletion {
    #[must_use]
    pub fn completion_stream_fallback(
        &self,
        source: Box<dyn SyncChunkStream>,
        request: RequestMap,
        messages: Json,
    ) -> SyncFallbackStream {
        SyncFallbackStream {
            model: source.model().to_owned(),
            provider: source.provider().map(str::to_owned),
            hidden: source.hidden_params(),
            history: Vec::new(),
            fallback: None,
            phase: Phase::Primary,
            router: self.clone(),
            source,
            request,
            messages,
        }
    }
}

impl SyncFallbackStream {
    fn finish(&mut self) {
        self.phase = Phase::Finished;
        self.source.close();
        if let Some(fallback) = self.fallback.as_mut() {
            fallback.stream.close();
        }
    }

    // The first attempt's items enter the history the commit check and the partial usage read.
    fn next_primary(&mut self) -> Option<Result<Json, RouterError>> {
        match self.source.next_chunk() {
            Some(Ok(item)) => {
                self.history.push(item.clone());
                Some(Ok(item))
            }
            Some(Err(error)) => self.failover(error),
            None => {
                self.finish();
                None
            }
        }
    }

    // The commit rule, then the blocking fallback executor over the request copy taken before selection.
    fn failover(&mut self, error: RouterError) -> Option<Result<Json, RouterError>> {
        let ErrorClass::MidStreamFallback(details) = &error.class else {
            self.finish();
            return Some(Err(error));
        };
        let committed = fallbacks_disabled(&self.request)
            || (!details.is_pre_first_chunk
                && (!details.generated_content.is_empty()
                    || chunks_have_generated_content(&self.history)));
        if committed {
            self.finish();
            return Some(Err(original_or(error)));
        }
        let partial = usage::partial_usage(&self.history);
        match self.run_fallback(partial) {
            Ok(()) => Iterator::next(self),
            Err(fallback_error) => {
                self.finish();
                Some(Err(original_or(fallback_error)))
            }
        }
    }

    fn run_fallback(&mut self, partial: Option<JsonObject>) -> Result<(), RouterError> {
        let parts = self.router.parts.as_ref();
        let model_group = text_field(&self.request, "model")?.to_owned();
        self.request.insert(
            String::from(ORIGINAL_FUNCTION),
            Json::Text(String::from(SYNC_ATTEMPT)),
        );
        self.request
            .insert(String::from("messages"), self.messages.clone());
        parts.fallbacks.update(&model_group, &mut self.request)?;
        let attempt: Arc<dyn SyncAttempt> = Arc::new(RouterSyncAttempt(self.router.clone()));
        let run = self.router.fallback_run(self.request.clone());
        let answer = parts
            .bridge
            .block_on(parts.fallbacks.run_sync(run, attempt))?;
        match answer {
            SyncAnswer::Response(_) => self.phase = Phase::Empty,
            SyncAnswer::Stream(stream) => {
                let prepared = prepare(stream.hidden_params());
                adopt(&mut self.hidden, &prepared);
                self.fallback = Some(InstalledFallback {
                    stream,
                    prepared,
                    partial,
                    adopted_once: false,
                });
                self.phase = Phase::Fallback;
            }
        }
        Ok(())
    }

    fn next_fallback(&mut self) -> Option<Result<Json, RouterError>> {
        let Some(state) = self.fallback.as_mut() else {
            self.finish();
            return None;
        };
        let step = fallback_step(state, &mut self.hidden);
        match step {
            Some(Ok(item)) => Some(Ok(item)),
            Some(Err(error)) => {
                self.finish();
                Some(Err(error))
            }
            None => {
                self.finish();
                None
            }
        }
    }
}

// The fallback stream repoints the wrapper once more on its first item, then each item carries its hidden params.
fn fallback_step(
    state: &mut InstalledFallback,
    hidden: &mut JsonObject,
) -> Option<Result<Json, RouterError>> {
    let Some(next) = state.stream.next_chunk() else {
        return None;
    };
    let mut item = match next {
        Ok(item) => item,
        Err(error) => return Some(Err(original_or(error))),
    };
    if !state.adopted_once {
        state.adopted_once = true;
        state.prepared = prepare(state.stream.hidden_params());
        adopt(hidden, &state.prepared);
    }
    apply_to_item(&mut item, &state.prepared);
    if let (Some(partial), Some(item_usage)) = (state.partial.as_ref(), usage::usage_object(&item))
    {
        match usage::combine(item_usage, partial) {
            Ok(combined) => {
                if let Json::Object(fields) = &mut item {
                    fields.insert(String::from("usage"), Json::Object(combined));
                }
            }
            Err(error) => return Some(Err(error)),
        }
    }
    Some(Ok(item))
}

impl Iterator for SyncFallbackStream {
    type Item = Result<Json, RouterError>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.phase {
            Phase::Primary => self.next_primary(),
            Phase::Fallback => self.next_fallback(),
            Phase::Empty => {
                self.finish();
                Some(Ok(Json::Null))
            }
            Phase::Finished => None,
        }
    }
}

impl SyncChunkStream for SyncFallbackStream {
    fn next_chunk(&mut self) -> Option<Result<Json, RouterError>> {
        Iterator::next(self)
    }

    fn close(&mut self) {
        self.finish();
    }

    fn hidden_params(&self) -> JsonObject {
        self.hidden.clone()
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn provider(&self) -> Option<&str> {
        self.provider.as_deref()
    }
}

// LiteLLM raises the original exception of a mid-stream fallback envelope in place of the envelope.
fn original_or(mut error: RouterError) -> RouterError {
    if matches!(error.class, ErrorClass::MidStreamFallback(_))
        && let Some(original) = error.original.take()
    {
        return RouterError::from(*original);
    }
    error
}

// _stream_chunks_have_generated_content: a delta carrying output commits the stream it came from.
fn chunks_have_generated_content(chunks: &[Json]) -> bool {
    chunks.iter().any(|chunk| {
        let Json::Object(fields) = chunk else {
            return false;
        };
        let Some(Json::List(choices)) = fields.get("choices") else {
            return false;
        };
        choices.first().is_some_and(delta_has_generated_content)
    })
}

fn delta_has_generated_content(choice: &Json) -> bool {
    let Json::Object(fields) = choice else {
        return false;
    };
    let Some(Json::Object(delta)) = fields.get("delta") else {
        return false;
    };
    value_is_set(delta, "content")
        || value_is_set(delta, "reasoning_content")
        || value_is_set(delta, "tool_calls")
        || value_is_set(delta, "thinking_blocks")
        || matches!(delta.get("function_call"), Some(value) if !matches!(value, Json::Null))
}

fn value_is_set(delta: &JsonObject, name: &str) -> bool {
    match delta.get(name) {
        Some(Json::Text(text)) => !text.is_empty(),
        Some(Json::List(items)) => !items.is_empty(),
        Some(_) | None => false,
    }
}
