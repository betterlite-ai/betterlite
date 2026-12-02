use std::error::Error;
use std::time::Duration;

use betterlite_error::proxy_exception::ProxyException;
use thiserror::Error as ThisError;

use crate::api::api_boundaries::ApiLimitError;

use super::result::RouteDiagnostic;
use super::tags::MetadataError;

#[derive(Debug, ThisError)]
pub enum BatchRouteSupportError<ProviderError>
where
    ProviderError: Error + 'static,
{
    #[error(transparent)]
    Proxy(Box<ProxyException>),
    #[error(transparent)]
    Metadata(#[from] MetadataError),
    #[error(transparent)]
    Limits(#[from] ApiLimitError),
    #[error("the provider batch create failed: {source}")]
    Provider {
        diagnostics: Vec<RouteDiagnostic>,
        #[source]
        source: ProviderError,
    },
    #[error("the provider batch create did not finish within {deadline:?}")]
    ProviderDeadline {
        deadline: Duration,
        diagnostics: Vec<RouteDiagnostic>,
    },
    #[error("the batch create data could not be encoded as JSON")]
    Encode {
        #[source]
        source: serde_json::Error,
    },
}

impl<ProviderError> From<ProxyException> for BatchRouteSupportError<ProviderError>
where
    ProviderError: Error + 'static,
{
    fn from(exception: ProxyException) -> Self {
        Self::Proxy(Box::new(exception))
    }
}
