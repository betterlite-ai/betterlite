use thiserror::Error;

// the ValueError text validate_environment raises when no key reaches it
pub const MISSING_API_KEY_MESSAGE: &str = "MiniMax API key is required. Set MINIMAX_API_KEY environment variable or pass api_key parameter.";

#[derive(Debug, Error)]
pub enum MinimaxSpeechError {
    #[error("MiniMax API key is required. Set MINIMAX_API_KEY or pass api_key")]
    MissingApiKey,
    #[error("the {name} option holds a value MiniMax cannot use")]
    Option { name: &'static str },
    #[error("Failed to parse MiniMax response: {source}")]
    Decode {
        #[source]
        source: serde_json::Error,
    },
    #[error("Error processing MiniMax response: the reply is not a JSON object")]
    NotObject,
    #[error("Error processing MiniMax response: the {field} field has the wrong type")]
    Field { field: &'static str },
    #[error("Failed to decode audio data: {source}")]
    Audio {
        #[source]
        source: base64::DecodeError,
    },
    #[error("{message}")]
    Reply { status: u16, message: String },
}

impl MinimaxSpeechError {
    // LiteLLM turns a caller value it cannot use into a 400 and every reply it cannot read into a 500
    #[must_use]
    pub const fn status_code(&self) -> Option<u16> {
        match self {
            Self::MissingApiKey => None,
            Self::Option { .. } => Some(400),
            Self::Decode { .. } | Self::NotObject | Self::Field { .. } | Self::Audio { .. } => {
                Some(500)
            }
            Self::Reply { status, .. } => Some(*status),
        }
    }
}
