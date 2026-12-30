#![cfg(test)]

use super::stream::{caught, refused};
use super::{TextAnswer, call};
use crate::moderation::convert::NativeTextErrorPayload;
use crate::moderation::error::{CallFacts, CallFailure};
use crate::moderation::session::TextSession;
use betterlite_error::openai::OpenaiSdkBody;
use betterlite_openai::text_completion_transport::error::{
    ErrorSource, ErrorStatus, TextCompletionError, TextCompletionFailure,
};
use betterlite_openai::text_completion_transport::logging::SecretHeaders;
use betterlite_openai::text_completion_transport::sdk::{self, SdkError, StatusError};
use betterlite_streaming::provider_chunk_decode::error::ProviderChunkError;
use betterlite_streaming::stream_chunk_shaping::StreamShapeError;
use http::header::{RETRY_AFTER, WWW_AUTHENTICATE};
use http::{HeaderMap, HeaderValue};
use rstest::rstest;
use std::collections::BTreeMap;
use std::iter::once;
use std::time::Duration;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio::time::sleep;

const NAMED: CallFacts<'static> = CallFacts {
    model: "together_ai/model",
    provider: "openai",
};
const OK_HEAD: &str =
    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
// a body that never completes inside the deadline keeps the opening read waiting
const BAD_HEAD: &str =
    "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\ncontent-length: 65536\r\n\r\n";
const KEYWORD: &str =
    "Completions.create() got an unexpected keyword argument 'max_completion_tokens'";

fn sdk_error(status: ErrorStatus, message: &str) -> TextCompletionError {
    let source = SdkError::Other {
        message: message.to_owned(),
    };
    TextCompletionError {
        status,
        message: message.to_owned(),
        headers: None,
        source: Box::new(ErrorSource::Sdk(Box::new(source))),
    }
}

fn repeated(content: &str) -> TextCompletionError {
    let source = StreamShapeError::Repetition {
        last_content: content.to_owned(),
        model: String::new(),
        provider: String::new(),
    };
    TextCompletionError {
        status: ErrorStatus::Missing,
        message: source.to_string(),
        headers: None,
        source: Box::new(ErrorSource::Chunk(ProviderChunkError::Shape { source })),
    }
}

fn assert_failure(failure: &CallFailure, kind: &str, status: u16) {
    let payload = NativeTextErrorPayload::from_class(&failure.0);
    assert_eq!(payload.kind, kind);
    assert_eq!(payload.status_code, Some(status));
    assert_eq!(payload.model.as_deref(), Some(NAMED.model));
    assert_eq!(payload.llm_provider.as_deref(), Some(NAMED.provider));
}

#[rstest]
#[case::missing(
    sdk_error(ErrorStatus::Missing, "upstream returned 429"),
    "RateLimitError",
    429
)]
#[case::explicit(
    sdk_error(ErrorStatus::Code(500), "upstream returned 429"),
    "InternalServerError",
    500
)]
#[case::plain(
    sdk_error(ErrorStatus::Missing, "stream failed"),
    "InternalServerError",
    500
)]
#[case::repeated_status(repeated("429"), "InternalServerError", 500)]
#[case::repeated_phrase(repeated("rate limit reached"), "RateLimitError", 429)]
fn iteration_status(#[case] error: TextCompletionError, #[case] kind: &str, #[case] code: u16) {
    let redactor = TextSession::build(r#"{"environment":{}}"#)
        .unwrap()
        .redactor;
    let failure = caught(&error, true, &NAMED, &redactor);
    assert_failure(&failure, kind, code);
}

fn status_error(status: u16, message: &str) -> TextCompletionFailure {
    let retry = (RETRY_AFTER, HeaderValue::from_static("7"));
    let details = StatusError {
        status: Some(status),
        message: message.to_owned(),
        headers: once(retry).collect(),
        error_type: Some("invalid_request_error".to_owned()),
        param: Some("prompt".to_owned()),
        code: Some("invalid_value".to_owned()),
    };
    TextCompletionFailure::Raw(SdkError::Status(Box::new(details)))
}

fn wrapped_headers() -> TextCompletionFailure {
    let mut error = sdk_error(ErrorStatus::Code(429), "slow down");
    let fields = BTreeMap::from([("retry-after".to_owned(), "7".to_owned())]);
    error.headers = Some(SecretHeaders(fields));
    TextCompletionFailure::Wrapped(error)
}

fn challenges() -> TextCompletionFailure {
    let mut headers = HeaderMap::new();
    headers.append(RETRY_AFTER, HeaderValue::from_static("7"));
    headers.append(WWW_AUTHENTICATE, HeaderValue::from_static("Basic"));
    headers.append(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    let wrapped = SecretHeaders::from_response(&headers);
    let source = sdk::status_error(401, headers, b"authentication required");
    TextCompletionFailure::Wrapped(TextCompletionError {
        status: ErrorStatus::Code(401),
        message: source.to_string(),
        headers: Some(wrapped),
        source: Box::new(ErrorSource::Sdk(Box::new(source))),
    })
}

#[rstest]
#[case::wrapped(
    TextCompletionFailure::Wrapped(sdk_error(ErrorStatus::Missing, KEYWORD)),
    "InternalServerError",
    500
)]
#[case::raw(
    TextCompletionFailure::Raw(SdkError::Other { message: format!("Async{KEYWORD}") }),
    "APIConnectionError",
    500
)]
#[case::status(status_error(400, "invalid prompt"), "BadRequestError", 400)]
#[case::policy(
    status_error(400, "invalid_request_error: content_policy_violation"),
    "ContentPolicyViolationError",
    400
)]
#[case::rate_limit(status_error(429, "slow down"), "RateLimitError", 429)]
#[case::server(status_error(500, "server failed"), "InternalServerError", 500)]
#[case::conflict(status_error(409, "conflict"), "APIError", 409)]
fn open_failure(#[case] failure: TextCompletionFailure, #[case] kind: &str, #[case] code: u16) {
    let redactor = TextSession::build(r#"{"environment":{}}"#)
        .unwrap()
        .redactor;
    assert_failure(&refused(failure, &NAMED, &redactor).0, kind, code);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Body {
    Sdk,
    Constructor,
    Absent,
}

#[rstest]
#[case::bad_request(status_error(400, "invalid prompt"), Body::Sdk)]
#[case::policy(
    status_error(400, "invalid_request_error: content_policy_violation"),
    Body::Sdk
)]
#[case::authentication(status_error(401, "invalid prompt"), Body::Absent)]
#[case::rate_limit(status_error(429, "slow down"), Body::Constructor)]
#[case::server(status_error(500, "server failed"), Body::Constructor)]
#[case::conflict(status_error(409, "conflict"), Body::Absent)]
#[case::wrapped(wrapped_headers(), Body::Absent)]
#[case::challenges(challenges(), Body::Absent)]
fn open_payload(#[case] failure: TextCompletionFailure, #[case] body: Body) {
    let repeated = matches!(&failure, TextCompletionFailure::Wrapped(error)
        if error.status == ErrorStatus::Code(401));
    let redactor = TextSession::build(r#"{"environment":{}}"#)
        .unwrap()
        .redactor;
    let (_mapped, payload) = refused(failure, &NAMED, &redactor);
    let fields = OpenaiSdkBody {
        kind: Some("invalid_request_error".to_owned()),
        param: Some("prompt".to_owned()),
        code: Some("invalid_value".to_owned()),
    };
    assert_eq!(
        payload.sdk_body.as_ref(),
        (body == Body::Sdk).then_some(&fields)
    );
    assert_eq!(
        payload.body.as_ref(),
        (body == Body::Constructor).then_some(&fields)
    );
    let headers = payload.response_headers.unwrap();
    assert_eq!(headers.get("retry-after").map(String::as_str), Some("7"));
    if repeated {
        assert_eq!(headers.get("www-authenticate").unwrap(), "Basic, Bearer");
        let pairs = payload.provider_headers.unwrap();
        let values = pairs.iter().filter(|(name, _)| name == "www-authenticate");
        assert!(
            values
                .map(|(_, value)| value.as_str())
                .eq(["Basic", "Bearer"])
        );
    }
}

// One text event, then a frame every 50 ms for two seconds: comments alone never end a read.
async fn ticking(listener: TcpListener, head: &'static str, data: bool) {
    let (mut socket, _peer) = listener.accept().await.unwrap();
    let mut request = [0_u8; 8192];
    let _read = socket.read(&mut request).await.unwrap();
    socket.write_all(head.as_bytes()).await.unwrap();
    for tick in 0..40_u8 {
        let frame = if data || tick == 0 {
            format!(
                "data: {{\"id\":\"cmpl-1\",\"object\":\"text_completion\",\"created\":1,\"model\":\"gpt-3.5-turbo-instruct\",\"choices\":[{{\"text\":\"t{tick}\",\"index\":0,\"finish_reason\":null,\"logprobs\":null}}]}}\n\n"
            )
        } else {
            ": ping\n\n".to_owned()
        };
        if socket.write_all(frame.as_bytes()).await.is_err() {
            return;
        }
        sleep(Duration::from_millis(50)).await;
    }
}

#[rstest]
#[case::deadline(OK_HEAD, "", 0.5_f64, true, "Request timed out.")]
#[case::error_body(BAD_HEAD, "", 0.5_f64, true, "Request timed out.")]
#[case::sync_duration(OK_HEAD, "0.2", 30.0_f64, false, "max streaming duration of 0.2s")]
#[case::async_duration(OK_HEAD, "0.2", 30.0_f64, true, "max streaming duration of 0.2s")]
#[tokio::test]
async fn stream_time_limit(
    #[case] head: &'static str,
    #[case] longest: &str,
    #[case] seconds: f64,
    #[case] asynchronous: bool,
    #[case] message: &str,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut server = JoinSet::new();
    // the duration limit is checked before a read, so only data events reach it; the deadline case sends comments
    server.spawn(ticking(listener, head, !longest.is_empty()));
    let session = TextSession::build(&format!(
        r#"{{"environment":{{"LITELLM_MAX_STREAMING_DURATION_SECONDS":"{longest}"}}}}"#
    ))
    .unwrap();
    let wire = format!(
        r#"{{"arguments":{{"model":"openai/gpt-3.5-turbo-instruct","prompt":"cat","api_base":"http://{address}/v1","stream":true,"timeout":{seconds},"acompletion":{asynchronous}}},"settings":{{"openai_key":"sk-test"}}}}"#
    );
    let answer = call(&session, serde_json::from_str(&wire).unwrap()).await;
    let TextAnswer::Chunks { chunks, error, .. } = answer.unwrap() else {
        panic!("the stream returned another answer");
    };
    let failure = error.unwrap();
    assert_eq!(chunks.is_empty(), head == BAD_HEAD);
    assert!(chunks.len() < 40);
    assert_eq!(
        (failure.kind.as_str(), failure.status_code),
        ("Timeout", Some(408))
    );
    assert!(failure.message.contains(message), "{}", failure.message);
}
