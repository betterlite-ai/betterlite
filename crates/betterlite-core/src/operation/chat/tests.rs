#![cfg(test)]

use std::error::Error as _;
use std::fs;
use std::future::pending;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use betterlite_error::envelope::WireField;
use betterlite_http::error::{FailureMapping, HttpError, ProviderFailure, StreamReadError};
use betterlite_http::proxy::UpstreamResponse;
use betterlite_openai::chat::execution::ChatError;
use betterlite_openai::stream::SseError;
use betterlite_openai::text_completion_transport::error::{
    ErrorSource, ErrorStatus, TextCompletionError,
};
use betterlite_openai::text_completion_transport::sdk::{SdkError, StatusError};
use betterlite_openai::text_completion_transport::stream::{PumpError, text_completion_error};
use http::{HeaderMap, HeaderValue, header::CONTENT_TYPE};
use rstest::rstest;
use tokio::time::error::Elapsed;
use tokio::time::timeout;

use super::text_failure;
use crate::api::chat_mcp_loop::error::ChatMcpError;
use crate::api::responses_mcp_execute::error::ExecuteError;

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
        code: None,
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
fn text_failure_keeps_the_sdk_body() {
    let details = StatusError {
        status: Some(429),
        message: "refused".to_owned(),
        headers: HeaderMap::new(),
        error_type: Some("requests".to_owned()),
        param: Some("model".to_owned()),
        code: Some("rate_limit_exceeded".to_owned()),
    };
    let sdk = SdkError::Status(Box::new(details));
    let failure = text_completion_error(PumpError::Sdk(Box::new(sdk)));
    let StreamReadError::Provider(cause) = text_failure(failure) else {
        panic!("expected provider status error");
    };
    assert_eq!(cause.status, Some(429));
    assert_eq!(cause.message, "refused");
    assert_eq!(cause.error_type, WireField::Text("requests".to_owned()));
    assert_eq!(cause.param, WireField::Text("model".to_owned()));
    assert_eq!(cause.code.as_deref(), Some("rate_limit_exceeded"));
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
    assert!(matches!(late, StreamReadError::Timeout(_)), "{late:?}");
    assert!(late.source().unwrap().is::<Elapsed>());
    let oversized = text_failure(read_error(SseError::TooLarge));
    assert!(
        matches!(&oversized, StreamReadError::Provider(got) if got.status.is_none()),
        "{oversized:?}"
    );
}

#[rstest]
#[case::completion(ChatMcpError::Timeout)]
#[case::execution(|source| ChatMcpError::Execute(ExecuteError::Timeout { source }))]
#[tokio::test]
async fn mcp_timeout_source(#[case] failure: fn(Elapsed) -> ChatMcpError) {
    let elapsed = timeout(Duration::ZERO, pending::<()>()).await.unwrap_err();
    let read = StreamReadError::from(failure(elapsed));
    assert!(matches!(read, StreamReadError::Timeout(_)));
    assert!(read.source().unwrap().is::<Elapsed>());
    assert_eq!(read.status(), None);
}

fn refused(headers: HeaderMap, body: Vec<u8>) -> StreamReadError {
    let response = UpstreamResponse {
        status: 400,
        headers,
        body,
    };
    StreamReadError::from(ChatMcpError::Completion(ChatError::Provider {
        response: Box::new(response),
    }))
}

#[rstest]
fn replays_the_mcp_refusal_corpus(#[files("fuzz/corpus/mcp_refusal/*")] path: PathBuf) {
    let read = refused(HeaderMap::new(), fs::read(path).unwrap());
    assert_eq!(read.status(), Some(400));
}

#[rstest]
#[case::plain(b"private refusal", "private refusal")]
#[case::nested(
    br#"{"error":"private\u0020refusal","message":"ignored"}"#,
    "private refusal"
)]
#[case::quoted(br#""private\u0020refusal""#, "private refusal")]
#[case::object(br#"{"message":"private refusal","code":429}"#, "private refusal")]
#[case::empty(br#"{"error":{}}"#, "")]
#[case::invalid_utf8(b"private\xff", "private\u{fffd}")]
fn mcp_refusal_messages(#[case] body: &[u8], #[case] expected: &str) {
    let read = refused(HeaderMap::new(), body.to_vec());
    assert!(!format!("{read:?} {read}").contains("private"));
    let StreamReadError::Provider(cause) = read else {
        panic!("expected provider refusal");
    };
    assert_eq!(cause.message, expected);
    assert_eq!(cause.status, Some(400));
    assert_eq!(cause.error_type, WireField::Null);
    assert_eq!(cause.param, WireField::Null);
}

#[test]
fn refusal_respects_charset() {
    let content_type = HeaderValue::from_static("text/plain; charset=iso-8859-1");
    let headers = HeaderMap::from_iter([(CONTENT_TYPE, content_type)]);
    let read = refused(
        headers,
        b"priv\xe9: No healthy deployment available".to_vec(),
    );
    let StreamReadError::Provider(detail) = read else {
        panic!("expected provider refusal");
    };
    assert_eq!(
        detail.message,
        "priv\u{e9}: No healthy deployment available"
    );
}

#[rstest]
#[case::nested(
    b"{\"error\":{\"message\":\"priv\xe9\",\"type\":\"invalid_request_error\",\"param\":\"messages\",\"code\":429}}",
    "priv\u{e9}",
    "invalid_request_error",
    "messages"
)]
#[case::flat(
    b"{\"message\":\"priv\xe9\",\"type\":\"refus\xe9\",\"param\":\"entr\xe9e\"}",
    "priv\u{e9}",
    "refus\u{e9}",
    "entr\u{e9}e"
)]
#[case::valid_utf8_bytes(
    b"{\"error\":{\"message\":\"\xc3\xa9\",\"type\":\"requests\",\"param\":\"model\"}}",
    "\u{c3}\u{a9}",
    "requests",
    "model"
)]
fn structured_refusal_charset(
    #[case] body: &[u8],
    #[case] message: &str,
    #[case] kind: &str,
    #[case] param: &str,
) {
    let mime = HeaderValue::from_static("application/json; charset=iso-8859-1");
    let headers = HeaderMap::from_iter([(CONTENT_TYPE, mime)]);
    let read = refused(headers, body.to_vec());
    let StreamReadError::Provider(detail) = read else {
        panic!("expected a structured refusal");
    };
    assert_eq!(detail.message, message);
    assert_eq!(detail.status, Some(400));
    assert_eq!(detail.error_type, WireField::Text(kind.to_owned()));
    assert_eq!(detail.param, WireField::Text(param.to_owned()));
}

#[test]
fn local_follow_up_failures_keep_their_cause() {
    let source = serde_json::Error::io(io::Error::other("could not write request"));
    let encoding = ChatMcpError::Completion(ChatError::Encode { source });
    assert!(
        matches!(StreamReadError::from(encoding), StreamReadError::Encode(cause) if cause.is_io())
    );
    let logging = ChatMcpError::Execute(ExecuteError::Logging);
    let read = StreamReadError::from(logging);
    let StreamReadError::Local(local) = read else {
        panic!("expected a local failure");
    };
    assert!(matches!(
        local.get_ref().unwrap().downcast_ref::<ChatMcpError>(),
        Some(ChatMcpError::Execute(ExecuteError::Logging))
    ));
}

#[rstest]
#[case::decode(
    ChatMcpError::Completion(ChatError::Decode {
        source: serde_json::from_slice::<bool>(b"").unwrap_err(),
    }),
    |error: &ChatMcpError| matches!(error, ChatMcpError::Completion(ChatError::Decode { source }) if source.is_eof())
)]
#[case::tool_transport(
    ChatMcpError::Execute(ExecuteError::Transport {
        source: io::Error::from(io::ErrorKind::BrokenPipe),
    }),
    |error: &ChatMcpError| matches!(error, ChatMcpError::Execute(ExecuteError::Transport { source }) if source.kind() == io::ErrorKind::BrokenPipe)
)]
#[case::tool_http(
    ChatMcpError::Execute(ExecuteError::Http { status: 429 }),
    |error: &ChatMcpError| matches!(error, ChatMcpError::Execute(ExecuteError::Http { status: 429 }))
)]
fn local_mcp_source(#[case] failure: ChatMcpError, #[case] retained: fn(&ChatMcpError) -> bool) {
    let read = StreamReadError::from(failure);
    assert_eq!(read.status(), None);
    let StreamReadError::Local(local) = read else {
        panic!("expected a local MCP failure");
    };
    let original = local
        .get_ref()
        .unwrap()
        .downcast_ref::<ChatMcpError>()
        .unwrap();
    assert!(retained(original), "{original:?}");
}
