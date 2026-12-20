#![cfg(test)]

use rstest::rstest;

use super::provider_failure;
use crate::server::error::STREAM_FAILURE_MESSAGE;
use crate::sse_data_generator::types::{FailureKind, FailureParam, FailureType, StreamFailure};

fn failure(
    error_type: FailureType,
    param: FailureParam,
    message: &str,
    status: u16,
) -> StreamFailure {
    StreamFailure {
        message: message.to_owned(),
        error_type,
        param,
        status_code: Some(status),
        code: None,
        body: None,
        kind: FailureKind::Other,
    }
}

#[rstest]
#[case::typed_text_code(
    r#"{"error":{"message":"m","type":"t","param":"p","code":"429"}}"#,
    failure(FailureType::Text("t".to_owned()), FailureParam::Text("p".to_owned()), "m", 429)
)]
#[case::numeric_code(
    r#"{"error":{"message":"m","type":null,"param":null,"code":400}}"#,
    failure(FailureType::Null, FailureParam::Null, "m", 400)
)]
#[case::absent_fields(
    r#"{"error":{"message":"m"}}"#,
    failure(FailureType::Missing, FailureParam::Missing, "m", 500)
)]
#[case::unreadable_code(
    r#"{"error":{"message":7,"type":1,"param":[],"code":"rate"}}"#,
    failure(FailureType::Null, FailureParam::Null, STREAM_FAILURE_MESSAGE, 500)
)]
#[case::text_error(
    r#"{"error":"boom"}"#,
    failure(FailureType::Null, FailureParam::Null, STREAM_FAILURE_MESSAGE, 500)
)]
#[case::broken_envelope(
    r#"{"error":"#,
    failure(FailureType::Null, FailureParam::Null, STREAM_FAILURE_MESSAGE, 500)
)]
fn provider_failure_maps_fields(#[case] envelope: &str, #[case] expected: StreamFailure) {
    assert_eq!(provider_failure(envelope.as_bytes()), expected);
}
