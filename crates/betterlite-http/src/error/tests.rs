#![cfg(test)]

use std::error::Error as _;
use std::future::pending;
use std::io;
use std::time::Duration;

use betterlite_error::envelope::WireField;
use rstest::rstest;
use tokio::time::error::Elapsed;
use tokio::time::timeout;

use super::{FailureMapping, HttpError, ProviderFailure, StreamReadError};
use crate::proxy::transport_error::TransportError;

fn provider(status: Option<u16>) -> StreamReadError {
    let failure = ProviderFailure {
        code: None,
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
#[case::local(StreamReadError::Local(io::Error::other("stream ended")), None)]
#[case::unsupported(StreamReadError::Unsupported("chat"), None)]
fn stream_read_error_status_is_the_provider_status(
    #[case] error: StreamReadError,
    #[case] expected: Option<u16>,
) {
    assert_eq!(error.status(), expected);
}

#[tokio::test]
async fn read_sources_stay_typed() {
    let elapsed = timeout(Duration::ZERO, pending::<()>()).await.unwrap_err();
    let late = StreamReadError::Timeout(elapsed);
    assert_eq!(late.status(), None);
    assert!(late.source().unwrap().is::<Elapsed>());
    let read = StreamReadError::from(HttpError::TooLarge { limit: 47 });
    let source = read.source().unwrap().downcast_ref::<HttpError>();
    assert!(matches!(source, Some(HttpError::TooLarge { limit: 47 })));
    let connection = StreamReadError::from(TransportError::BodyTooLarge { limit: 87 });
    let cause = connection
        .source()
        .unwrap()
        .downcast_ref::<TransportError>();
    assert!(matches!(
        cause,
        Some(TransportError::BodyTooLarge { limit: 87 })
    ));
}

#[test]
fn provider_debug_hides_text() {
    let failure = ProviderFailure {
        code: Some("private code".to_owned()),
        status: Some(429),
        error_type: WireField::Text("private type".to_owned()),
        param: WireField::Text("private param".to_owned()),
        message: "private message".to_owned(),
        mapping: FailureMapping::Raw,
    };
    let read = StreamReadError::Provider(Box::new(failure));
    let debug = format!("{read:?}");
    assert!(debug.contains("429"));
    assert!(debug.contains("Raw"));
    assert!(!debug.contains("private"));
    assert!(!read.to_string().contains("private"));
}
