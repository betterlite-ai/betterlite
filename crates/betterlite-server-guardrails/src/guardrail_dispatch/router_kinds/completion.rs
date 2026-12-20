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

pub type CompletionSlot = OnceCell<Arc<dyn GuardCompletion>>;

pub struct RouterJudge(pub Arc<dyn GuardCompletion>);

#[async_trait]
impl JudgeCompletion for RouterJudge {
    type Error = GuardCompletionError;

    async fn complete(
        &self,
        request: &JudgeCompletionRequest,
    ) -> Result<JudgeCompletionResponse, Self::Error> {
        self.0.judge(request).await
    }
}

pub struct RouterImages(pub Arc<dyn GuardCompletion>);

#[async_trait]
impl ImageDescriptionCompletion for RouterImages {
    type Error = GuardCompletionError;

    async fn describe(
        &self,
        request: &ImageDescriptionRequest,
    ) -> Result<ImageDescriptionResponse, Self::Error> {
        self.0.describe_image(request).await
    }
}
