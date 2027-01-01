use std::future::pending;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use crate::health_readiness::tests::support::capture_logs;
use crate::routes::chat::streaming::relay::streamed_result;
use crate::routes::completions::tests::state;
use crate::routes::completions::{CompletionCalls, completion_state};
use axum::body::to_bytes;
use axum::http::StatusCode;
use betterlite_core::message_utilities::response_streams::text_completion::TextCompletionStreamWrapper;
use betterlite_core::operation::chat::ChatResult;
use betterlite_core::operation::text_completion::{
    TextCompletionCall as _, TextCompletionCallInput,
};
use betterlite_core::operation::text_stream::{
    TextStreamAnswer, TextStreamFailure, TextStreamResult,
};
use betterlite_error::envelope::WireField;
use betterlite_http::error::{FailureMapping, HttpError, ProviderFailure, StreamReadError};
use betterlite_http::proxy::timed_out;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::Provider;
use betterlite_openai::stream::{SseError, SseParser};
use betterlite_openai::text_completion_execution::CompletionStreamAnswer;
use betterlite_openai::text_completion_request::CompletionRequest;
use betterlite_openai::text_completion_transport::sdk::SdkError;
use betterlite_openai::text_completion_transport::stream::{PumpError, text_completion_error};
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use futures_util::stream::{self, StreamExt as _, TryStreamExt as _};
use http::HeaderMap;
use rstest::rstest;
use tokio::io::AsyncWriteExt as _;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tracing::Level;

use super::{
    CHAT_REQUEST, TEXT_REQUEST, chat_setup, deployment, provider_answer, provider_reply,
    read_request, rendered, text_field,
};
use crate::routes::completions::streaming::chunks::{
    ChatChunks, ChunkUsage, Origin, ProviderOrigin, frames_answer,
};
use crate::routes::completions::streaming::frames::stream_error_envelope;
use crate::server::error::STREAM_FAILURE_MESSAGE;

const FIRST: &str = "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"up\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"good\"},\"finish_reason\":null}]}\n\n";
const LAST: &str = "data: {\"id\":\"c2\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"up\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"bye\"},\"finish_reason\":\"stop\"}]}\n\n";
const PRIVATE: &str = "sk-private-provider-text";
const REFUSED: &str = "data: {\"error\":{\"message\":\"upstream refused\",\"code\":429}}\n\n";
const NATIVE: &str = "text-completion-openai/gpt-3.5-turbo-instruct";
const NATIVE_SETUP: (&str, &str, bool) = (NATIVE, "", false);
const EXPLICIT_SETUP: (&str, &str, bool) =
    ("gpt-3.5-turbo-instruct", "text-completion-openai", false);
const INCEPTION_SETUP: (&str, &str, bool) = ("text-completion-inception/mercury-coder", "", false);
const THROTTLED: &str = r#""type":"throttling_error","param":null,"code":"429""#;
const RATE_MODEL: &str = r#""type":"throttling_error","param":"model","code":"429""#;
const BAD_PROMPT: &str = r#""type":"invalid_request_error","param":"prompt","code":"400""#;
const NUMERIC: &str = "data: {\"error\":{\"message\":\"refused\",\"type\":\"invalid_request_error\",\"param\":\"prompt\",\"code\":400}}\n\n";
const DECIMAL: &str =
    "data: {\"error\":{\"message\":\"refused\",\"param\":\"model\",\"code\":\"429\"}}\n\n";
const MESSAGE_ONLY: &str = "data: {\"error\":{\"message\":\"Rate limit reached\"}}\n\n";
const BARE_429: &str = "data: {\"error\":{\"message\":\"429\"}}\n\n";
const NATIVE_FIRST: &str = "data: {\"id\":\"cmpl-1\",\"object\":\"text_completion\",\"created\":1700000000,\"model\":\"gpt-3.5-turbo-instruct\",\"choices\":[{\"text\":\" good\",\"index\":0,\"logprobs\":null,\"finish_reason\":null}]}\n\n";
const NATIVE_ERROR: &str = "data: {\"error\":{\"message\":\"refused sk-private-provider-text\",\"type\":\"requests\",\"param\":\"model\",\"status_code\":429,\"code\":\"rate_limit_exceeded\"}}\n\n";
const NATIVE_LAST: &str = "data: {\"id\":\"cmpl-1\",\"object\":\"text_completion\",\"created\":1700000000,\"model\":\"gpt-3.5-turbo-instruct\",\"choices\":[{\"text\":\" bye\",\"index\":0,\"logprobs\":null,\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

// one chat provider stream read through ChatChunks under the route's redacting executor
fn chunk_answer(
    usage: ChunkUsage,
    bytes: Vec<Result<Vec<u8>, StreamReadError>>,
) -> TextStreamAnswer {
    let chunks = ChatChunks {
        bytes: stream::iter(bytes).boxed(),
        parser: SseParser::default(),
        model: String::from("text-model"),
        usage,
    };
    let executor = Arc::new(chat_setup(SocketAddr::from(([127_u8, 0, 0, 1], 9_u16))));
    frames_answer(chunks, HeaderMap::new(), Duration::ZERO, executor)
}

// the client's text for one chat provider stream, read through ChatChunks and the text completion wrapper
async fn streamed(
    usage: ChunkUsage,
    bytes: Vec<Result<Vec<u8>, StreamReadError>>,
) -> (StatusCode, String, String) {
    let answer = chunk_answer(usage, bytes);
    let wrapper = TextCompletionStreamWrapper {
        chunks: answer.body.map(|item| item.expect("a text chunk")),
        stream_options: None,
    };
    let result = TextStreamResult {
        body: wrapper.map_err(TextStreamFailure::from).boxed(),
        upstream_headers: HeaderMap::new(),
        upstream_time: Duration::ZERO,
    };
    let response = rendered(result).await;
    let status = response.status();
    let content_type = response.headers()["content-type"]
        .to_str()
        .unwrap()
        .to_owned();
    let body = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    (
        status,
        content_type,
        String::from_utf8(body.to_vec()).unwrap(),
    )
}

// an SSE client drops an event that misses its closing blank line, so the parser must leave nothing behind
fn events(text: &str) -> Vec<Json> {
    let mut parser = SseParser::default();
    let parsed = parser.push(text.as_bytes()).unwrap();
    assert!(parser.finish().is_empty(), "{text}");
    parsed
        .iter()
        .map(|event| serde_json::from_slice(event).unwrap())
        .collect()
}

fn first_text(chunk: &Json) -> Option<&str> {
    let Json::Object(fields) = chunk else {
        return None;
    };
    let Some(Json::List(choices)) = fields.get("choices") else {
        return None;
    };
    text_field(choices.first()?, "text")
}

fn terminal(fields: &str) -> Json {
    let error = format!(r#"{{"error":{{"message":"{STREAM_FAILURE_MESSAGE}",{fields}}}}}"#);
    serde_json::from_str(&error).unwrap()
}

fn in_band(reported: &str) -> Vec<Result<Vec<u8>, StreamReadError>> {
    let event = format!("data: {{\"error\":{reported}}}\n\n");
    Vec::from([FIRST, event.as_str(), LAST].map(|frame| Ok(frame.as_bytes().to_vec())))
}

// a failed read after the first text chunk and the same failure as an SSE event both end on one mapped error frame
#[rstest]
#[case::rate_limit(429, "429", "rate_limit_error", "model", "throttling_error")]
#[case::bad_request(
    400,
    r#""400""#,
    "invalid_request_error",
    "prompt",
    "invalid_request_error"
)]
#[tokio::test]
async fn completion_provider_failure(
    #[case] status: u16,
    #[case] code: &str,
    #[case] reported: &str,
    #[case] param: &str,
    #[case] expected: &str,
) {
    let message = format!("upstream refused {PRIVATE}");
    let failure = ProviderFailure {
        code: None,
        status: Some(status),
        error_type: WireField::Text(reported.to_owned()),
        param: WireField::Text(param.to_owned()),
        message: message.clone(),
        mapping: FailureMapping::Raw,
    };
    let typed = vec![
        Ok(FIRST.as_bytes().to_vec()),
        Err(StreamReadError::Provider(Box::new(failure))),
        Ok(LAST.as_bytes().to_vec()),
    ];
    let event = format!(
        r#"{{"message":"{message}","type":"{reported}","param":"{param}","code":{code},"detail":"{PRIVATE}"}}"#
    );
    let fields = format!(r#""type":"{expected}","param":"{param}","code":"{status}""#);
    let last = terminal(&fields);
    assert_terminal(streamed(ChunkUsage::Chat(false), typed).await, &last);
    assert_terminal(
        streamed(ChunkUsage::Chat(false), in_band(&event)).await,
        &last,
    );
}

// after the first text chunk a symbolic or absent code still forwards the event's body, ProxyException's phrases set the code, and a credential in type or param is redacted
#[rstest]
#[case::symbolic_rate_limit(
    r#"{"message":"Rate limit reached","type":"requests","param":"model","code":"rate_limit_exceeded"}"#,
    r#""type":"throttling_error","param":"model","code":"429""#
)]
#[case::absent_code(
    r#"{"message":"Rate limit reached","param":"model"}"#,
    r#""type":"throttling_error","param":"model","code":"429""#
)]
#[case::no_healthy_deployment(
    r#"{"message":"No healthy deployment available","code":400}"#,
    r#""type":null,"param":null,"code":"429""#
)]
#[case::string_no_deployment(
    r#""No healthy deployment available""#,
    r#""type":null,"param":null,"code":"429""#
)]
#[case::tag_routing(
    r#"{"message":"Not allowed to access model due to tags configuration","code":400}"#,
    r#""type":null,"param":null,"code":"401""#
)]
#[case::credentials(
    r#"{"message":"refused","type":"sk-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","param":"sk-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","code":400}"#,
    r#""type":"REDACTED","param":"REDACTED","code":"400""#
)]
#[case::nested_routing_message(
    r#"{"code":400,"error":{"message":"No healthy deployment available"}}"#,
    r#""type":null,"param":null,"code":"429""#
)]
#[case::empty_outer_message(
    r#"{"message":"","code":400,"error":{"message":"No healthy deployment available"}}"#,
    r#""type":null,"param":null,"code":"429""#
)]
#[case::nested_rate_limit(
    r#"{"code":"rate_limit_exceeded","error":{"message":"Rate limit reached"}}"#,
    r#""type":"throttling_error","param":null,"code":"429""#
)]
#[tokio::test]
async fn completion_error_event_fields(#[case] reported: &str, #[case] fields: &str) {
    let answered = streamed(ChunkUsage::Chat(false), in_band(reported)).await;
    assert!(!answered.2.contains("sk-aaaa"), "{}", answered.2);
    assert_terminal(answered, &terminal(fields));
}

#[rstest]
#[case::symbolic(
    r#"{"message":"refused","code":"content_policy_violation"}"#,
    r#""type":"invalid_request_error","param":null,"code":"400""#
)]
#[case::explicit(
    r#"{"message":"refused","code":"content_policy_violation","status_code":500}"#,
    r#""type":"invalid_request_error","param":null,"code":"500""#
)]
#[case::nested_precedence(
    r#"{"message":"refused","code":"content_policy_violation","error":{"code":"BadRequest"}}"#,
    r#""type":null,"param":null,"code":"500""#
)]
#[case::responsible_ai_inner_error(
    r#"{"message":"refused","error":{"type":"azure_policy_error","code":"BadRequest","inner_error":{"code":"ResponsibleAIPolicyViolation"}}}"#,
    r#""type":"azure_policy_error","param":null,"code":"400""#
)]
#[case::responsible_ai_innererror(
    r#"{"message":"refused","error":{"code":"BadRequest","innererror":{"code":"ResponsibleAIPolicyViolation"}}}"#,
    r#""type":"invalid_request_error","param":null,"code":"400""#
)]
#[case::policy_routing_message(
    r#"{"message":"refused","error":{"code":"content_policy_violation","message":"No deployments available"}}"#,
    r#""type":"invalid_request_error","param":null,"code":"429""#
)]
#[case::non_policy_routing_message(
    r#"{"message":"refused","error":{"code":"BadRequest","message":"No deployments available"}}"#,
    r#""type":null,"param":null,"code":"500""#
)]
#[case::empty_policy_message(
    r#"{"message":"No deployments available","error":{"code":"content_policy_violation","message":""}}"#,
    r#""type":"invalid_request_error","param":null,"code":"429""#
)]
#[case::numeric_code_with_policy_marker(
    r#"{"message":"refused","error":{"type":"azure_policy_error","code":400,"innererror":{"code":"ResponsibleAIPolicyViolation"}}}"#,
    r#""type":"azure_policy_error","param":null,"code":"400""#
)]
#[case::non_policy_nested_routing_message(
    r#"{"code":400,"error":{"code":"BadRequest","message":"No deployments available"}}"#,
    r#""type":null,"param":null,"code":"429""#
)]
#[tokio::test]
async fn azure_content_policy_event(#[case] reported: &str, #[case] fields: &str) {
    let origin = Origin::Provider(ProviderOrigin::new("azure"));
    let answered = streamed(ChunkUsage::Direct(false, origin), in_band(reported)).await;
    assert_terminal(answered, &terminal(fields));
}

// the slug dispatch resolves from the custom_llm_provider override classifies the event: OpenAI keeps the body's type and param, and amazon_nova's catch-all drops them
#[rstest]
#[case::openai(
    "openai",
    r#""type":"invalid_request_error","param":"prompt","code":"400""#
)]
#[case::amazon_nova("amazon_nova", r#""type":null,"param":null,"code":"400""#)]
#[tokio::test]
async fn completion_failure_uses_the_resolved_slug(#[case] custom: &str, #[case] fields: &str) {
    let refused =
        r#"{"message":"refused","type":"invalid_request_error","param":"prompt","code":400}"#;
    let event = format!("data: {{\"error\":{refused}}}\n\n");
    let reply = provider_reply(
        "200 OK",
        "text/event-stream",
        &format!("{FIRST}{event}{LAST}"),
    );
    let setup = ("openai/gpt-4o", custom, false);
    let (code, headers, bytes, _) =
        provider_answer(TEXT_REQUEST, &reply, "/v1/completions", setup).await;
    let content_type = headers["content-type"].to_str().unwrap().to_owned();
    let answered = (code, content_type, String::from_utf8(bytes).unwrap());
    assert_terminal(answered, &terminal(fields));
}

// a deployment no chat adapter serves keeps its own slug, and an unprefixed one reads as route_for's text-completion-openai
#[rstest]
#[case::adapter("openai/gpt-4o", "openai")]
#[case::prefixed_text(
    "text-completion-codestral/codestral-latest",
    "text-completion-codestral"
)]
#[case::inception_text("text-completion-inception/mercury-coder", "text-completion-openai")]
#[case::unprefixed_text("gpt-3.5-turbo-instruct", "text-completion-openai")]
fn origin_names_the_mapper_slug(#[case] model: &str, #[case] slug: &str) {
    let mut listed = deployment();
    listed.provider = Provider::Unsupported {
        model: model.to_owned(),
    };
    let Origin::Provider(origin) = Origin::from(&listed) else {
        panic!("{model} is not a Bedrock deployment");
    };
    assert_eq!(origin.slug, slug);
}

// before the first text chunk a typed provider failure stays an error for first_answer to abort
#[tokio::test]
async fn completion_failure_before_content() {
    let failure = ProviderFailure {
        code: None,
        status: Some(429),
        error_type: WireField::MISSING,
        param: WireField::MISSING,
        message: String::from("upstream refused"),
        mapping: FailureMapping::Raw,
    };
    let typed = vec![Err(StreamReadError::Provider(Box::new(failure)))];
    let first = chunk_answer(ChunkUsage::Chat(false), typed)
        .body
        .next()
        .await;
    assert!(
        matches!(&first, Some(Err(TextStreamFailure::Read(StreamReadError::Provider(cause)))) if cause.status == Some(429)),
        "{first:?}"
    );
}

// a first-frame error event answers the plain JSON 500 it always did, so ProxyException's routing phrases set no code there
#[rstest]
#[case::refused(REFUSED)]
#[case::no_healthy_deployment(
    "data: {\"error\":{\"message\":\"No healthy deployment available\",\"code\":400}}\n\n"
)]
#[case::tag_routing(
    "data: {\"error\":{\"message\":\"Not allowed to access model due to tags configuration\",\"code\":400}}\n\n"
)]
#[tokio::test]
async fn completion_first_frame_event(#[case] event: &str) {
    let in_band = vec![Ok(event.as_bytes().to_vec())];
    let (status, _, text) = streamed(ChunkUsage::Chat(false), in_band).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{text}");
    assert!(text.contains(r#""code":"500""#), "{text}");
}

// The native text SDK feeds both routes. A neutral message forces classification to use the provider fields.
#[rstest]
#[case::completions(
    "/v1/completions",
    TEXT_REQUEST,
    NATIVE_SETUP,
    NATIVE_ERROR,
    RATE_MODEL
)]
#[case::chat(
    "/v1/chat/completions",
    CHAT_REQUEST,
    NATIVE_SETUP,
    NATIVE_ERROR,
    RATE_MODEL
)]
#[case::explicit_completions(
    "/v1/completions",
    TEXT_REQUEST,
    EXPLICIT_SETUP,
    NATIVE_ERROR,
    RATE_MODEL
)]
#[case::explicit_chat(
    "/v1/chat/completions",
    CHAT_REQUEST,
    EXPLICIT_SETUP,
    NATIVE_ERROR,
    RATE_MODEL
)]
#[case::bare_429("/v1/completions", TEXT_REQUEST, EXPLICIT_SETUP, BARE_429, THROTTLED)]
#[case::numeric_text("/v1/completions", TEXT_REQUEST, NATIVE_SETUP, NUMERIC, BAD_PROMPT)]
#[case::numeric_chat(
    "/v1/chat/completions",
    CHAT_REQUEST,
    NATIVE_SETUP,
    NUMERIC,
    BAD_PROMPT
)]
#[case::decimal_text("/v1/completions", TEXT_REQUEST, NATIVE_SETUP, DECIMAL, RATE_MODEL)]
#[case::decimal_chat(
    "/v1/chat/completions",
    CHAT_REQUEST,
    NATIVE_SETUP,
    DECIMAL,
    RATE_MODEL
)]
#[case::inception_text(
    "/v1/completions",
    TEXT_REQUEST,
    INCEPTION_SETUP,
    MESSAGE_ONLY,
    THROTTLED
)]
#[case::inception_chat(
    "/v1/chat/completions",
    CHAT_REQUEST,
    INCEPTION_SETUP,
    MESSAGE_ONLY,
    THROTTLED
)]
#[tokio::test]
async fn native_text_provider_failure(
    #[case] path: &str,
    #[case] request: &str,
    #[case] setup: (&str, &str, bool),
    #[case] error: &str,
    #[case] fields: &str,
) {
    let body = format!("{NATIVE_FIRST}{error}{NATIVE_LAST}");
    let reply = provider_reply("200 OK", "text/event-stream", &body);
    let answer = provider_answer(request, &reply, path, setup);
    let (code, headers, bytes, _) = timeout(Duration::from_secs(10), answer).await.unwrap();
    let text = String::from_utf8(bytes).unwrap();
    assert_eq!(code, StatusCode::OK, "{text}");
    assert!(
        headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    let written = events(&text);
    assert_eq!(written.len(), 2, "{text}");
    assert!(
        serde_json::to_string(&written[0])
            .unwrap()
            .contains(" good"),
        "{text}"
    );
    assert_eq!(written[1], terminal(fields), "{text}");
    assert!(!text.contains(PRIVATE), "{text}");
}

// before its first chunk a native text failure still aborts the completion as the route's 500
#[tokio::test]
async fn native_text_failure_before_content() {
    let body = format!("{NATIVE_ERROR}{NATIVE_LAST}");
    let reply = provider_reply("200 OK", "text/event-stream", &body);
    let (code, _, bytes, _) =
        provider_answer(TEXT_REQUEST, &reply, "/v1/completions", NATIVE_SETUP).await;
    let text = String::from_utf8(bytes).unwrap();
    assert_eq!(code, StatusCode::INTERNAL_SERVER_ERROR, "{text}");
}

// the first text chunk, then the one mapped error frame and nothing after it
fn assert_terminal((answered, content_type, text): (StatusCode, String, String), last: &Json) {
    assert_eq!(answered, StatusCode::OK, "{text}");
    assert!(
        content_type.starts_with("text/event-stream"),
        "{content_type}"
    );
    let written = events(&text);
    assert_eq!(written.len(), 2, "{text}");
    assert_eq!(first_text(&written[0]), Some("good"), "{text}");
    assert_eq!(&written[1], last, "{text}");
    assert!(!text.contains("bye"), "{text}");
    assert!(!text.contains("[DONE]"), "{text}");
    assert!(!text.contains(PRIVATE), "{text}");
}

// Both routes consume native text SDK errors after a successful chunk. A string or missing chunk loses the cause.
#[rstest]
#[case::body(false)]
#[case::timeout(true)]
#[tokio::test]
async fn native_text_transport_failure(#[case] late: bool) {
    let chat = native_read(late).await;
    let ChatResult::Stream(mut result) = streamed_result(chat, String::from("text-model"), false)
    else {
        panic!("expected chat stream");
    };
    let bytes = result.body.next().await.unwrap().unwrap();
    assert!(String::from_utf8(bytes).unwrap().contains("good"));
    let chat_error = result.body.next().await.unwrap().unwrap_err();
    assert!(matches!(
        (chat_error, late),
        (StreamReadError::Timeout(_), true)
            | (
                StreamReadError::Transport(HttpError::TooLarge { limit: 47 }),
                false
            )
    ));
    assert!(result.body.next().await.is_none());

    let (mut native, socket) = timeout(Duration::from_secs(10), native_connection())
        .await
        .unwrap();
    let first = native.body.next().await.unwrap().unwrap();
    assert!(serde_json::to_string(&first).unwrap().contains("good"));
    if !late {
        drop(socket);
    }
    let failure = native.body.next().await.unwrap().unwrap_err();
    assert_native_transport(failure, late);
    assert!(native.body.next().await.is_none());
}

fn assert_native_transport(failure: TextStreamFailure, late: bool) {
    let TextStreamFailure::Read(read) = failure else {
        panic!("the native read lost its cause");
    };
    if let StreamReadError::Transport(cause) = read {
        assert!(matches!(
            (timed_out(cause), late),
            (HttpError::Request(_), false) | (HttpError::Timeout, true)
        ));
    } else {
        assert!(late && matches!(read, StreamReadError::Timeout(_)));
    }
}

// Advertise both chunks but send only the first. The test can close the socket or leave the read pending.
async fn native_connection() -> (TextStreamAnswer, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let route = completion_state(&state(&format!("http://{address}/v1")));
    let anthropic = route.state.anthropic_runtime.runtime.clone();
    let calls = CompletionCalls {
        state: route.state,
        execution: route.execution,
        catalog_keys: route.catalog_keys,
        counter: route.counter,
        anthropic,
        exits: None,
    };
    let request = CompletionRequest::parse(
        br#"{"model":"text-model","prompt":"hi","stream":true,"timeout":2}"#,
    )
    .unwrap();
    let input = TextCompletionCallInput {
        deployment: calls.state.executor.deployments[0].clone(),
        request: &request,
        logging: None,
    };
    let upstream = async {
        let (mut socket, _) = listener.accept().await.unwrap();
        let _request = read_request(&mut socket).await;
        let body = format!("{NATIVE_FIRST}{NATIVE_LAST}");
        let reply = provider_reply("200 OK", "text/event-stream", &body);
        let partial = reply.strip_suffix(NATIVE_LAST).unwrap();
        socket.write_all(partial.as_bytes()).await.unwrap();
        socket
    };
    let (answer, socket) = tokio::join!(calls.stream(input), upstream);
    (answer.unwrap(), socket)
}

async fn native_read(late: bool) -> CompletionStreamAnswer {
    let source = if late {
        SseError::Timeout(timeout(Duration::ZERO, pending::<()>()).await.unwrap_err())
    } else {
        SseError::Body(HttpError::TooLarge { limit: 47 })
    };
    let failed = text_completion_error(PumpError::Sdk(Box::new(SdkError::Sse(source))));
    let chunk = serde_json::from_str(FIRST.strip_prefix("data: ").unwrap()).unwrap();
    CompletionStreamAnswer {
        stream: stream::iter([Ok(chunk), Err(failed)]).boxed(),
        upstream_headers: HeaderMap::new(),
        upstream_time: Duration::ZERO,
    }
}

const GEMINI_CONTENT: &str =
    r#"data: {"candidates":[{"content":{"role":"model","parts":[{"text":"good"}]},"index":0}]}"#;

// The message deliberately lacks a classification hint. Only the embedded code identifies the status.
#[rstest]
#[case::rate_limit(
    "429",
    "RESOURCE_EXHAUSTED",
    r#""type":"throttling_error","param":null,"code":"429""#
)]
#[case::bad_request(
    r#""400""#,
    "INVALID_ARGUMENT",
    r#""type":null,"param":null,"code":"400""#
)]
#[tokio::test]
async fn gemini_private_stream_error(
    #[case] code: &str,
    #[case] label: &str,
    #[case] fields: &str,
) {
    let secret = "sk-embedded-gemini-secret-abcdefghijklmnopqrstuvwxyz";
    let refused = format!(
        r#"data: {{"error":{{"code":{code},"status":"{label}","message":"refused {secret}"}}}}"#
    );
    let response = format!("{GEMINI_CONTENT}\n\n{refused}\n\n{GEMINI_CONTENT}\n\n");
    let reply = provider_reply("200 OK", "text/event-stream", &response);
    let setup = ("gemini/gemini-2.0-flash", "", false);
    let (logs, _guard) = capture_logs(Level::DEBUG);
    tracing::warn!("capturing Gemini dispatch");
    let call = provider_answer(CHAT_REQUEST, &reply, "/v1/chat/completions", setup);
    let (status, headers, bytes, sent) = timeout(Duration::from_secs(10), call).await.unwrap();
    let captured = logs.contents();
    assert!(captured.contains("capturing Gemini dispatch"));
    assert!(!captured.contains(secret));
    assert!(!captured.contains(label));
    let request = String::from_utf8(sent).unwrap();
    assert!(request.contains("streamGenerateContent"));
    assert_eq!(status, StatusCode::OK);
    let mime = headers["content-type"].to_str().unwrap();
    assert!(mime.starts_with("text/event-stream"));
    let text = String::from_utf8(bytes).unwrap();
    assert!(!text.contains(secret));
    assert!(!text.contains("[DONE]"));
    let written = events(&text);
    assert_eq!(written.len(), 2);
    let first = serde_json::to_string(&written[0]).unwrap();
    assert!(first.contains(r#""content":"good""#));
    assert_eq!(written[1], terminal(fields));
}

#[tokio::test]
async fn gemini_rejects_non_object() {
    let response = format!("{GEMINI_CONTENT}\n\ndata: 429\n\n{GEMINI_CONTENT}\n\n");
    let reply = provider_reply("200 OK", "text/event-stream", &response);
    let setup = ("gemini/gemini-2.0-flash", "", false);
    let (status, _, bytes, _) =
        provider_answer(CHAT_REQUEST, &reply, "/v1/chat/completions", setup).await;
    assert_eq!(status, StatusCode::OK);
    let text = String::from_utf8(bytes).unwrap();
    let written = events(&text);
    assert_eq!(written.len(), 2, "{text}");
    let failure = serde_json::to_string(&written[1]).unwrap();
    assert!(failure.contains(r#""code":"500""#), "{text}");
    assert!(!text.contains("[DONE]"));
}

// after content an explicit status_code outranks the code and a symbolic code keeps the body; before content an event keeps its message-only class and plain code, with no ProxyException rule
#[rstest]
#[case::status_code(
    r#"{"message":"refused","type":"invalid_request_error","param":"messages","code":"429","status_code":400}"#,
    true,
    r#""type":"invalid_request_error","param":"messages","code":"400""#
)]
#[case::numeric_code(
    r#"{"message":"refused","type":"invalid_request_error","param":"messages","code":400}"#,
    true,
    r#""type":"invalid_request_error","param":"messages","code":"400""#
)]
#[case::symbolic_code(
    r#"{"message":"Rate limit reached","type":"requests","param":"model","code":"rate_limit_exceeded"}"#,
    true,
    r#""type":"throttling_error","param":"model","code":"429""#
)]
#[case::string_no_deployment(
    r#""No healthy deployment available""#,
    true,
    r#""type":null,"param":null,"code":"429""#
)]
#[case::string_tag_routing(
    r#""Not allowed to access model due to tags configuration""#,
    true,
    r#""type":null,"param":null,"code":"401""#
)]
#[case::string_before_content(
    r#""No healthy deployment available""#,
    false,
    r#""type":null,"param":null,"code":"500""#
)]
#[case::before_content(
    r#"{"message":"refused","type":"invalid_request_error","param":"messages","code":400}"#,
    false,
    r#""type":null,"param":null,"code":"500""#
)]
#[case::before_content_no_healthy_deployment(
    r#"{"message":"No healthy deployment available for chat","code":400}"#,
    false,
    r#""type":null,"param":null,"code":"500""#
)]
#[case::before_content_tag_routing(
    r#"{"message":"Not allowed to access model due to tags configuration","code":400}"#,
    false,
    r#""type":null,"param":null,"code":"500""#
)]
fn stream_error_envelope_reads_the_event(
    #[case] reported: &str,
    #[case] started: bool,
    #[case] fields: &str,
) {
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let parsed: Json = serde_json::from_str(reported).unwrap();
    let envelope = stream_error_envelope("openai", "chat", &parsed, &redactor, started);
    let wire: Json = serde_json::from_slice(&serde_json::to_vec(&envelope).unwrap()).unwrap();
    assert_eq!(wire, terminal(fields));
}

// The provider's message only feeds classification; the client reads fixed gateway text under the mapped code.
#[rstest]
#[case::throttling(r#"{"message":"ThrottlingException: slow down"}"#, "429")]
#[case::denied(r#"{"message":"AccessDeniedException: sk-private"}"#, "403")]
#[case::timeout_credential(r#"{"message":"Request timed out sk-private"}"#, "408")]
#[case::unknown_credential(r#"{"message":"upstream failed sk-private"}"#, "500")]
#[case::object_without_message(r#"{"type":"AccessDeniedException","api_key":"sk-private"}"#, "500")]
#[test]
fn stream_errors_drop_the_provider_text_and_object(#[case] reported: &str, #[case] code: &str) {
    let parsed: Json = serde_json::from_str(reported).expect("error object");
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("redactor");
    let envelope = stream_error_envelope("bedrock", "bedrock/test", &parsed, &redactor, false);
    assert_eq!(envelope.error.message, STREAM_FAILURE_MESSAGE);
    assert_eq!(envelope.error.code, WireField::Text(String::from(code)));
    let wire = serde_json::to_string(&envelope).expect("envelope");
    assert!(!wire.contains("sk-private"), "{wire}");
}
