use std::sync::Arc;

use betterlite_context::call_context::CallContext;

use super::Dispatch;
use super::error::DispatchError;
use super::log::CallOutcome;
use crate::operation::Entry;
use crate::operation::image_generation::{ImageGenerationRequest, ImageGenerationResult};

pub async fn execute<Metadata, Client>(
    request: ImageGenerationRequest,
    context: &CallContext<'_, Metadata, Client>,
) -> Result<ImageGenerationResult, DispatchError>
where
    Metadata: Sync,
    Client: Sync,
{
    let dispatch = Arc::clone(&request.dispatch);
    let terminal = dispatch.terminal(Entry::ImageGeneration, &request.call_id, context);
    let result = generate(&dispatch, &request, context).await;
    let outcome = if result.is_ok() {
        CallOutcome::Succeeded
    } else {
        CallOutcome::Failed
    };
    terminal.record(outcome, result.as_ref().err(), None);
    result
}

async fn generate<Metadata, Client>(
    dispatch: &Dispatch,
    request: &ImageGenerationRequest,
    context: &CallContext<'_, Metadata, Client>,
) -> Result<ImageGenerationResult, DispatchError>
where
    Metadata: Sync,
    Client: Sync,
{
    let deployment = dispatch.bounded_deployment(&request.model_id, &request.call_id, context)?;
    // image guardrails arrive with their later task, so no rule sees this request yet
    dispatch.evaluate_rules(None, &request.model_id)?;
    request
        .calls
        .generate(deployment, &request.prompt, &request.optional_params)
        .await
        .map_err(DispatchError::from)
}

mod tests;
