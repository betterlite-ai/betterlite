#![cfg(test)]

use betterlite_openai::aleph_alpha::error::AlephAlphaError;
use futures_util::StreamExt as _;
use futures_util::stream;

use super::{LINE_LIMIT, StreamError, chunks};
use crate::self_hosted_dispatch::SelfHosted;

#[tokio::test]
async fn native_streams_drain_completed_lines_before_error() {
    // One network read completes two chunks before leaving an oversized line open.
    let bytes = format!(
        "{}\n{}\n{}",
        r#"{"id":"first","choices":[]}"#,
        r#"{"id":"second","choices":[]}"#,
        "x".repeat(LINE_LIMIT.saturating_add(1))
    )
    .into_bytes();
    let mut decoded = chunks(SelfHosted::Oobabooga, stream::iter([Ok(bytes)]).boxed());
    let first = decoded.next().await.unwrap().unwrap();
    assert_eq!(first.response_id(), Some("first"));
    let second = decoded.next().await.unwrap().unwrap();
    assert_eq!(second.response_id(), Some("second"));
    let failure = decoded.next().await.unwrap().unwrap_err();
    assert!(matches!(
        failure,
        StreamError::Line {
            source: AlephAlphaError::LineTooLong { limit: LINE_LIMIT }
        }
    ));
    assert!(decoded.next().await.is_none());
}
