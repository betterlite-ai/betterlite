use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;

use super::arguments::priority_argument;
use super::attempts::run_async_call;
use super::support::{bind_arguments, generic_from_router, retry_skip_id, router_from_generic};
use super::types::{CallType, CallValues};
use super::{ADAPTER_ID, FILE, INPUT, PRIORITY, PROMPT, VOICE};
use super::{AsyncCall, CallResult, RouterSingleCalls};
use crate::call_setup::RequestMap;
use crate::router_completion::ports::Schedulers;
use crate::router_completion::types::{AsyncAnswer, AsyncAttempt, RouterError};

impl AsyncCall<'_> {
    // The call that runs, and the main argument values its public step binds.
    fn parts(self) -> (CallType, CallValues) {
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

impl RouterSingleCalls {
    // Router's async calls beside chat: the model and main argument on the request, B310's update before fallbacks, then its fallback with retries; a text priority goes to B346's queue first.
    pub async fn async_call(
        &self,
        model: &str,
        call: AsyncCall<'_>,
        mut request: RequestMap,
    ) -> CallResult {
        if let AsyncCall::TextCompletion(prompt) = &call
            && let Some(priority) = priority_argument(&request)?
        {
            return schedule_text(self, model, prompt, priority, request).await;
        }
        let (kind, values) = call.parts();
        bind_arguments(&mut request, model, values, kind);
        run_async_call(self, kind, model, request).await
    }
}

// Router.atext_completion's queue branch: the priority leaves the request and B346 re-enters the call without it.
async fn schedule_text(
    calls: &RouterSingleCalls,
    model: &str,
    prompt: &str,
    priority: i64,
    mut request: RequestMap,
) -> CallResult {
    request.shift_remove(PRIORITY);
    let retry_skip = retry_skip_id(&request);
    let attempt: Arc<dyn AsyncAttempt> = Arc::new(ScheduledTextCompletion {
        calls: calls.clone(),
        model: model.to_owned(),
        prompt: prompt.to_owned(),
    });
    let scheduler = Arc::clone(&calls.completion.parts.scheduler);
    let scheduled = Schedulers::schedule(scheduler.as_ref(), request, priority, attempt).await;
    scheduled.map_err(|error| generic_from_router(error, retry_skip))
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
