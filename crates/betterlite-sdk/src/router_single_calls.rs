pub mod ports;

mod arguments;
mod attempts;
mod batch;
mod blocking;
mod calls;
mod support;
mod types;

mod tests;

use std::sync::Arc;

use betterlite_models::decisions::Json;

use crate::router_call_contract::GenericCallExecutor;
use crate::router_call_contract::error::GenericError;
use crate::router_call_contract::executors::{DuplicateCallType, GenericExecutors};
use crate::router_completion::RouterCompletion;
use crate::router_completion::types::{AsyncAnswer, SyncAnswer};

use self::ports::{BlockingFallbacks, PreCallChecks};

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
}

// What a caller asks one async call beside chat to do: Router's call name and its main argument, which the public step sets on the request.
pub enum AsyncCall<'a> {
    Embedding(Json),
    ImageGeneration(&'a str),
    Transcription(Json),
    Speech {
        input: &'a str,
        voice: Option<&'a str>,
    },
    Rerank,
    TextCompletion(&'a str),
    AdapterCompletion(&'a str),
}

// The blocking calls beside chat; text completion runs once, without the fallback executor.
pub enum BlockingCall<'a> {
    Embedding(Json),
    ImageGeneration(&'a str),
    TextCompletion(&'a str),
}

// Router.abatch_completion's two return shapes: one answer per model, or one list per message list.
pub enum BatchAnswers {
    Single(Vec<Result<AsyncAnswer, GenericError>>),
    Grouped(Vec<Vec<Result<AsyncAnswer, GenericError>>>),
}
