use std::error::Error;
use std::io::Error as IoError;

use betterlite_models::params::ParameterError;
use betterlite_openai::compatible_wire::header_map;
use betterlite_openai::openai_base_config::Headers;
use http::HeaderMap;

use crate::operation::OperationError;

// A leaf's own error keeps its text but answers as a request error, the way LiteLLM's mappers raise.
pub(super) fn rejected<E>(error: E) -> OperationError
where
    E: Error + Send + Sync + 'static,
{
    OperationError::Parameters {
        source: ParameterError::Encode {
            source: serde_json::Error::io(IoError::other(error)),
        },
    }
}

pub(super) fn encoding<E>(error: E) -> OperationError
where
    E: Error + Send + Sync + 'static,
{
    let source = serde_json::Error::io(IoError::other(error));
    OperationError::Encode { source }
}

// The credential is marked sensitive so the Debug text of a prepared request never prints it.
pub(super) fn sensitive(headers: &Headers) -> Result<HeaderMap, OperationError> {
    let mut map = header_map(headers).map_err(encoding)?;
    if let Some(value) = map.get_mut("authorization") {
        value.set_sensitive(true);
    }
    Ok(map)
}
