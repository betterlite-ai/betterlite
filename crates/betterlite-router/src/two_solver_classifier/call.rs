use std::time::Duration;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatMessage;
use thiserror::Error;

use crate::classifier_context::error::ClassifierContextError;
use crate::classifier_context::native::NativePayload;
use crate::classifier_verdict::call::RequestKwargs;
use crate::llm_classifier::call::{
    CallRequest, ClassifierCallError, ClassifierReply, classifier_call,
};
use crate::llm_classifier::error::ClassifierError;
use crate::llm_classifier::service::ClassifierRequest;

use super::error::TwoSolverError;
use super::message::{TaskRequest, messages, task_context};
use super::settings::SolverSettings;

#[async_trait]
pub trait SolverCompletion: Send + Sync {
    async fn complete(&self, call: &SolverCall) -> Result<ClassifierReply, ClassifierCallError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SolverCall {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    pub response_format: Json,
    pub max_output_tokens: u32,
    pub reasoning_effort: Option<String>,
    pub native: Option<NativePayload>,
    pub timeout: Duration,
    pub metadata: RequestKwargs,
    pub proxy_server_request: Json,
    pub turn_off_message_logging: Option<bool>,
    pub session: RequestKwargs,
}

#[derive(Debug, Error)]
pub(super) enum PrepareError {
    #[error(transparent)]
    Context(#[from] ClassifierContextError),
    #[error(transparent)]
    Message(#[from] TwoSolverError),
    #[error(transparent)]
    Classifier(#[from] ClassifierError),
}

impl SolverCall {
    pub const STREAM: bool = false;
    pub const NUM_RETRIES: u32 = 0;
    pub const DISABLE_FALLBACKS: bool = true;

    pub(super) fn prepare(
        settings: &SolverSettings,
        request: &ClassifierRequest<'_>,
    ) -> Result<Self, PrepareError> {
        let task = task_context(&TaskRequest {
            prompt: request.prompt,
            system_prompt: request.system_prompt,
            request_kwargs: request.request_kwargs,
            messages: request.messages,
            markers: request.markers,
            encrypted_task: request.encrypted_task.is_some(),
            gate: settings.gate,
            vision: Some(&settings.vision),
        })?;
        let chat = messages(&settings.system_prompt, &task)?;
        let max_output_tokens = settings.config.max_output_tokens;
        let parts = classifier_call::<ClassifierError>(&CallRequest {
            kwargs: request.request_kwargs,
            model: &settings.model,
            messages: &chat,
            response_format: &settings.response_format,
            max_output_tokens: Some(max_output_tokens),
            reasoning_effort: settings.reasoning_effort.as_deref(),
            encrypted_task: request.encrypted_task,
        })?;
        Ok(Self {
            model: settings.model.clone(),
            messages: chat,
            response_format: settings.response_format.clone(),
            max_output_tokens,
            reasoning_effort: settings.reasoning_effort.clone(),
            native: parts.native,
            timeout: settings.timeout,
            metadata: parts.metadata,
            proxy_server_request: parts.proxy_server_request,
            turn_off_message_logging: parts.turn_off_message_logging,
            session: parts.session,
        })
    }
}
