use betterlite_config::loader::ConfigError;
use betterlite_redact::error::RedactionError;
use betterlite_sdk::router_call_contract::executors::DuplicateCallType;
use thiserror::Error;

use crate::app::inference::router_completion::RouterPortError;
use crate::server::ServerError;

// A startup failure of the router's call bundle; a failed call itself answers GenericError.
#[derive(Debug, Error)]
pub enum RouterCallsError {
    #[error(transparent)]
    Completion(#[from] RouterPortError),
    #[error("the call type executors cannot be registered: {0}")]
    Executors(#[source] DuplicateCallType),
    #[error(
        "the bundled cl100k_base vocabulary the pass-through counter needs could not be loaded"
    )]
    Vocabulary,
    #[error("the AWS pass-through settings could not be read: {0}")]
    AwsSettings(#[source] ConfigError),
    #[error("the logging pipeline could not be read: {0}")]
    Logging(#[source] Box<ServerError>),
    #[error("the messages redactor could not be built: {0}")]
    Redactor(#[source] RedactionError),
}
