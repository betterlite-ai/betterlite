use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::openai_base_config::Headers;
use indexmap::IndexMap;

use super::support;
use crate::openai_dispatch::call::{ChatCall, Composition};
use crate::openai_dispatch::fixtures::answer::{FixtureAnswer, RecordedRequest};
use crate::openai_dispatch::fixtures::logger::FixtureLogger;

const STREAM_BODY: &str =
    r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}],"stream":true}"#;
const OPENAI_BASE: &str = "https://api.openai.com/v1";
const CUSTOM_BASE: &str = "https://explicit.test/v1";
const BODY: &str = r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}],"extra_headers":{"x-body":"1"}}"#;

fn headers(fields: &[(&str, &str)]) -> Headers {
    fields
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn call(extra: Option<Headers>) -> ChatCall {
    ChatCall {
        model: String::from("gpt-4o"),
        request: support::raw_chat_request(BODY),
        credentials: support::credentials(
            Some("https://explicit.test/v1"),
            Some("sk-explicit"),
            None,
        ),
        headers: Some(headers(&[("x-header", "h")])),
        extra_headers: extra,
        timeout: None,
        metadata: None,
        openai_system_messages_first: false,
    }
}

fn extra() -> Headers {
    headers(&[("x-header", "e"), ("x-other", "1")])
}

fn configured() -> Composition {
    let mut composition = support::composition();
    composition.globals.organization = Some(String::from("org-global"));
    composition
}

async fn sent(composition: &Composition, extra: Option<Headers>) -> Vec<RecordedRequest> {
    let answer = FixtureAnswer::new(200, support::CHAT_REPLY.as_bytes().to_vec());
    let mut logger = FixtureLogger::default();
    let _result = support::dispatch_chat(composition, call(extra), &answer, &mut logger)
        .await
        .expect("the chat dispatch");
    answer.requests()
}

// The default sends the organization and the extra headers; the experimental handler receives neither.
pub(super) async fn check_branches() {
    let mut composition = configured();
    assert!(!composition.provider.experimental_handler);
    let sdk = sent(&composition, Some(extra())).await;
    assert_eq!(sdk[0].header("openai-organization"), Some("org-global"));
    assert_eq!(sdk[0].header("x-header"), Some("e"));
    assert_eq!(sdk[0].header("x-other"), Some("1"));
    assert_eq!(sdk[0].header("content-type"), Some("application/json"));
    // the extra headers travel as HTTP headers, never inside the body
    assert!(!support::body_fields(&sdk[0].body).contains_key("extra_headers"));
    assert_eq!(sdk[0].header("x-body"), None);
    composition.provider.experimental_handler = true;
    let experimental = sent(&composition, Some(extra())).await;
    assert_eq!(experimental[0].header("openai-organization"), None);
    assert_eq!(
        experimental[0].header("authorization"),
        Some("Bearer sk-explicit")
    );
    assert_eq!(experimental[0].header("x-header"), Some("e"));
    assert_eq!(experimental[0].header("x-other"), Some("1"));
    assert!(!support::body_fields(&experimental[0].body).contains_key("extra_headers"));
}

// An empty extra map is present, so the normal branch inserts it over any extra headers the body carried.
pub(super) async fn check_empty_extra_map_overwrites() {
    let sent = sent(&configured(), Some(Headers::new())).await;
    // the caller map still reaches the wire, and the body's extra headers do not
    assert_eq!(sent[0].header("x-header"), Some("h"));
    assert_eq!(sent[0].header("x-body"), None);
}

async fn sent_body(
    composition: &Composition,
    api_base: &str,
    body: &str,
) -> IndexMap<String, JsonValue> {
    let mut streamed = call(None);
    streamed.request = support::raw_chat_request(body);
    streamed.credentials = support::credentials(Some(api_base), Some("sk-explicit"), None);
    let answer = FixtureAnswer::new(200, support::CHAT_REPLY.as_bytes().to_vec());
    let mut logger = FixtureLogger::default();
    // a stream call refuses the fixture's buffered reply, but only after the request is recorded
    let _refused = support::dispatch_chat(composition, streamed, &answer, &mut logger).await;
    support::body_fields(&answer.requests()[0].body)
}

// The SDK branch asks an OpenAI-backed base for usage; a custom base and the experimental handler send no stream_options.
pub(super) async fn check_stream_options() {
    let mut composition = configured();
    let usage: JsonValue = serde_json::from_str(r#"{"include_usage":true}"#).expect("options");
    let openai = sent_body(&composition, OPENAI_BASE, STREAM_BODY).await;
    assert_eq!(openai.get("stream_options"), Some(&usage));
    let custom = sent_body(&composition, CUSTOM_BASE, STREAM_BODY).await;
    assert!(!custom.contains_key("stream_options"));
    let buffered = sent_body(&composition, OPENAI_BASE, BODY).await;
    assert!(!buffered.contains_key("stream_options"));
    composition.provider.experimental_handler = true;
    let experimental = sent_body(&composition, OPENAI_BASE, STREAM_BODY).await;
    assert!(!experimental.contains_key("stream_options"));
    assert_eq!(experimental.get("stream"), Some(&JsonValue::Bool(true)));
}

pub(super) async fn check_all() {
    check_branches().await;
    check_empty_extra_map_overwrites().await;
    check_stream_options().await;
}
