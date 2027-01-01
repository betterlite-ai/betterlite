#![cfg(test)]

use super::stream::{Reader, caught, duration_error, refused};
use super::{Output, StreamBudget, TextAnswer, call};
use crate::moderation::convert::NativeTextErrorPayload;
use crate::moderation::error::{CallFacts, NativeTextError};
use crate::moderation::session::TextSession;
use crate::moderation::{native::stream_error, register};
use betterlite_http::proxy::limits::body_text::body_text;
use betterlite_models::decisions::Json;
use betterlite_openai::text_completion_transport::error::{
    ErrorSource, ErrorStatus, TextCompletionError, TextCompletionFailure,
};
use betterlite_openai::text_completion_transport::logging::SecretHeaders;
use betterlite_openai::text_completion_transport::sdk::{self, SdkError, StatusError};
use betterlite_streaming::provider_chunk_decode::error::ProviderChunkError;
use betterlite_streaming::stream_chunk_shaping::StreamShapeError;
use betterlite_streaming::stream_chunk_shaping::records::StreamChunk;
use http::header::{CONTENT_TYPE, RETRY_AFTER, SET_COOKIE, WWW_AUTHENTICATE};
use http::{HeaderMap, HeaderValue};
use pyo3::prelude::*;
use pyo3::types::PyList;
use pyo3_async_runtimes::tokio::{into_future, run};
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

fn assert_failure(payload: &NativeTextErrorPayload, kind: &str, status: u16) {
    assert_eq!(payload.kind, kind);
    assert_eq!(payload.status_code, Some(status));
    assert_eq!(payload.model.as_deref(), Some(NAMED.model));
    assert_eq!(payload.llm_provider.as_deref(), Some(NAMED.provider));
}

#[rstest]
#[case::missing(
    sdk_error(ErrorStatus::Missing, "upstream returned 429"),
    "RateLimitError",
    429,
    None
)]
#[case::explicit(
    sdk_error(ErrorStatus::Code(500), "upstream returned 429"),
    "InternalServerError",
    500,
    Some(500)
)]
#[case::plain(
    sdk_error(ErrorStatus::Missing, "stream failed"),
    "InternalServerError",
    500,
    None
)]
#[case::repeated_status(repeated("429"), "InternalServerError", 500, Some(500))]
#[case::repeated_phrase(repeated("rate limit reached"), "RateLimitError", 429, Some(500))]
fn iteration_status(
    #[case] error: TextCompletionError,
    #[case] kind: &str,
    #[case] code: u16,
    #[case] original: Option<u16>,
) {
    let redactor = TextSession::build(r#"{"environment":{}}"#)
        .unwrap()
        .redactor;
    let failure = caught(&error, true, &NAMED, &redactor);
    assert_failure(&failure, kind, code);
    assert_eq!(failure.provider_status, original);
}

fn stream_status(status: u16, headers: HeaderMap, bytes: &[u8]) -> StatusError {
    let mut details = StatusError::pending(status, headers, bytes);
    let session = TextSession::build(r#"{"environment":{}}"#).unwrap();
    let _body = details.response(&session.redactor);
    details
}

fn status_error(status: u16, message: &str) -> TextCompletionFailure {
    let retry = (RETRY_AFTER, HeaderValue::from_static("7"));
    let body = format!(
        r#"{{"error":{{"message":"{message}","type":"vendor","param":"prompt","code":"invalid_value","metadata":{{"attempt":2}}}}}}"#
    );
    let details = StatusError::pending(status, once(retry).collect(), body.as_bytes());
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
#[case::context(
    status_error(400, "This model's maximum context length is 4096 tokens"),
    "ContextWindowExceededError",
    400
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
    assert_failure(&refused(failure, &NAMED, &redactor).1, kind, code);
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
#[case::context(
    status_error(400, "This model's maximum context length is 4096 tokens"),
    Body::Absent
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
    let original = if let TextCompletionFailure::Raw(SdkError::Status(details)) = &failure {
        Some(details.message.strip_prefix('\0').unwrap().to_owned())
    } else {
        None
    };
    let (_mapped, payload) = refused(failure, &NAMED, &redactor);
    let sdk = payload.sdk_body.map(Json::Object);
    assert_eq!(sdk.is_some(), body == Body::Sdk);
    assert_eq!(payload.body.is_some(), body == Body::Constructor);
    if let Some(content) = original {
        if body != Body::Absent {
            let raw: BTreeMap<String, Json> = serde_json::from_str(&content).unwrap();
            assert_eq!(sdk.or(payload.body).as_ref(), raw.get("error"));
        }
        let visible = payload.kind != "InternalServerError" && payload.kind != "APIError";
        assert_eq!(
            payload.response_content,
            visible.then(|| content.into_bytes())
        );
    }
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
    let TextAnswer::Pending(pending) = answer.unwrap() else {
        panic!("the stream returned another answer");
    };
    let (deployment, request) = *pending;
    let mut reader = Reader::new(&session, &deployment, request).unwrap();
    let mut chunks = Vec::new();
    let failure = loop {
        match reader.next_text().await {
            Ok(Some(chunk)) => chunks.push(chunk),
            Ok(None) => panic!("missing timeout"),
            Err(error) => break error,
        }
    };
    assert!(matches!(reader.next_text().await, Ok(None)));
    assert_eq!(chunks.is_empty(), head == BAD_HEAD);
    assert!(chunks.len() < 40);
    assert_eq!(failure.kind, "Timeout");
    assert_eq!(failure.status_code, Some(408));
    assert!(failure.message.contains(message), "{}", failure.message);
}

fn native_session(py: Python<'_>) -> PyResult<Bound<'_, PyAny>> {
    let module = PyModule::new(py, "native")?;
    register(&module)?;
    let _stream = module.getattr("NativeTextStream")?;
    module
        .getattr("NativeTextSession")?
        .call1((r#"{"environment":{}}"#,))
}

fn keyword_wire(asynchronous: bool) -> String {
    format!(
        r#"{{"arguments":{{"model":"openai/gpt-3.5-turbo-instruct","prompt":"cat","api_base":"http://127.0.0.1:1/v1","stream":true,"acompletion":{asynchronous},"max_completion_tokens":2,"allowed_openai_params":["max_completion_tokens"]}},"settings":{{"openai_key":"sk-test"}}}}"#
    )
}

#[test]
fn native_text_sync() {
    Python::initialize();
    Python::attach(|py| {
        let session = native_session(py).unwrap();
        let args = (keyword_wire(false), PyList::empty(py));
        let stream = session.call_method1("text_completion", args).unwrap();
        let model = stream
            .getattr("model")
            .unwrap()
            .extract::<String>()
            .unwrap();
        assert_eq!(model, "text-completion-openai/gpt-3.5-turbo-instruct");
        let error = stream.call_method0("next_chunk").unwrap_err();
        assert_native_error(py, &error, "InternalServerError");
        assert!(stream.call_method0("next_chunk").unwrap().is_none());
    });
}

async fn async_stream(text: &str) -> PyResult<Py<PyAny>> {
    let pending = Python::attach(|py| {
        let session = native_session(py)?;
        into_future(session.call_method1("atext_completion", (text, PyList::empty(py)))?)
    })?;
    pending.await
}

async fn stream_method(stream: &Py<PyAny>, method: &str) -> PyResult<Py<PyAny>> {
    let call = Python::attach(|py| into_future(stream.bind(py).call_method0(method)?))?;
    call.await
}

#[test]
fn native_text_async() {
    Python::initialize();
    let operation = async {
        let wire = keyword_wire(true);
        let unread = async_stream(&wire).await?;
        drop(stream_method(&unread, "aclose").await?);
        let closed = stream_method(&unread, "anext_chunk").await?;
        assert!(Python::attach(|py| closed.is_none(py)));
        let stream = async_stream(&wire).await?;
        let error = stream_method(&stream, "anext_chunk").await.unwrap_err();
        Python::attach(|py| assert_native_error(py, &error, "APIConnectionError"));
        let end = stream_method(&stream, "anext_chunk").await?;
        assert!(Python::attach(|py| end.is_none(py)));
        Ok(())
    };
    Python::attach(|py| run(py, operation)).unwrap();
}

async fn next_content(stream: &Py<PyAny>) -> PyResult<Option<String>> {
    let item = stream_method(stream, "anext_chunk").await?;
    let text = Python::attach(|py| item.extract::<String>(py))?;
    let chunk: StreamChunk = serde_json::from_str(&text).unwrap();
    Ok(chunk.choices.into_iter().next().unwrap().delta.content)
}

#[test]
fn native_text_order() {
    Python::initialize();
    let operation = async {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut server = JoinSet::new();
        server.spawn(ticking(listener, OK_HEAD, true));
        let wire = format!(
            r#"{{"arguments":{{"model":"openai/gpt-3.5-turbo-instruct","prompt":"cat","api_base":"http://{address}/v1","stream":true,"acompletion":true}},"settings":{{"openai_key":"sk-test"}}}}"#
        );
        let stream = async_stream(&wire).await?;
        assert_eq!(next_content(&stream).await?.as_deref(), Some("t0"));
        assert_eq!(next_content(&stream).await?.as_deref(), Some("t1"));
        drop(stream_method(&stream, "aclose").await?);
        let closed = stream_method(&stream, "anext_chunk").await?;
        assert!(Python::attach(|py| closed.is_none(py)));
        Ok(())
    };
    Python::attach(|py| run(py, operation)).unwrap();
}

#[test]
fn duration_boundary() {
    assert_eq!(duration_error(None, 2.0), None);
    let limit = Some(1.0_f64);
    assert_eq!(duration_error(limit, 0.9), None);
    assert_eq!(duration_error(limit, 1.0), None);
    let message = duration_error(limit, 1.1).unwrap();
    assert_eq!(
        message,
        "Stream exceeded max streaming duration of 1.0s (elapsed 1.1s)"
    );
}

#[test]
fn finish_usage() {
    let mut output = Output::default();
    let text: StreamChunk = serde_json::from_str(r#"{"choices":[{"index":1}]}"#).unwrap();
    let stop: StreamChunk =
        serde_json::from_str(r#"{"choices":[{"finish_reason":"stop"}]}"#).unwrap();
    let usage: StreamChunk = serde_json::from_str(
        r#"{"usage":{"prompt_tokens":3,"completion_tokens":9,"total_tokens":12}}"#,
    )
    .unwrap();
    assert_eq!(
        output.push(stop.clone(), false, &NAMED).unwrap(),
        Some(stop.clone())
    );
    assert_eq!(
        output.push(text.clone(), true, &NAMED).unwrap(),
        Some(text.clone())
    );
    assert_eq!(output.push(stop.clone(), true, &NAMED).unwrap(), None);
    assert_eq!(output.push(text.clone(), true, &NAMED).unwrap(), Some(stop));
    assert_eq!(output.push(usage.clone(), true, &NAMED).unwrap(), None);
    let mut expected = text;
    expected.usage = usage.usage;
    assert_eq!(output.finish, Some(expected));
}

#[test]
fn output_limits() {
    let chunk = StreamChunk::default();
    let size = serde_json::to_vec(&chunk).unwrap().len();
    let mut output = Output::default();
    output.budget.bytes = size;
    assert_eq!(output.push(chunk.clone(), false, &NAMED).unwrap(), None);
    assert_eq!(output.budget.bytes, 0);
    let failure = output.push(chunk, false, &NAMED).unwrap_err();
    let error = Box::<NativeTextErrorPayload>::from(failure);
    assert_eq!(error.status_code, Some(500));
    assert!(error.message.contains("4096 chunks or 16 MiB"));
    let mut budget = StreamBudget::default();
    assert_eq!(budget.chunks, 4096);
    budget.chunks = 1;
    budget.charge(0).unwrap();
    budget.charge(0).unwrap_err();
    let mut bytes = StreamBudget::default();
    bytes.charge(0x0100_0000).unwrap();
    bytes.charge(1).unwrap_err();
}

#[test]
fn stream_diagnostic() {
    let response = stream_status(429, HeaderMap::new(), br#"{"message":"slow"}"#);
    assert_eq!(response.message, r#"Error code: 429 - {"message":"slow"}"#);
    let retry = (RETRY_AFTER, HeaderValue::from_static("7"));
    let upstream = stream_status(408, once(retry).collect(), b"slow upstream");
    assert_eq!(upstream.message, "Error code: 408");
}

#[rstest]
#[case::redirect(302, "redirect")]
#[case::last_redirect(399, "redirect")]
#[case::deadline(408, "Request timed out.")]
fn sdk_diagnostic(#[case] status: u16, #[case] message: &str) {
    let error = sdk::status_error(status, HeaderMap::new(), message.as_bytes());
    assert_eq!(error.to_string(), format!("Error code: {status}"));
    let SdkError::Status(mut details) = error else {
        panic!("expected an SDK status error")
    };
    let session = TextSession::build(r#"{"environment":{}}"#).unwrap();
    let _body = details.response(&session.redactor);
    assert_eq!(details.message, format!("Error code: {status}"));
}

fn assert_native_error(py: Python<'_>, error: &PyErr, kind: &str) {
    assert!(error.is_instance_of::<NativeTextError>(py));
    let value = error.value(py);
    let payload: String = value.getattr("payload").unwrap().extract().unwrap();
    let fields: BTreeMap<String, Json> = serde_json::from_str(&payload).unwrap();
    assert_eq!(fields["type"], Json::Text(kind.to_owned()));
    assert_eq!(fields["message"], Json::Text(value.to_string()));
}

#[rstest]
#[case::sync(false)]
#[case::asynchronous(true)]
fn iteration_status_traceback(#[case] asynchronous: bool) {
    Python::initialize();
    let session = TextSession::build(r#"{"environment":{}}"#).unwrap();
    let cookie = HeaderValue::from_static("session=fixture-only");
    let headers = once((SET_COOKIE, cookie)).collect();
    let body = br#"{"error":{"session_token":"fixture-only"}}"#;
    let failure = if asynchronous {
        let details = StatusError::pending(401, headers, body);
        TextCompletionFailure::Raw(SdkError::Status(Box::new(details)))
    } else {
        let error = sdk::status_error(401, headers, body);
        TextCompletionFailure::Wrapped(TextCompletionError {
            status: ErrorStatus::Code(401),
            message: error.to_string(),
            headers: None,
            source: Box::new(ErrorSource::Sdk(Box::new(error))),
        })
    };
    let payload = refused(failure, &NAMED, &session.redactor).1;
    assert_safe_cause(*payload, "AuthenticationError");
}

fn assert_safe_cause(payload: NativeTextErrorPayload, kind: &str) {
    let cause = stream_error(payload).unwrap();
    Python::attach(|py| {
        assert_native_error(py, &cause, kind);
        let trace: Vec<String> = py
            .import("traceback")
            .unwrap()
            .call_method1("format_exception", (cause.value(py),))
            .unwrap()
            .extract()
            .unwrap();
        assert!(!trace.concat().contains("fixture-only"));
    });
}

#[rstest]
#[case::latin1("text/plain; charset=iso-8859-1", b"\"price: \xa3\"", "price: \u{a3}")]
#[case::invalid_utf8("text/plain", b"\"price: \xff\"", "price: \u{fffd}")]
#[case::utf8("text/plain", "\"price: \u{a3}\"".as_bytes(), "price: \u{a3}")]
fn iteration_status_content(#[case] mime: &str, #[case] bytes: &[u8], #[case] expected: &str) {
    let session = TextSession::build(r#"{"environment":{}}"#).unwrap();
    let headers = once((CONTENT_TYPE, HeaderValue::from_str(mime).unwrap())).collect();
    let details = StatusError::pending(429, headers, bytes);
    let failure = TextCompletionFailure::Raw(SdkError::Status(Box::new(details)));
    let payload = refused(failure, &NAMED, &session.redactor).1;
    assert_failure(&payload, "RateLimitError", 429);
    assert!(payload.message.contains(expected));
    assert_eq!(payload.body, Some(Json::Text(expected.to_owned())));
    assert_eq!(payload.response_content.as_deref(), Some(bytes));
}

fn provider_body(fields: &str) -> Vec<u8> {
    let json =
        format!(r#"{{ "error": {{"type":"vendor","param":"prompt","code":"busy",{fields}}} }}"#);
    json.chars()
        .map(|symbol| u8::try_from(symbol).unwrap())
        .collect()
}

fn wide_body() -> String {
    let json = provider_body(r#""message":"retry Bearer fixture-only""#);
    let text = String::from_utf8(json).unwrap();
    format!("\u{feff}{text}")
}

#[rstest]
#[case::latin1(
    "application/json; charset=iso-8859-1",
    &provider_body("\"message\":\"\u{a3} Bearer fixture-only\""),
    Some("\"message\":\"\u{a3} REDACTED\"")
)]
#[case::session(
    "application/json",
    &provider_body(r#""session_token":"fixture-only""#),
    Some(r#""session_token":"REDACTED""#)
)]
#[case::large(
    "application/json",
    &provider_body(&format!(r#""message":"{}""#, "x".repeat(600_000))),
    Some(r#""message":"xxxx"#)
)]
#[case::too_deep(
    "application/json",
    &provider_body(&format!(r#""session_token":"fixture-only","metadata":{}0{}"#,
        "[".repeat(130), "]".repeat(130))),
    None
)]
#[case::api_key(
    "application/json",
    &provider_body(r#""apiKey":"fixture-only""#),
    Some(r#""apiKey":"REDACTED""#)
)]
#[case::structured_string(
    "application/json",
    &provider_body(r#""database_url":"fixture-only""#),
    Some(r#""database_url":"REDACTED""#)
)]
#[case::whole_field(
    "application/json",
    &provider_body(r#""API-KEY":[{"value":"fixture-only"}]"#),
    Some(r#""API-KEY":"REDACTED""#)
)]
#[case::normalized(
    "application/json",
    &provider_body(r#""sessionToken":{"value":"fixture-only"}"#),
    Some(r#""sessionToken":"REDACTED""#)
)]
#[case::utf16(
    "application/json; charset=utf-16",
    &wide_body().encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<_>>(),
    Some(r#""message":"retry REDACTED""#)
)]
#[case::utf32(
    "application/json; charset=utf-32",
    &wide_body().chars().map(u32::from).flat_map(u32::to_le_bytes).collect::<Vec<_>>(),
    Some(r#""message":"retry REDACTED""#)
)]
#[case::plain("text/plain", b"Authorization: Bearer fixture-only", None)]
fn iteration_status_body(#[case] mime: &str, #[case] bytes: &[u8], #[case] expected: Option<&str>) {
    Python::initialize();
    let session = TextSession::build(r#"{"environment":{}}"#).unwrap();
    let headers: HeaderMap = once((CONTENT_TYPE, HeaderValue::from_str(mime).unwrap())).collect();
    let pending = StatusError::pending(429, headers.clone(), bytes);
    let error = SdkError::Status(Box::new(pending));
    assert!(!format!("{error:?}").contains("fixture-only"));
    assert!(!error.to_string().contains("fixture-only"));
    let failure = TextCompletionFailure::Raw(error);
    let payload = refused(failure, &NAMED, &session.redactor).1;
    assert_failure(&payload, "RateLimitError", 429);
    assert!(!payload.message.contains("fixture-only"));
    assert!(payload.message.contains("Error code: 429"));
    let details = stream_status(429, headers, bytes);
    assert!(!format!("{details:?}").contains("fixture-only"));
    assert!(!details.message.contains("fixture-only"));
    let content = payload.response_content.as_deref().unwrap();
    let text = body_text(&details.headers, content).unwrap();
    assert!(!text.contains("fixture-only"));
    if let Some(safe) = expected {
        assert!(details.message.contains(safe));
        if safe.contains("REDACTED") {
            assert!(payload.message.contains("REDACTED"));
        }
        assert!(text.contains(safe));
        assert_provider_body(&details, &payload, &text, bytes, mime);
    } else {
        assert_eq!(details.message, "Error code: 429");
        assert_eq!(
            (details.error_type, details.param, details.code),
            (None, None, None)
        );
        assert!(content.is_empty());
        assert_eq!(payload.body, Some(Json::Null));
    }
    assert_safe_cause(*payload, "RateLimitError");
}

fn assert_provider_body(
    details: &StatusError,
    payload: &NativeTextErrorPayload,
    text: &str,
    bytes: &[u8],
    mime: &str,
) {
    let raw: BTreeMap<String, Json> = serde_json::from_str(text).unwrap();
    assert_eq!(raw.get("error"), payload.body.as_ref());
    let expected = if bytes.starts_with(&[0xff, 0xfe]) {
        assert_eq!(payload.response_content.as_deref(), Some(text.as_bytes()));
        "application/json; charset=utf-8"
    } else {
        mime
    };
    assert_eq!(details.headers[CONTENT_TYPE], expected);
    assert_eq!(
        payload.response_headers.as_ref().unwrap()["content-type"],
        expected
    );
    if !text.contains("REDACTED") {
        assert_eq!(payload.response_content.as_deref(), Some(bytes));
    }
    assert_eq!(details.error_type.as_deref(), Some("vendor"));
    assert_eq!(details.param.as_deref(), Some("prompt"));
    assert_eq!(details.code.as_deref(), Some("busy"));
    let Some(Json::Object(fields)) = &payload.body else {
        panic!("expected a structured provider body");
    };
    assert_eq!(fields["code"], Json::Text("busy".to_owned()));
    assert_eq!(fields["param"], Json::Text("prompt".to_owned()));
}

#[rstest]
#[case::server(500)]
#[case::rate_limit(429)]
fn iteration_status_redaction(#[case] status: u16) {
    let session = TextSession::build(r#"{"environment":{}}"#).unwrap();
    let body = br#"{"error":{"access_token":"fixture-only","code":"busy","param":"prompt","metadata":{"attempt":2}}}"#;
    let details = StatusError::pending(status, HeaderMap::new(), body);
    let failure = TextCompletionFailure::Raw(SdkError::Status(Box::new(details)));
    let payload = refused(failure, &NAMED, &session.redactor).1;
    let expected =
        r#"{"access_token":"REDACTED","code":"busy","param":"prompt","metadata":{"attempt":2}}"#;
    assert_eq!(payload.body, Some(serde_json::from_str(expected).unwrap()));
    assert!(!payload.message.contains("fixture-only"));
    if let Some(content) = payload.response_content {
        let response: BTreeMap<String, Json> = serde_json::from_slice(&content).unwrap();
        assert_eq!(response.get("error"), payload.body.as_ref());
    }
}
