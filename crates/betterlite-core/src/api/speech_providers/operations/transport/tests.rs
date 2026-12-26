#![cfg(test)]

use betterlite_http::error::HttpError;
use betterlite_openai::files::transport::StreamReply;
use futures_util::StreamExt as _;
use futures_util::stream;
use http::HeaderMap;
use rstest::rstest;

use super::buffered;
use crate::api::speech_call::error::SpeechCallError;

#[rstest]
#[case::utf8(429, b"rate limited", "rate limited")]
#[case::invalid_utf8(401, b"\xff", "the upstream error body is not UTF-8:")]
#[tokio::test]
async fn speech_providers_error_body(
    #[case] status: u16,
    #[case] bytes: &[u8],
    #[case] expected: &str,
) {
    let reply = StreamReply {
        status,
        headers: HeaderMap::new(),
        body: stream::iter([Ok::<Vec<u8>, HttpError>(bytes.to_vec())]).boxed(),
    };
    let Err(SpeechCallError::Provider {
        status: actual,
        message,
        error_type,
        param,
        code,
    }) = buffered(reply).await
    else {
        panic!("the upstream status must remain a provider error");
    };
    assert_eq!(actual, status);
    assert!(message.starts_with(expected));
    assert_eq!(error_type, None);
    assert_eq!(param, None);
    assert_eq!(code, None);
}
