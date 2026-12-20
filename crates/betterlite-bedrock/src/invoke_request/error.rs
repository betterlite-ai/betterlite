use crate::aws_endpoints::provider::BedrockInvokeProvider;
use crate::bedrock_settings::{BedrockError, ErrorInput, HeaderError};
use crate::claude_invoke::error::ClaudeInvokeError;
use crate::invoke_primitives::prompt::ConversionError;
use crate::legacy_models::constructors::ConstructorError;
use crate::nova_chat::error::NovaChatError;
use crate::openai_invoke::body::BodyError;
use crate::pegasus::error::PegasusError;
use std::error::Error as StdError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum PreparationError {
    #[error(transparent)]
    Prompt(#[from] ConversionError),
    #[error(transparent)]
    Shape(#[from] serde_json::Error),
    #[error(transparent)]
    Defaults(#[from] ConstructorError),
    #[error(transparent)]
    Header(#[from] HeaderError),
    #[error("unknown Bedrock Invoke provider")]
    Unknown(Box<BedrockError>),
}

impl PreparationError {
    pub(super) fn unknown(
        provider: Option<BedrockInvokeProvider>,
        model: &str,
    ) -> Result<Self, HeaderError> {
        let name = provider.map_or("None", BedrockInvokeProvider::name);
        let error = BedrockError::try_from(ErrorInput {
            status_code: 404,
            message: format!(
                "Bedrock Invoke HTTPX: Unknown provider={name}, model={model}. Try calling via converse route - `bedrock/converse/<model>`."
            ),
            request: None,
            body: None,
            status_code_is_synthesized: false,
            headers: None,
            response: None,
        })?;
        Ok(Self::Unknown(Box::new(error)))
    }
}

#[derive(Debug, Error)]
pub enum InvokeError<Failure: StdError + Send + Sync + 'static> {
    #[error(transparent)]
    Preparation(#[from] PreparationError),
    #[error(transparent)]
    Header(#[from] HeaderError),
    #[error(transparent)]
    Shape(#[from] serde_json::Error),
    #[error(transparent)]
    Claude(#[from] ClaudeInvokeError<Failure>),
    #[error(transparent)]
    Nova(#[from] NovaChatError),
    #[error(transparent)]
    Openai(#[from] BodyError),
    #[error(transparent)]
    Pegasus(#[from] PegasusError),
}
