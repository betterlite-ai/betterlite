pub mod ports;

mod arguments;
mod attempts;
mod batch;
mod blocking;
mod calls;
pub mod support;
mod types;

mod tests;

use std::sync::Arc;

use betterlite_models::decisions::Json;

use crate::call_setup::RequestMap;
use crate::router_call_contract::GenericCallExecutor;
use crate::router_call_contract::error::GenericError;
use crate::router_call_contract::executors::{DuplicateCallType, GenericExecutors};
use crate::router_completion::RouterCompletion;
use crate::router_completion::types::{AsyncAnswer, AttemptScope, SyncAnswer};

use self::arguments::priority_argument;
use self::attempts::run_async_call;
use self::batch::{MessageLists, batch_calls, message_lists, regroup};
use self::blocking::{bind_and_run, text_completion};
use self::calls::{ScheduledTextCompletion, schedule_text};
use self::ports::{BlockingFallbacks, PreCallChecks};
use self::support::{bind_arguments, generic_from_router};
use self::types::{CallType, CallValues};

// What each async call answers, and what each blocking call answers.
pub type CallResult = Result<AsyncAnswer, GenericError>;
pub type BlockingResult = Result<SyncAnswer, GenericError>;

pub(crate) const MODEL: &str = "model";
pub(crate) const MESSAGES: &str = "messages";
pub(crate) const PROMPT: &str = "prompt";
pub(crate) const INPUT: &str = "input";
pub(crate) const FILE: &str = "file";
pub(crate) const VOICE: &str = "voice";
pub(crate) const ADAPTER_ID: &str = "adapter_id";
pub(crate) const SPECIFIC_DEPLOYMENT: &str = "specific_deployment";
pub(crate) const METADATA: &str = "metadata";
pub(crate) const MODEL_GROUP: &str = "model_group";
pub(crate) const MODEL_INFO: &str = "model_info";
pub(crate) const DEPLOYMENT_ID: &str = "id";
pub(crate) const NUM_RETRIES: &str = "num_retries";
pub(crate) const PRIORITY: &str = "priority";
pub(crate) const CACHING: &str = "caching";
pub(crate) const CLIENT: &str = "client";
pub(crate) const ROLE: &str = "role";
pub(crate) const CONTENT: &str = "content";
pub(crate) const TEXT_COMPLETION: &str = "text_completion";

// The ten provider calls Router makes beside the chat ones, over B6020's services and B10154's executors.
#[derive(Clone)]
pub struct RouterSingleCalls {
    completion: RouterCompletion,
    blocking: Arc<dyn BlockingFallbacks>,
    checks: Arc<dyn PreCallChecks>,
    executors: Arc<GenericExecutors>,
}

impl RouterSingleCalls {
    pub fn new(
        completion: RouterCompletion,
        blocking: Arc<dyn BlockingFallbacks>,
        checks: Arc<dyn PreCallChecks>,
        executors: Vec<(String, Arc<dyn GenericCallExecutor>)>,
    ) -> Result<Self, DuplicateCallType> {
        let registry = GenericExecutors::new(executors)?;
        Ok(Self {
            completion,
            blocking,
            checks,
            executors: Arc::new(registry),
        })
    }

    // Router's async calls beside chat: the model and main argument on the request, B310's update before fallbacks, then its fallback with retries; a text priority goes to B346's queue first; every attempt hands its executor the scope's handle and picks with its caller.
    pub async fn async_call(
        &self,
        model: &str,
        call: AsyncCall<'_>,
        mut request: RequestMap,
        scope: &AttemptScope,
    ) -> CallResult {
        if let AsyncCall::TextCompletion(prompt) = &call
            && let Some(priority) = priority_argument(&request)?
        {
            let queued = ScheduledTextCompletion {
                calls: self.clone(),
                model: model.to_owned(),
                prompt: String::from(*prompt),
                scope: scope.clone(),
            };
            return schedule_text(queued, priority, request).await;
        }
        let (kind, values) = call.parts();
        bind_arguments(&mut request, model, values, kind);
        run_async_call(self, kind, model, request, scope).await
    }

    // Router's blocking calls beside chat: B306's fallback executor around B016's sync selection; text completion runs once, without the fallback executor.
    pub async fn blocking_call(
        &self,
        model: &str,
        call: BlockingCall<'_>,
        request: RequestMap,
    ) -> BlockingResult {
        match call {
            BlockingCall::TextCompletion(prompt) => {
                text_completion(self, model, prompt, request).await
            }
            BlockingCall::Embedding(input) => {
                let values = CallValues::One(INPUT, input);
                bind_and_run(self, model, CallType::EMBEDDING, values, request).await
            }
            BlockingCall::ImageGeneration(prompt) => {
                let values = CallValues::One(PROMPT, Json::Text(prompt.to_owned()));
                bind_and_run(self, model, CallType::IMAGE_GENERATION, values, request).await
            }
        }
    }

    // Router.abatch_completion: one acompletion per model, or one per (message list, model) pair, each with the call's logging object and key.
    pub async fn abatch_completion(
        &self,
        models: &[String],
        messages: Json,
        request: &RequestMap,
        scope: &AttemptScope,
    ) -> Result<BatchAnswers, GenericError> {
        match message_lists(messages)? {
            MessageLists::Single(items) => {
                let lists = [Json::List(items)];
                let answers = batch_calls(self, models, &lists, request, scope).await;
                let mapped = answers
                    .into_iter()
                    .map(|(answer, _)| answer.map_err(|error| generic_from_router(error, None)))
                    .collect();
                Ok(BatchAnswers::Single(mapped))
            }
            MessageLists::Grouped(lists) => {
                let answers = batch_calls(self, models, &lists, request, scope).await;
                let mapped = answers
                    .into_iter()
                    .map(|(answer, index)| {
                        (
                            answer.map_err(|error| generic_from_router(error, None)),
                            index,
                        )
                    })
                    .collect();
                Ok(BatchAnswers::Grouped(regroup(lists.len(), mapped)))
            }
        }
    }
}

// What a caller asks one async call beside chat to do: Router's call name and its main argument, which the public step sets on the request.
pub enum AsyncCall<'call> {
    Embedding(Json),
    ImageGeneration(&'call str),
    Transcription(Json),
    Speech {
        input: &'call str,
        voice: Option<&'call str>,
    },
    Rerank,
    TextCompletion(&'call str),
    AdapterCompletion(&'call str),
}

// The blocking calls beside chat; text completion runs once, without the fallback executor.
pub enum BlockingCall<'call> {
    Embedding(Json),
    ImageGeneration(&'call str),
    TextCompletion(&'call str),
}

// Router.abatch_completion's two return shapes: one answer per model, or one list per message list.
pub enum BatchAnswers {
    Single(Vec<Result<AsyncAnswer, GenericError>>),
    Grouped(Vec<Vec<Result<AsyncAnswer, GenericError>>>),
}
