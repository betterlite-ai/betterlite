#![cfg(test)]

mod async_calls;
mod bridge_facts_answers;
mod coverage;
mod dispatch_key;
mod fallback_attempts;
mod hidden_headers;
mod probe_requests;
mod retry_policy;
mod router_rows;
mod support;
mod target_calls;
mod tokens_counting;

use std::fs;
use std::path::PathBuf;

use betterlite_core::api::chat_mcp_loop::error::ChatMcpError;
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::operation::chat::ChatFailure;
use betterlite_error::envelope::WireField;
use betterlite_error::error::class_message;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::execution::ChatError;
use betterlite_redact::secret::Redactor;
use http::{HeaderMap, HeaderName, HeaderValue};
use rstest::rstest;

use crate::call_setup::correlation::CallOutcome;
use crate::call_wrapper::error::CallError;
use crate::call_wrapper::response_headers::ResponseHeaders;
use crate::completion_call::error::{
    CompletionCallError, into_call_error, provider_body, sent_body,
};
use crate::router_completion::types::RouterError;

const USER: &str = r#"{"role":"user","content":"hi"}"#;

fn body_text(outcome: &CallOutcome) -> Option<&Json> {
    match outcome {
        CallOutcome::Response(answer) => Some(answer),
        CallOutcome::ChatStream(_) | CallOutcome::ResponsesStream(_) => None,
    }
}

fn answer_choices(answer: &Json) -> &[Json] {
    let Json::Object(fields) = answer else {
        panic!("the answer is an object");
    };
    let Some(Json::List(choices)) = fields.get("choices") else {
        panic!("the answer carries choices");
    };
    choices
}

fn zero_retries(value: Option<&Json>) -> bool {
    matches!(value, Some(Json::Number(number)) if number.as_i64() == Some(0))
}

fn header(name: &'static str, value: &'static [u8]) -> (HeaderName, HeaderValue) {
    (
        HeaderName::from_static(name),
        HeaderValue::from_bytes(value).unwrap(),
    )
}

// a 500 whose answer carries a request id and a retry-after, the headers LiteLLM's readers look for
fn provider_failure(headers: HeaderMap) -> ChatError {
    ChatError::Provider {
        response: Box::new(UpstreamResponse {
            status: 500,
            headers,
            body: br#"{"error":{"message":"the upstream broke"}}"#.to_vec(),
        }),
    }
}

fn failing_headers() -> HeaderMap {
    [
        header("x-request-id", b"req-7"),
        header("retry-after", b"3"),
    ]
    .into_iter()
    .collect()
}

fn mapped(error: &CompletionCallError) -> CallError {
    into_call_error(error, "gpt-4o", "openai", &Redactor::new(16).unwrap())
}

#[test]
fn provider_headers_reach_the_call_error_of_a_provider_answer() {
    let routed = CompletionCallError::Dispatch(DispatchError::Chat {
        source: ChatFailure::Route(provider_failure(failing_headers())),
    });
    let error = mapped(&routed);
    let headers = error
        .response_headers
        .expect("a provider answer keeps its headers");
    assert_eq!(headers.get("x-request-id"), Some("req-7"));
    assert_eq!(headers.get("retry-after"), Some("3"));
}

#[test]
fn provider_headers_reach_the_call_error_through_the_mcp_loop() {
    let looped = CompletionCallError::McpLoop(Box::new(ChatMcpError::Completion(
        provider_failure(failing_headers()),
    )));
    let headers = mapped(&looped)
        .response_headers
        .expect("the loop's provider answer keeps its headers");
    assert_eq!(headers.get("x-request-id"), Some("req-7"));
}

#[test]
fn provider_headers_are_absent_without_a_provider_answer() {
    let timeout = CompletionCallError::Dispatch(DispatchError::Chat {
        source: ChatFailure::Route(ChatError::Timeout),
    });
    assert_eq!(mapped(&timeout).response_headers, None);
    let looped =
        CompletionCallError::McpLoop(Box::new(ChatMcpError::Completion(ChatError::Timeout)));
    assert_eq!(mapped(&looped).response_headers, None);
    assert_eq!(
        mapped(&CompletionCallError::MissingMock).response_headers,
        None
    );
}

#[test]
fn provider_headers_move_into_the_router_error() {
    let routed = CompletionCallError::Dispatch(DispatchError::Chat {
        source: ChatFailure::Route(provider_failure(failing_headers())),
    });
    let error = mapped(&routed);
    let kept = error.response_headers.clone();
    assert_eq!(RouterError::from(error).response_headers, kept);
    assert!(kept.is_some());
}

#[test]
fn provider_headers_match_names_without_regard_to_case() {
    let headers = ResponseHeaders::from(&failing_headers());
    assert_eq!(headers.get("Retry-After"), Some("3"));
    assert_eq!(headers.get("X-REQUEST-ID"), Some("req-7"));
    assert_eq!(headers.get("x-ratelimit-remaining-requests"), None);
}

#[test]
fn provider_headers_leave_out_a_value_that_is_not_utf8() {
    let mut raw = failing_headers();
    let (name, value) = header("x-binary", b"\xff\xfe");
    raw.insert(name, value);
    let headers = ResponseHeaders::from(&raw);
    assert_eq!(headers.get("x-binary"), None);
    assert_eq!(headers.get("x-request-id"), Some("req-7"));
}

#[test]
fn provider_headers_join_a_repeated_name_as_httpx_does() {
    let mut raw = HeaderMap::new();
    let (name, first) = header("x-trace", b"one");
    let (_, second) = header("x-trace", b"two");
    raw.append(name.clone(), first);
    raw.append(name, second);
    assert_eq!(ResponseHeaders::from(&raw).get("x-trace"), Some("one, two"));
}

const BAD_TEMPERATURE: &str = r#"{"message":"bad temperature","type":"invalid_request_error","param":"temperature","code":"invalid_value"}"#;

#[rstest]
#[case::wrapped(format!(r#"{{"error":{BAD_TEMPERATURE}}}"#), true)]
#[case::flat(BAD_TEMPERATURE.to_owned(), true)]
#[case::not_json("upstream down".to_owned(), false)]
#[case::error_text(r#"{"error":"bad temperature"}"#.to_owned(), false)]
fn a_provider_400_keeps_the_body_type_param_and_code(#[case] body: String, #[case] kept: bool) {
    let routed = CompletionCallError::Dispatch(DispatchError::Chat {
        source: ChatFailure::Route(ChatError::Provider {
            response: Box::new(UpstreamResponse {
                status: 400,
                headers: HeaderMap::new(),
                body: body.into_bytes(),
            }),
        }),
    });
    let class = mapped(&routed).class;
    let metadata = class.metadata();
    let (param, code) = if kept {
        (
            WireField::Text("temperature".to_owned()),
            Some("invalid_value"),
        )
    } else {
        (WireField::Null, None)
    };
    assert_eq!(metadata.param, param);
    assert_eq!(metadata.openai_code.as_deref(), code);
    // the message stays betterlite's own, so the provider's text never replaces it
    assert!(!class_message(&class).contains("bad temperature"));
}

#[rstest]
#[case::wrapped(format!(r#"{{"error":{BAD_TEMPERATURE}}}"#), BAD_TEMPERATURE)]
#[case::flat(BAD_TEMPERATURE.to_owned(), BAD_TEMPERATURE)]
#[case::error_text(r#"{"error":"bad temperature"}"#.to_owned(), r#""bad temperature""#)]
#[case::not_json(" upstream down\n".to_owned(), r#""upstream down""#)]
fn a_provider_answer_keeps_the_body_the_openai_sdk_reads(
    #[case] body: String,
    #[case] expected: &str,
) {
    let routed = CompletionCallError::Dispatch(DispatchError::Chat {
        source: ChatFailure::Route(ChatError::Provider {
            response: Box::new(UpstreamResponse {
                status: 400,
                headers: HeaderMap::new(),
                body: body.into_bytes(),
            }),
        }),
    });
    let wanted: Json = serde_json::from_str(expected).unwrap();
    assert_eq!(mapped(&routed).sent_body.as_deref(), Some(&wanted));
    // an error no provider answered holds no body
    assert_eq!(mapped(&CompletionCallError::NoMcpLoop).sent_body, None);
}

// LiteLLM's anthropic mapping raises without a body, so only the openai SDK path keeps the answer's
#[rstest]
#[case::openai("openai", true)]
#[case::anthropic("anthropic", false)]
fn only_an_openai_family_error_keeps_the_answers_body(#[case] provider: &str, #[case] kept: bool) {
    let routed = CompletionCallError::Dispatch(DispatchError::Chat {
        source: ChatFailure::Route(ChatError::Provider {
            response: Box::new(UpstreamResponse {
                status: 400,
                headers: HeaderMap::new(),
                body: BAD_TEMPERATURE.as_bytes().to_vec(),
            }),
        }),
    });
    let redactor = Redactor::new(16).unwrap();
    let error = into_call_error(&routed, "gpt-4o", provider, &redactor);
    assert_eq!(error.sent_body.is_some(), kept);
    // the answer's headers stay on every family's error
    assert!(error.response_headers.is_some());
}

const RATE_LIMITED: &str = r#"{"error":{"message":"Rate limit reached for requests","type":"requests","param":null,"code":"rate_limit_exceeded"}}"#;

// an openai SDK error's message is the provider's answer, which exception_type() classifies on; other families read their own message
#[rstest]
#[case::openai("openai", 429)]
#[case::anthropic("anthropic", 400)]
fn a_provider_400_naming_a_rate_limit_classifies_on_the_answer(
    #[case] provider: &str,
    #[case] status: u16,
) {
    let routed = CompletionCallError::Dispatch(DispatchError::Chat {
        source: ChatFailure::Route(ChatError::Provider {
            response: Box::new(UpstreamResponse {
                status: 400,
                headers: HeaderMap::new(),
                body: RATE_LIMITED.as_bytes().to_vec(),
            }),
        }),
    });
    let redactor = Redactor::new(16).unwrap();
    let class = into_call_error(&routed, "gpt-4o", provider, &redactor).class;
    assert_eq!(class.metadata().status_code, status);
    // the class text stays betterlite's own
    assert!(!class_message(&class).contains("Rate limit reached"));
}

#[rstest]
fn replays_the_provider_body_corpus(#[files("fuzz/corpus/provider_body/*")] path: PathBuf) {
    let wrapped = sent_body(include_bytes!("../../fuzz/corpus/provider_body/wrapped"));
    let param = wrapped
        .as_ref()
        .and_then(provider_body)
        .and_then(|body| body.param);
    assert_eq!(param.as_deref(), Some("temperature"));
    let not_json = sent_body(include_bytes!("../../fuzz/corpus/provider_body/not_json"));
    assert!(not_json.as_ref().and_then(provider_body).is_none());
    let bytes = fs::read(path).unwrap();
    let sent = sent_body(&bytes);
    let _body = sent.as_ref().and_then(provider_body);
    let array: Json = serde_json::from_str(r#"[{"error":"kept whole"}]"#).unwrap();
    let kept = sent_body(include_bytes!("../../fuzz/corpus/provider_body/array"));
    assert_eq!(kept, Some(array));
    let scalar: Json = serde_json::from_str("7").unwrap();
    let number = sent_body(include_bytes!("../../fuzz/corpus/provider_body/scalar"));
    assert_eq!(number, Some(scalar));
    let refused = sent_body(include_bytes!(
        "../../fuzz/corpus/provider_body/invalid_utf8"
    ));
    assert_eq!(refused, None);
}

#[test]
fn provider_headers_debug_prints_only_the_names() {
    let shown = format!("{:?}", ResponseHeaders::from(&failing_headers()));
    assert_eq!(shown, r#"ResponseHeaders(["x-request-id", "retry-after"])"#);
}
