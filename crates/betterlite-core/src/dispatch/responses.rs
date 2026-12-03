use betterlite_context::call_context::CallContext;

use super::Dispatch;
use super::error::DispatchError;
use super::log::CallOutcome;
use crate::operation::Entry;
use crate::operation::responses::{ResponsesAnswer, ResponsesFailure, ResponsesRequest};

pub async fn execute<Metadata, Client>(
    request: ResponsesRequest,
    context: &CallContext<'_, Metadata, Client>,
) -> Result<ResponsesAnswer, DispatchError>
where
    Metadata: Sync,
    Client: Sync,
{
    let terminal = request
        .dispatch
        .terminal(Entry::Responses, &request.call_id, context);
    match request.calls.create(&request.call).await {
        Ok(answer) => {
            terminal.record(CallOutcome::Succeeded, None, None);
            Ok(answer)
        }
        Err(failure) => {
            let error = rejected(failure);
            terminal.record(CallOutcome::Failed, Some(&error), None);
            Err(error)
        }
    }
}

// The shared Rejected variant types error_type as text, so a null type travels to the route as an empty string
fn rejected(failure: ResponsesFailure) -> DispatchError {
    if let Some(entry) = failure.not_built {
        return DispatchError::NotBuilt { entry };
    }
    DispatchError::Rejected {
        status: failure.status,
        error_type: failure.error_type.unwrap_or_default(),
        param: failure.param,
        code: failure.code.unwrap_or_else(|| failure.status.to_string()),
        message: failure.message,
    }
}

mod tests;
