use thiserror::Error;

use crate::api::messages_native_call::error::MessagesNativeCallError;

// Every refusal the public entries raise before the executor runs, and the executor's own failures
#[derive(Debug, Error)]
pub enum MessagesDispatchError {
    // PublicDispatch._native_request: a call that projects to nothing has no Python implementation to run
    #[error(
        "messages has no Python implementation, so every call must project to a native request"
    )]
    NotProjected,
    // PublicDispatch._native_request: the async wrapper's inner sync call cannot be served without Python
    #[error(
        "messages has no Python implementation, so a call its bypass predicate matches cannot be served"
    )]
    Bypassed,
    #[error(transparent)]
    Native(#[from] MessagesNativeCallError),
}
