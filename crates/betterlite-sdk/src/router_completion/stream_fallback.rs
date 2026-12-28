use std::sync::Arc;

use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::completion::RouterSyncAttempt;
use super::support::{fallbacks_disabled, text_field};
use super::types::{
    AttemptScope, PreparedHidden, RouterError, SyncAnswer, SyncAttempt, SyncChunkStream,
};
use super::{ORIGINAL_FUNCTION, RouterCompletion, SYNC_ATTEMPT};
use crate::call_setup::RequestMap;

pub(crate) struct InstalledFallback {
    stream: Box<dyn SyncChunkStream>,
    prepared: PreparedHidden,
    partial: Option<JsonObject>,
    adopted_once: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum Phase {
    Primary,
    Fallback,
    // a fallback answer that was not a stream yields one empty item
    Empty,
    Finished,
}

// Router._completion_streaming_iterator's SyncFallbackStreamWrapper: the source, repointed when a fallback takes over.
pub(crate) struct SyncFallbackStream {
    pub(crate) router: RouterCompletion,
    pub(crate) scope: AttemptScope,
    pub(crate) source: Box<dyn SyncChunkStream>,
    pub(crate) request: RequestMap,
    pub(crate) messages: Json,
    pub(crate) model: String,
    pub(crate) provider: Option<String>,
    pub(crate) hidden: JsonObject,
    pub(crate) base_hidden: Option<JsonObject>,
    pub(crate) history: Vec<Json>,
    pub(crate) fallback: Option<InstalledFallback>,
    pub(crate) phase: Phase,
}

// the wrapper over the primary source, holding the call's scope so a fallback attempt keeps the handle and the caller
#[must_use]
pub(crate) fn completion_stream_fallback(
    router: &RouterCompletion,
    source: Box<dyn SyncChunkStream>,
    request: RequestMap,
    messages: Json,
    scope: AttemptScope,
) -> SyncFallbackStream {
    SyncFallbackStream {
        model: source.model().to_owned(),
        provider: source.provider().map(str::to_owned),
        hidden: source.hidden_params(),
        base_hidden: None,
        history: Vec::new(),
        fallback: None,
        phase: Phase::Primary,
        router: router.clone(),
        scope,
        source,
        request,
        messages,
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
        let produced = !details.is_pre_first_chunk && {
            let helpers = self.router.parts.helpers.as_ref();
            !details.generated_content.is_empty() || helpers.has_generated_content(&self.history)
        };
        if fallbacks_disabled(&self.request) || produced {
            self.finish();
            return Some(Err(original_or(error)));
        }
        let partial = self.router.parts.helpers.partial_usage(&self.history);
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
        let attempt: Arc<dyn SyncAttempt> = Arc::new(RouterSyncAttempt {
            router: self.router.clone(),
            scope: self.scope.clone(),
        });
        let run = self
            .router
            .fallback_run(self.request.clone(), self.scope.caller.clone());
        let answer = parts
            .bridge
            .block_on(parts.fallbacks.run_sync(Box::new(run), attempt))?;
        match answer {
            SyncAnswer::Response(_) => self.phase = Phase::Empty,
            SyncAnswer::Stream(stream) => {
                let prepared = self.adopt_hidden(stream.hidden_params());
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

    // _prepare_fallback_hidden_params and adopt_fallback_response_headers: a replacement, not a merge.
    fn adopt_hidden(&mut self, hidden: JsonObject) -> PreparedHidden {
        let helpers = self.router.parts.helpers.as_ref();
        let prepared = helpers.prepare_hidden(hidden);
        if let Some((adopted, base)) = helpers.adopted_hidden(&prepared) {
            self.hidden = adopted;
            self.base_hidden = Some(base);
        }
        prepared
    }

    fn next_fallback(&mut self) -> Option<Result<Json, RouterError>> {
        let step = self.fallback_step();
        if !matches!(&step, Some(Ok(_))) {
            self.finish();
        }
        step
    }

    // The fallback stream repoints the wrapper once more on its first item, then each item carries its hidden params.
    fn fallback_step(&mut self) -> Option<Result<Json, RouterError>> {
        let state = self.fallback.as_mut()?;
        let next = state.stream.next_chunk()?;
        let mut item = match next {
            Ok(item) => item,
            Err(error) => return Some(Err(original_or(error))),
        };
        let helpers = self.router.parts.helpers.as_ref();
        if !state.adopted_once {
            state.adopted_once = true;
            let prepared = helpers.prepare_hidden(state.stream.hidden_params());
            if let Some((adopted, base)) = helpers.adopted_hidden(&prepared) {
                self.hidden = adopted;
                self.base_hidden = Some(base);
            }
            state.prepared = prepared;
        }
        helpers.apply_to_item(&mut item, &state.prepared);
        if let (Some(partial), Some(item_usage)) = (state.partial.as_ref(), item_usage(&item)) {
            let combined = match helpers.combine_usage(item_usage, partial) {
                Ok(merged) => merged,
                Err(error) => return Some(Err(error)),
            };
            set_usage(&mut item, combined);
        }
        Some(Ok(item))
    }
}

// _combine_fallback_usage writes the merged usage back onto the fallback item.
fn set_usage(item: &mut Json, usage: JsonObject) {
    if let Json::Object(fields) = item {
        fields.insert(String::from("usage"), Json::Object(usage));
    }
}

// _combine_fallback_usage reads the fallback item's own usage and adds the failed stream's partial usage.
fn item_usage(item: &Json) -> Option<&JsonObject> {
    let Json::Object(fields) = item else {
        return None;
    };
    if let Some(Json::Object(usage)) = fields.get("usage") {
        return Some(usage);
    }
    None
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

    fn base_hidden_params(&self) -> Option<JsonObject> {
        self.base_hidden.clone()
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
