use std::collections::BTreeMap;
use std::error::Error as StdError;

use betterlite_models::decisions::Json;

use super::error::{ConfigFailure, ErrorHeaders};

pub mod list;
pub mod remix;

#[must_use]
pub fn config_failure<E>(error: E) -> ConfigFailure
where
    E: StdError + Send + Sync + 'static,
{
    ConfigFailure {
        source: Box::new(error),
    }
}

// an error header is a JSON value; the ones a reply carries as text are the ones a ProviderError keeps
#[must_use]
pub fn text_headers(headers: ErrorHeaders) -> BTreeMap<String, String> {
    headers
        .into_iter()
        .filter_map(|(name, value)| match value {
            Json::Text(text) => Some((name, text)),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
        })
        .collect()
}
