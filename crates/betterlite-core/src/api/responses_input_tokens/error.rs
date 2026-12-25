use thiserror::Error;

use crate::api::responses_input_messages::error::InputMessagesError;

// LiteLLM's four rejections for a token count: two missing params, the empty str/list, and every conversion failure
#[derive(Debug, Error)]
pub enum InputTokensError {
    #[error("Missing required parameter: 'model'.")]
    MissingModel,
    #[error("Missing required parameter: 'input'.")]
    MissingInput,
    #[error(
        "One of \"input\" or \"previous_response_id\" or 'prompt' or 'conversation' must be provided."
    )]
    EmptyInput,
    #[error("Invalid request for token counting: {0}")]
    InputConversion(#[source] InputMessagesError),
    #[error("Invalid request for token counting: {field}: {source}")]
    FieldConversion {
        field: &'static str,
        #[source]
        source: serde_json::Error,
    },
}

impl InputTokensError {
    // the 400 envelope's param: LiteLLM names the missing parameter and leaves it null on a conversion failure
    #[must_use]
    pub const fn param(&self) -> Option<&'static str> {
        match self {
            Self::MissingModel => Some("model"),
            Self::MissingInput => Some("input"),
            Self::EmptyInput | Self::InputConversion(_) | Self::FieldConversion { .. } => None,
        }
    }

    // the 400 envelope's code: missing_required_parameter for the three guards, null for a conversion failure
    #[must_use]
    pub const fn code(&self) -> Option<&'static str> {
        match self {
            Self::MissingModel | Self::MissingInput | Self::EmptyInput => {
                Some("missing_required_parameter")
            }
            Self::InputConversion(_) | Self::FieldConversion { .. } => None,
        }
    }
}
