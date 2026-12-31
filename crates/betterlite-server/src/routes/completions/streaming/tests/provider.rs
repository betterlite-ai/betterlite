use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::to_bytes;
use axum::http::StatusCode;
use betterlite_core::message_utilities::response_streams::text_completion::TextCompletionStreamWrapper;
use betterlite_core::operation::text_completion::TextCompletionFailure;
use betterlite_core::operation::text_stream::{TextStreamAnswer, TextStreamResult};
use betterlite_error::envelope::WireField;
use betterlite_http::error::{FailureMapping, ProviderFailure, StreamReadError};
use betterlite_models::decisions::Json;
use betterlite_openai::stream::SseParser;
use futures_util::stream::{self, StreamExt as _};
use http::HeaderMap;
use rstest::rstest;

use super::{
    CHAT_REQUEST, TEXT_REQUEST, chat_setup, provider_answer, provider_reply, rendered, text_field,
};
use crate::routes::completions::streaming::chunks::{
    ChatChunks, ChunkUsage, Origin, ProviderOrigin, frames_answer,
};
use crate::server::error::STREAM_FAILURE_MESSAGE;

const FIRST: &str = "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"up\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"good\"},\"finish_reason\":null}]}\n\n";
const LAST: &str = "data: {\"id\":\"c2\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"up\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"bye\"},\"finish_reason\":\"stop\"}]}\n\n";
const PRIVATE: &str = "sk-private-provider-text";
const REFUSED: &str = "data: {\"error\":{\"message\":\"upstream refused\",\"code\":429}}\n\n";
const NATIVE: &str = "text-completion-openai/gpt-3.5-turbo-instruct";
const NATIVE_FIRST: &str = "data: {\"id\":\"cmpl-1\",\"object\":\"text_completion\",\"created\":1700000000,\"model\":\"gpt-3.5-turbo-instruct\",\"choices\":[{\"text\":\" good\",\"index\":0,\"logprobs\":null,\"finish_reason\":null}]}\n\n";
const NATIVE_ERROR: &str = "data: {\"error\":{\"message\":\"Rate limit reached sk-private-provider-text\",\"type\":\"requests\",\"param\":\"model\",\"code\":\"rate_limit_exceeded\"}}\n\n";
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
        body: wrapper.boxed(),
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
        status,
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
#[case::tag_routing(
    r#"{"message":"Not allowed to access model due to tags configuration","code":400}"#,
    r#""type":null,"param":null,"code":"401""#
)]
#[case::credentials(
    r#"{"message":"refused","type":"sk-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","param":"sk-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","code":400}"#,
    r#""type":"REDACTED","param":"REDACTED","code":"400""#
)]
#[tokio::test]
async fn completion_error_event_fields(#[case] reported: &str, #[case] fields: &str) {
    let answered = streamed(ChunkUsage::Chat(false), in_band(reported)).await;
    assert!(!answered.2.contains("sk-aaaa"), "{}", answered.2);
    assert_terminal(answered, &terminal(fields));
}

// the slug dispatch resolved classifies the event: OpenAI keeps the body's type and param, and amazon_nova's catch-all drops them
#[rstest]
#[case::openai(
    ChunkUsage::Chat(false),
    r#""type":"invalid_request_error","param":"prompt","code":"400""#
)]
#[case::amazon_nova(
    ChunkUsage::Direct(false, Origin::Provider(ProviderOrigin::new("amazon_nova"))),
    r#""type":null,"param":null,"code":"400""#
)]
#[tokio::test]
async fn completion_failure_uses_the_resolved_slug(
    #[case] usage: ChunkUsage,
    #[case] fields: &str,
) {
    let reported =
        r#"{"message":"refused","type":"invalid_request_error","param":"prompt","code":400}"#;
    assert_terminal(streamed(usage, in_band(reported)).await, &terminal(fields));
}

// before the first text chunk a provider failure still aborts as the route's 500: a typed one as the stream's first error, an event as the plain JSON answer
#[tokio::test]
async fn completion_failure_before_content() {
    let failure = ProviderFailure::raw(429, String::from("upstream refused"));
    let typed = vec![Err(StreamReadError::Provider(Box::new(failure)))];
    let first = chunk_answer(ChunkUsage::Chat(false), typed)
        .body
        .next()
        .await;
    assert!(
        matches!(first, Some(Err(TextCompletionFailure { status: 500, .. }))),
        "{first:?}"
    );
    let in_band = vec![Ok(REFUSED.as_bytes().to_vec())];
    let (status, _, text) = streamed(ChunkUsage::Chat(false), in_band).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{text}");
}

// a native text deployment's error event after its first chunk ends both routes on the mapped frame; the text decoder keeps only the message
#[rstest]
#[case::completions("/v1/completions", TEXT_REQUEST)]
#[case::chat("/v1/chat/completions", CHAT_REQUEST)]
#[tokio::test]
async fn native_text_provider_failure(#[case] path: &str, #[case] request: &str) {
    let body = format!("{NATIVE_FIRST}{NATIVE_ERROR}{NATIVE_LAST}");
    let reply = provider_reply("200 OK", "text/event-stream", &body);
    let (code, headers, bytes, _) =
        provider_answer(request, &reply, path, (NATIVE, "", false)).await;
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
    let last = terminal(r#""type":"throttling_error","param":null,"code":"429""#);
    assert_eq!(written[1], last, "{text}");
    assert!(!text.contains(PRIVATE), "{text}");
}

// before its first chunk a native text failure still aborts the completion as the route's 500
#[tokio::test]
async fn native_text_failure_before_content() {
    let body = format!("{NATIVE_ERROR}{NATIVE_LAST}");
    let reply = provider_reply("200 OK", "text/event-stream", &body);
    let setup = (NATIVE, "", false);
    let (code, _, bytes, _) = provider_answer(TEXT_REQUEST, &reply, "/v1/completions", setup).await;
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
