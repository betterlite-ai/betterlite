use std::sync::Arc;

use betterlite_config::loader::ConfigError;
use betterlite_config::tls::TlsPolicyError;
use betterlite_redact::error::RedactionError;
use betterlite_sdk::router_call_contract::executors::DuplicateCallType;
use thiserror::Error;

use crate::app::inference::router_completion::RouterPortError;
use crate::routes::anthropic_messages::gateway::GatewaySetupError;
use crate::server::ServerError;

#[derive(Debug, Error)]
#[error(transparent)]
pub struct MessagesSetup(pub(crate) Arc<GatewaySetupError>);

// A startup failure of the router's call bundle; a failed call itself answers GenericError.
#[derive(Debug, Error)]
pub enum RouterCallsError {
    #[error("the call type table was shared before its routing checks were installed")]
    SharedTable,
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
    #[error("the messages host could not be built: {0}")]
    Messages(#[source] MessagesSetup),
    #[error("the generate content session's redactor could not be built: {0}")]
    Genai(#[source] RedactionError),
    #[error("the pass-through failure redactor could not be built: {0}")]
    Redactor(#[source] RedactionError),
    #[error("the decisions client's TLS settings could not be read: {0}")]
    Decisions(#[source] TlsPolicyError),
    #[error("the video client's TLS settings could not be read: {0}")]
    Videos(#[source] TlsPolicyError),
    #[error("the agent routes' TLS settings could not be read: {0}")]
    Agents(#[source] TlsPolicyError),
}
