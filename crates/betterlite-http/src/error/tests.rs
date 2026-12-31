#![cfg(test)]

use betterlite_error::envelope::WireField;
use rstest::rstest;

use super::{FailureMapping, HttpError, ProviderFailure, StreamReadError};
use crate::proxy::transport_error::TransportError;

fn provider(status: Option<u16>) -> StreamReadError {
    let failure = ProviderFailure {
        status,
        error_type: WireField::MISSING,
        param: WireField::MISSING,
        message: String::from("upstream refused"),
        mapping: FailureMapping::Raw,
    };
    StreamReadError::Provider(Box::new(failure))
}

#[rstest]
#[case::provider(provider(Some(429)), Some(429))]
#[case::provider_without_status(provider(None), None)]
#[case::transport(StreamReadError::Transport(HttpError::Timeout), None)]
#[case::connection(StreamReadError::Connection(TransportError::BodyTooLarge { limit: 1 }), None)]
#[case::encoding(StreamReadError::Encode(serde_json::from_str::<bool>("").unwrap_err()), None)]
#[case::unsupported(StreamReadError::Unsupported("chat"), None)]
fn stream_read_error_status_is_the_provider_status(
    #[case] error: StreamReadError,
    #[case] expected: Option<u16>,
) {
    assert_eq!(error.status(), expected);
}
