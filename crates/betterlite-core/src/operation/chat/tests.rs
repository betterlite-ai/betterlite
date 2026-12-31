#![cfg(test)]

use std::future::pending;
use std::io;
use std::time::Duration;

use betterlite_error::envelope::WireField;
use betterlite_http::error::{FailureMapping, HttpError, ProviderFailure, StreamReadError};
use betterlite_openai::stream::SseError;
use betterlite_openai::text_completion_transport::error::{
    ErrorSource, ErrorStatus, TextCompletionError,
};
use betterlite_openai::text_completion_transport::sdk::SdkError;
use rstest::rstest;
use tokio::time::timeout;

use super::text_failure;

fn text_error(status: ErrorStatus, source: ErrorSource) -> TextCompletionError {
    TextCompletionError {
        status,
        message: String::from("Rate limit reached"),
        headers: None,
        source: Box::new(source),
    }
}

fn read_error(read: SseError) -> TextCompletionError {
    let source = ErrorSource::Sdk(Box::new(SdkError::Sse(read)));
    text_error(ErrorStatus::Missing, source)
}

// the SDK error's status reaches the mapper as it was, and an error without one carries none
#[rstest]
#[case::status(ErrorStatus::Code(429), Some(429))]
#[case::missing(ErrorStatus::Missing, None)]
#[case::null(ErrorStatus::Null, None)]
fn text_failure_keeps_the_status(#[case] status: ErrorStatus, #[case] expected: Option<u16>) {
    let failure = ProviderFailure {
        status: expected,
        error_type: WireField::MISSING,
        param: WireField::MISSING,
        message: String::from("Rate limit reached"),
        mapping: FailureMapping::Raw,
    };
    let read = text_failure(text_error(status, ErrorSource::Raised));
    assert!(
        matches!(&read, StreamReadError::Provider(got) if **got == failure),
        "{read:?}"
    );
}

#[test]
fn text_encoding_stays_local() {
    let source = serde_json::Error::io(io::Error::other("encoding failed"));
    let error = text_error(ErrorStatus::Missing, ErrorSource::Serialize(source));
    let read = text_failure(error);
    assert!(matches!(read, StreamReadError::Encode(cause) if cause.is_io()));
}

// a broken body read and a read timeout stay transport failures, and an oversized event is still the provider's
#[tokio::test]
async fn text_failure_keeps_a_broken_read_as_transport() {
    let elapsed = timeout(Duration::ZERO, pending::<()>()).await.unwrap_err();
    let body = text_failure(read_error(SseError::Body(HttpError::TooLarge { limit: 1 })));
    assert!(
        matches!(
            body,
            StreamReadError::Transport(HttpError::TooLarge { limit: 1 })
        ),
        "{body:?}"
    );
    let late = text_failure(read_error(SseError::Timeout(elapsed)));
    assert!(
        matches!(late, StreamReadError::Transport(HttpError::Timeout)),
        "{late:?}"
    );
    let oversized = text_failure(read_error(SseError::TooLarge));
    assert!(
        matches!(&oversized, StreamReadError::Provider(got) if got.status.is_none()),
        "{oversized:?}"
    );
}
