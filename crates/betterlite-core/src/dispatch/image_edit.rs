use std::sync::Arc;

use betterlite_context::call_context::CallContext;

use super::Dispatch;
use super::error::DispatchError;
use super::log::CallOutcome;
use crate::operation::Entry;
use crate::operation::image_edit::{ImageEditFiles, ImageEditRequest, ImageEditResult};

pub async fn execute<Metadata, Client>(
    request: ImageEditRequest,
    context: &CallContext<'_, Metadata, Client>,
) -> Result<ImageEditResult, DispatchError>
where
    Metadata: Sync,
    Client: Sync,
{
    let dispatch = Arc::clone(&request.dispatch);
    let terminal = dispatch.terminal(Entry::ImageEdit, &request.call_id, context);
    let result = edit(&dispatch, &request, context).await;
    let outcome = if result.is_ok() {
        CallOutcome::Succeeded
    } else {
        CallOutcome::Failed
    };
    terminal.record(outcome, result.as_ref().err(), None);
    result
}

async fn edit<Metadata, Client>(
    dispatch: &Dispatch,
    request: &ImageEditRequest,
    context: &CallContext<'_, Metadata, Client>,
) -> Result<ImageEditResult, DispatchError>
where
    Metadata: Sync,
    Client: Sync,
{
    let deployment = dispatch.bounded_deployment(&request.model_id, &request.call_id, context)?;
    dispatch.evaluate_rules(None, &request.model_id)?;
    let files = ImageEditFiles {
        image: request.image.as_deref(),
        mask: request.mask.as_deref(),
    };
    request
        .calls
        .edit(
            deployment,
            request.prompt.as_deref(),
            files,
            &request.options,
        )
        .await
        .map_err(DispatchError::from)
}

mod tests;
