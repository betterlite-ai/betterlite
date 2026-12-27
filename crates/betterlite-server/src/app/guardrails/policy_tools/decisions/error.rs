use std::time::TryFromFloatSecsError;

use betterlite_core::decisions::DecisionsEntryError;
use betterlite_sdk::router_call_contract::error::GenericError;
use thiserror::Error;

// What fails between the decision model's call and its decisions answer; the guardrail boxes it as the upstream cause
#[derive(Debug, Error)]
pub(super) enum DecideFault {
    #[error("the decision model's timeout is not a number of seconds: {0}")]
    Timeout(#[source] TryFromFloatSecsError),
    #[error("the decisions call's arguments could not be encoded: {0}")]
    Arguments(#[source] serde_json::Error),
    #[error(transparent)]
    Router(GenericError),
    #[error(transparent)]
    Sdk(DecisionsEntryError),
}
