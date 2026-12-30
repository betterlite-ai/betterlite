use betterlite_http::proxy::UpstreamResponse;
use http::HeaderMap;

use crate::operation::OperationError;

#[derive(Debug, thiserror::Error)]
pub(crate) enum CallerHeaderError {
    // one header map carries one Authorization value, so the other casings could reach neither the handler nor the upstream
    #[error(
        "the Authorization header is supplied under more than one casing and the first is not an Anthropic OAuth bearer"
    )]
    RepeatedAuthorization,
}

// the caller's request is at fault, so it answers 400 and the body names the header, never a value
impl From<CallerHeaderError> for OperationError {
    fn from(error: CallerHeaderError) -> Self {
        Self::Provider {
            response: Box::new(UpstreamResponse {
                status: 400,
                headers: HeaderMap::new(),
                body: error.to_string().into_bytes(),
            }),
        }
    }
}
