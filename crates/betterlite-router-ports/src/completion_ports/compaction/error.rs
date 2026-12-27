use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_router::compaction_history::error::{CompactionError, ErrorKind};
use betterlite_router::router_compaction::error::{RouterCompactionError, SummaryError};
use betterlite_router::static_eligibility::tokens::TokenCountError;
use betterlite_sdk::router_completion::types::RouterError;
use thiserror::Error;

use crate::completion_ports::error_classes::context;

// the one error type the port's token count and its summary call share, as B336's Summarizing makes them
#[derive(Debug, Error)]
pub enum CompactionPortError {
    #[error(transparent)]
    Count(#[from] TokenCountError),
    // the child call's own error, which LiteLLM lets out of compact_to_fit unchanged
    #[error(transparent)]
    Summary(RouterError),
}

type Status400 = fn(Box<ResponseDetails<400>>) -> ErrorClass;

fn failed_compaction(
    error: &RouterCompactionError<CompactionPortError>,
) -> Option<&CompactionError> {
    match error {
        RouterCompactionError::Compaction(found) => Some(found),
        RouterCompactionError::Summary(summary) => match summary.as_ref() {
            SummaryError::Incomplete(found) => Some(found),
            SummaryError::Executor(_)
            | SummaryError::Dispatch(_)
            | SummaryError::Timeout(_)
            | SummaryError::Response(_) => None,
        },
        RouterCompactionError::Admission(_)
        | RouterCompactionError::Count(_)
        | RouterCompactionError::Privacy(_) => None,
    }
}

#[must_use]
pub fn router_error(
    error: &RouterCompactionError<CompactionPortError>,
    model: &str,
) -> RouterError {
    if let RouterCompactionError::Summary(summary) = error
        && let SummaryError::Dispatch(CompactionPortError::Summary(child)) = summary.as_ref()
    {
        return child.clone();
    }
    let compaction = failed_compaction(error);
    let (class, message, origin): (Status400, String, &str) =
        if let RouterCompactionError::Admission(exceeded) = error {
            let message = format!("litellm._pre_call_checks: {exceeded}");
            (ErrorClass::ContextWindowExceeded, message, model)
        } else if let RouterCompactionError::Summary(summary) = error
            && let SummaryError::Executor(failed) = summary.as_ref()
        {
            (ErrorClass::BadRequest, failed.to_string(), model)
        } else if let Some(found) = compaction {
            // a Conversion failure is the transform's own plain exception
            let class: Status400 = match found.kind {
                ErrorKind::Rejected => ErrorClass::BadRequest,
                ErrorKind::Unavailable => ErrorClass::ContextWindowExceeded,
                ErrorKind::Conversion => return RouterError::from(found.reason.clone()),
            };
            (class, found.to_string(), found.model.as_str())
        } else {
            return RouterError::from(error.to_string());
        };
    let details = ResponseDetails::<400>::from(context(message, Some(origin), Some("")));
    RouterError::from(class(Box::new(details)))
}
