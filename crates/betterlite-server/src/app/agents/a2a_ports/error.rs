use betterlite_http::error::HttpError;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_sdk::call_wrapper::error::CallError;
use http::header::InvalidHeaderValue;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum A2aPortError {
    #[error("the A2A provider URL {url} is not a valid URL")]
    Url {
        url: String,
        #[source]
        source: url::ParseError,
    },
    #[error("an A2A provider request header cannot be sent")]
    Headers(#[source] http::Error),
    #[error("the A2A token request content type {content_type} cannot be sent")]
    ContentType {
        content_type: &'static str,
        #[source]
        source: InvalidHeaderValue,
    },
    #[error("the A2A provider request body could not be encoded")]
    Encode(#[source] serde_json::Error),
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error("the A2A agent answer is not JSON")]
    NotJson(#[source] serde_json::Error),
    #[error("the A2A provider stream failed after its headers arrived")]
    Read(#[source] HttpError),
}

#[derive(Debug, Error)]
pub enum A2aCompletionError {
    #[error("the A2A agent's litellm_params cannot be read as completion arguments")]
    Params(#[source] serde_json::Error),
    // a litellm.BadRequestError, which the A2A route answers with -32602 and HTTP 400
    #[error("the A2A completion was refused as a bad request")]
    BadRequest(#[source] Box<CallError>),
    #[error("the A2A completion failed")]
    Failed(#[source] Box<CallError>),
    #[error("the A2A completion answered in a shape the bridge did not ask for")]
    Unexpected,
    #[error("the A2A completion answer could not be decoded")]
    Decode(#[source] serde_json::Error),
}
