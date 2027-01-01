use thiserror::Error;

#[derive(Debug, Error)]
pub enum LegacyAttributesError {
    #[error("standard_logging_object not found in kwargs")]
    MissingStandardLoggingObject,
    #[error("could not project redacted OTel attributes: {0}")]
    Redaction(#[from] serde_json::Error),
}

mod tests;
