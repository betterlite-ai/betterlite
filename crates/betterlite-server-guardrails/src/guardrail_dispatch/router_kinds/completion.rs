use std::ops::Deref;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_guardrails::content_filter_inputs::images::{
    ImageDescriptionCompletion, ImageDescriptionRequest, ImageDescriptionResponse,
};
use betterlite_guardrails::judge::call::{
    JudgeCompletion, JudgeCompletionRequest, JudgeCompletionResponse,
};
use futures_util::future::BoxFuture;
use tokio::sync::OnceCell;

use super::error::GuardCompletionError;

// The proxy router behind both guardrails: judge stands for judge_acompletion, describe_image for llm_router.acompletion
pub trait GuardCompletion: Send + Sync {
    fn judge<'call>(
        &'call self,
        request: &'call JudgeCompletionRequest,
    ) -> BoxFuture<'call, Result<JudgeCompletionResponse, GuardCompletionError>>;

    fn describe_image<'call>(
        &'call self,
        request: &'call ImageDescriptionRequest,
    ) -> BoxFuture<'call, Result<ImageDescriptionResponse, GuardCompletionError>>;

    fn has_router(&self) -> bool;
}

// guardrails build at boot before B8790 fills the slot, so every clone shares one cell and reads it per call
#[derive(Clone)]
pub struct CompletionSlot(Arc<OnceCell<Arc<dyn GuardCompletion>>>);

impl CompletionSlot {
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - the task names CompletionSlot::new() for with_stream_parts
    pub fn new() -> Self {
        Self(Arc::new(OnceCell::new()))
    }
}

impl Default for CompletionSlot {
    fn default() -> Self {
        Self::new()
    }
}

impl Deref for CompletionSlot {
    type Target = OnceCell<Arc<dyn GuardCompletion>>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

pub struct RouterJudge(pub CompletionSlot);

#[async_trait]
impl JudgeCompletion for RouterJudge {
    type Error = GuardCompletionError;

    async fn complete(
        &self,
        request: &JudgeCompletionRequest,
    ) -> Result<JudgeCompletionResponse, Self::Error> {
        let completion = self.0.get().ok_or(GuardCompletionError::EmptySlot)?;
        completion.judge(request).await
    }
}

pub struct RouterImages(pub CompletionSlot);

#[async_trait]
impl ImageDescriptionCompletion for RouterImages {
    type Error = GuardCompletionError;

    async fn describe(
        &self,
        request: &ImageDescriptionRequest,
    ) -> Result<ImageDescriptionResponse, Self::Error> {
        let completion = self.0.get().ok_or(GuardCompletionError::EmptySlot)?;
        completion.describe_image(request).await
    }
}
