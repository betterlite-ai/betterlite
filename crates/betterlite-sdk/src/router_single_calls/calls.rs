use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;

use super::attempts::run_async_call;
use super::support::{bind_arguments, generic_from_router, retry_skip_id, router_from_generic};
use super::types::{CallType, CallValues};
use super::{ADAPTER_ID, FILE, INPUT, MODEL, PRIORITY, PROMPT};
use super::{AsyncCall, CallResult, RouterSingleCalls};
use crate::call_setup::RequestMap;
use crate::router_completion::ports::Schedulers;
use crate::router_completion::types::{AsyncAnswer, AsyncAttempt, RouterError};

impl AsyncCall<'_> {
    // The call that runs, and the main argument values its public step binds.
    pub(super) fn parts(self) -> (CallType, CallValues) {
        match self {
            AsyncCall::Embedding(input) => (CallType::A_EMBEDDING, CallValues::One(INPUT, input)),
            AsyncCall::ImageGeneration(prompt) => (
                CallType::A_IMAGE_GENERATION,
                CallValues::One(PROMPT, Json::Text(prompt.to_owned())),
            ),
            AsyncCall::Transcription(file) => {
                (CallType::A_TRANSCRIPTION, CallValues::One(FILE, file))
            }
            AsyncCall::Speech { input, voice } => (
                CallType::A_SPEECH,
                CallValues::Speech {
                    input: input.to_owned(),
                    voice: voice.map(str::to_owned),
                },
            ),
            AsyncCall::Rerank => (CallType::A_RERANK, CallValues::None),
            AsyncCall::AdapterCompletion(adapter_id) => (
                CallType::A_ADAPTER_COMPLETION,
                CallValues::One(ADAPTER_ID, Json::Text(adapter_id.to_owned())),
            ),
            AsyncCall::TextCompletion(prompt) => (
                CallType::A_TEXT_COMPLETION,
                CallValues::One(PROMPT, Json::Text(prompt.to_owned())),
            ),
        }
    }
}

// Router.atext_completion's queue branch: the priority leaves the request, the model group goes in for B346's queue, and the queued call binds it and the prompt again.
pub(super) async fn schedule_text(
    calls: &RouterSingleCalls,
    model: &str,
    prompt: &str,
    priority: i64,
    mut request: RequestMap,
) -> CallResult {
    request.shift_remove(PRIORITY);
    request.insert(String::from(MODEL), Json::Text(model.to_owned()));
    let retry_skip = retry_skip_id(&request);
    let attempt: Arc<dyn AsyncAttempt> = Arc::new(ScheduledTextCompletion {
        calls: calls.clone(),
        model: model.to_owned(),
        prompt: prompt.to_owned(),
    });
    let scheduler = Arc::clone(&calls.completion.parts.scheduler);
    let outcome = Schedulers::schedule(scheduler.as_ref(), request, priority, attempt).await;
    outcome.map_err(|error| generic_from_router(error, retry_skip))
}

// Router.atext_completion's queued re-entry: the same call again, with priority already gone.
pub(crate) struct ScheduledTextCompletion {
    pub(crate) calls: RouterSingleCalls,
    pub(crate) model: String,
    pub(crate) prompt: String,
}

#[async_trait]
impl AsyncAttempt for ScheduledTextCompletion {
    async fn call(&self, mut request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        let call = CallType::A_TEXT_COMPLETION;
        bind_arguments(
            &mut request,
            &self.model,
            CallValues::One(PROMPT, Json::Text(self.prompt.clone())),
            call,
        );
        run_async_call(&self.calls, call, &self.model, request)
            .await
            .map_err(router_from_generic)
    }
}
