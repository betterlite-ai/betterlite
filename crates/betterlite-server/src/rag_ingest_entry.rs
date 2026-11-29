pub mod entry;
pub mod pipeline;
pub mod registry;

use betterlite_config::loader::ConfigError;
use betterlite_core::rag::document::provider::IngestionProviderError;
use betterlite_core::rag::ingestion::config::IngestionSetupError;
use betterlite_core::rag::ingestion::upload::UploadError;
use betterlite_openai::api::speech_chat_bridge::audio_base64::SpeechAudioError;
use betterlite_rag::bedrock_ingestion::settings::SettingsError as BedrockSettingsError;
use betterlite_rag::s3_vectors_workflow::settings::SettingsError as S3VectorsSettingsError;
use thiserror::Error;

pub(crate) mod tests;

// The setup failures aingest maps through betterlite-error, each carrying the typed lower error
#[derive(Debug, Error)]
pub enum SetupError {
    #[error(transparent)]
    Provider(#[from] IngestionProviderError),
    #[error(transparent)]
    Ingestion(#[from] IngestionSetupError),
    #[error("the vector_store.custom_llm_provider value must be a string")]
    ProviderValue,
    #[error("the vector_store configuration cannot be read as its provider's settings")]
    Options(#[source] serde_json::Error),
    #[error(transparent)]
    Bedrock(#[from] BedrockSettingsError),
    #[error(transparent)]
    S3Vectors(#[from] S3VectorsSettingsError),
    // boxed so the errors that nest SetupError stay under result_large_err's 128-byte limit
    #[error(transparent)]
    Environment(Box<ConfigError>),
}

impl From<ConfigError> for SetupError {
    fn from(source: ConfigError) -> Self {
        Self::Environment(Box::new(source))
    }
}

// Everything aingest answers with an exception; a failed pipeline is a response, not an IngestError
#[derive(Debug, Error)]
pub enum IngestError {
    #[error(transparent)]
    Setup(#[from] SetupError),
    #[error(transparent)]
    Upload(#[from] UploadError),
    #[error(transparent)]
    File(#[from] SpeechAudioError),
}

impl IngestError {
    // type(original_exception).__name__, which exception_type reads only in its replicate and cohere arms
    #[must_use]
    pub const fn exception_type(&self) -> &'static str {
        match self {
            // a plain ValueError for setup and a missing source, and for a non-ASCII str
            Self::Setup(_)
            | Self::Upload(UploadError::MissingSource)
            | Self::File(SpeechAudioError::NonAscii) => "ValueError",
            Self::Upload(UploadError::Fetch(_)) => "HTTPError",
            Self::Upload(UploadError::HttpStatus { .. }) => "HTTPStatusError",
            // binascii.Error for a bad pad or length
            Self::File(SpeechAudioError::Padding | SpeechAudioError::Length { .. }) => "Error",
        }
    }
}
