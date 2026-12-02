use serde_json::Deserializer;
use thiserror::Error;

use crate::api::api_boundaries::ApiLimitError;

use super::BatchInputLine;

#[derive(Debug, Error)]
pub enum DecodeError {
    #[error(transparent)]
    Limit(#[from] ApiLimitError),
    #[error("{reason}")]
    Invalid {
        reason: String,
        #[source]
        source: serde_json::Error,
    },
}

// one row of the input file; the pydantic model rejects trailing bytes and unknown keys the same way
pub(super) fn decode_line(bytes: &[u8]) -> Result<BatchInputLine, DecodeError> {
    let mut decoder = Deserializer::from_slice(bytes);
    let line: BatchInputLine = serde_path_to_error::deserialize(&mut decoder).map_err(|error| {
        let reason = reason_of(&error);
        DecodeError::Invalid {
            reason,
            source: error.into_inner(),
        }
    })?;
    decoder.end().map_err(|source| DecodeError::Invalid {
        reason: source.to_string(),
        source,
    })?;
    Ok(line)
}

fn reason_of(error: &serde_path_to_error::Error<serde_json::Error>) -> String {
    let path = error.path().to_string();
    let message = error.inner().to_string();
    match path.as_str() {
        "" | "." => message,
        field => format!("{field}: {message}"),
    }
}
