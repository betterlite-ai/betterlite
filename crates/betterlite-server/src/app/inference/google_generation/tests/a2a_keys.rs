use std::collections::BTreeMap;
use std::str;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::agent_registry::AgentRegistryApi as _;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::genai::chat_call::{
    CompletionCall, CompletionExecutor as _, CompletionOutput, ForwardedFields,
};
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_prompts::arguments::json::Object;
use betterlite_provider::a2a_chat::auth::EntraResolver as _;
use betterlite_provider::oci_common::Clock;
use betterlite_provider::ollama_chat::ids::IdSource;
use betterlite_vertex::genai::session::Entry;
use chrono::{DateTime, Utc};
use futures_util::StreamExt as _;
use rstest::rstest;
use tower::ServiceExt as _;
use tracing::Level;

use super::super::agent::NoEntra;
use super::super::direct::DirectCall;
use super::{
    FakePreCall, GEMINI_ANSWER, JSON_HEADERS, LOGGING, SSE_HEADERS, configured, harness, installed,
    logging_state, plain_body, upstream,
};
use crate::app::inference::google_sdk_call::GoogleSdkCall;
use crate::messages_call::outcome::{MessagesDispatch as _, MessagesOutcome};
use crate::messages_call::{CallFailure, MessagesCallError};
use crate::shared_ports::tests::support::capture_async_logs;
use crate::state::ServerState;
use crate::stream_chunks::StreamItem;

const AGENT_PATH: &str = "/v1beta/models/a2a/support:generateContent";
const SUPPORT: &str = r#"{"agent_id":"agent-1","agent_name":"support","agent_card_params":{"url":"http://127.0.0.1:1/a2a"}}"#;
const GRANTED: &str = r#"{"user_id":"alice","object_permission":{"object_permission_id":"perm","agents":["agent-1"]}}"#;
const OTHER: &str = r#"{"user_id":"alice","object_permission":{"object_permission_id":"perm","agents":["agent-2"]}}"#;
const REFUSAL: &str = "Agent 'support' is not allowed for your key/team";
const AGENT_REPLY: &str = r#"{"jsonrpc":"2.0","id":"test-0","result":{"kind":"message","role":"agent","parts":[{"kind":"text","text":"agent-ok"}]}}"#;
const NO_CARD_PARAMS: &str = "{}";

// the pipeline hands the caller's key to the A2A gate over the shared agent registry
#[rstest]
#[case::denied(OTHER, true)]
#[case::granted(GRANTED, false)]
#[tokio::test]
async fn a2a_route_checks_the_callers_key(#[case] fields: &str, #[case] refused: bool) {
    let gemini = upstream("200 OK", &JSON_HEADERS, GEMINI_ANSWER);
    let state = installed(&gemini);
    let fixture = upstream("200 OK", &JSON_HEADERS, AGENT_REPLY);
    let registration = SUPPORT.replace("127.0.0.1:1", &fixture.address.to_string());
    let agent: AgentResponse = serde_json::from_str(&registration).unwrap();
    state.shared.agents.registry.register_agent(agent);
    let harness = harness(&state, FakePreCall::passing(LOGGING));
    let key =
        UserAPIKeyAuth::construct(AuthInput::Dict(serde_json::from_str(fields).unwrap())).unwrap();
    let request = Request::post(AGENT_PATH)
        .header("content-type", "application/json")
        .extension(key)
        .body(Body::from(plain_body("")))
        .unwrap();
    let response = harness.router.oneshot(request).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = str::from_utf8(&body).unwrap();
    if refused {
        assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
        assert!(matches!(fixture.finish(), Err(FixtureError::NoRequest)));
    } else {
        assert_eq!(status, StatusCode::OK, "{text}");
        assert!(text.contains("agent-ok"), "{text}");
        let sent = fixture.finish().unwrap();
        assert_eq!(sent.line, "POST /a2a HTTP/1.1");
        assert!(sent.body.contains("message/send"), "{}", sent.body);
        assert!(sent.body.contains("hi"), "{}", sent.body);
    }
    assert_eq!(text.contains(REFUSAL), refused, "{text}");
    assert!(matches!(gemini.finish(), Err(FixtureError::NoRequest)));
}

struct FixedIds(AtomicUsize);

impl IdSource for FixedIds {
    fn next_id(&self) -> String {
        format!("test-{}", self.0.fetch_add(1, Ordering::SeqCst))
    }
}

// a state whose registry holds the support agent with these card and litellm params, and the SDK call with counted ids
fn agent_state(card: &str, params: &str) -> (Arc<ServerState>, GoogleSdkCall) {
    let gemini = upstream("200 OK", &JSON_HEADERS, GEMINI_ANSWER);
    let state = configured(&gemini, "");
    let registration = format!(
        r#"{{"agent_id":"agent-1","agent_name":"support","agent_card_params":{card},"litellm_params":{params}}}"#
    );
    let agent: AgentResponse = serde_json::from_str(&registration).unwrap();
    state.shared.agents.registry.register_agent(agent);
    let mut call =
        GoogleSdkCall::new(&state, &BTreeMap::new(), Arc::clone(&state.executor)).unwrap();
    call.a2a.ids = Arc::new(FixedIds(AtomicUsize::new(0)));
    (state, call)
}

// route_a2a_agent_request's litellm.<route_type>(**data): the agent's url as api_base, through the route's direct dispatch
async fn bridged(
    call: GoogleSdkCall,
    entry: Entry,
    api_base: &str,
    extra: &str,
) -> Result<MessagesOutcome, MessagesCallError> {
    let direct = DirectCall {
        sdk_call: Arc::new(call),
        entry,
        logging: Arc::new(Mutex::new(Some(logging_state(LOGGING)))),
    };
    let fields = format!(r#","model":"a2a/support","api_base":"{api_base}"{extra}"#);
    let data = serde_json::from_str(&plain_body(&fields)).unwrap();
    direct.dispatch(data, None).await
}

fn agent_url(fixture: &Serving) -> String {
    format!("http://{}/a2a", fixture.address)
}

async fn streamed(outcome: MessagesOutcome) -> String {
    let MessagesOutcome::Stream { source, .. } = outcome else {
        panic!("the agent call answered no stream");
    };
    let items: Vec<_> = source.items.collect().await;
    let mut text = String::new();
    for item in items {
        let StreamItem::Bytes(bytes) = item.unwrap() else {
            panic!("a Google stream frame is not bytes");
        };
        text.push_str(str::from_utf8(&bytes).unwrap());
    }
    text
}

fn failed(outcome: Result<MessagesOutcome, MessagesCallError>) -> CallFailure {
    let Err(MessagesCallError::Call(failure)) = outcome else {
        panic!("the agent call did not fail as a call");
    };
    *failure
}

#[tokio::test]
async fn a2a_agent_call_carries_the_registry_key_and_headers_and_estimates_usage() {
    let fixture = upstream("200 OK", &JSON_HEADERS, AGENT_REPLY);
    let params = r#"{"api_key":"agent-key","headers":{"X-Team":"blue"}}"#;
    let (_state, call) = agent_state(NO_CARD_PARAMS, params);
    let outcome = bridged(call, Entry::Await, &agent_url(&fixture), "")
        .await
        .unwrap();
    let MessagesOutcome::Message { body, .. } = outcome else {
        panic!("a non-streaming agent call answered a stream");
    };
    let answer = serde_json::to_value(&body).unwrap();
    assert_eq!(
        answer["candidates"][0]["content"]["parts"][0]["text"],
        "agent-ok"
    );
    let usage = &answer["usageMetadata"];
    assert!(usage["promptTokenCount"].as_u64().unwrap() > 1, "{answer}");
    assert!(
        usage["candidatesTokenCount"].as_u64().unwrap() > 1,
        "{answer}"
    );
    let sent = fixture.finish().unwrap();
    let head = sent.head.to_ascii_lowercase();
    assert!(head.contains("authorization: bearer agent-key"), "{head}");
    assert!(head.contains("x-team: blue"), "{head}");
    let request: JsonValue = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(request["method"], "message/send");
    assert_eq!(request["params"]["configuration"]["blocking"], true);
}

#[tokio::test]
async fn a2a_streaming_agent_answers_google_stream_events_until_an_error_event() {
    let events = concat!(
        "data: {\"jsonrpc\":\"2.0\",\"id\":\"test-0\",\"result\":{\"kind\":\"message\",\"role\":\"agent\",\"parts\":[{\"kind\":\"text\",\"text\":\"streamed-ok\"}]}}\n\n",
        "data: {\"jsonrpc\":\"2.0\",\"id\":\"test-0\",\"error\":{\"code\":-32000,\"message\":\"boom\"}}\n\n",
        "data: {\"jsonrpc\":\"2.0\",\"id\":\"test-0\",\"result\":{\"kind\":\"message\",\"role\":\"agent\",\"parts\":[{\"kind\":\"text\",\"text\":\"after-error\"}]}}\n\n",
    );
    let fixture = upstream("200 OK", &SSE_HEADERS, events);
    let card = r#"{"capabilities":{"streaming":true}}"#;
    let (_state, call) = agent_state(card, "{}");
    let outcome = bridged(call, Entry::AwaitStream, &agent_url(&fixture), "")
        .await
        .unwrap();
    let text = streamed(outcome).await;
    assert!(text.contains("streamed-ok"), "{text}");
    assert!(!text.contains("after-error"), "{text}");
    assert!(!text.contains(STOP_FINISH), "{text}");
    let request: JsonValue = serde_json::from_str(&fixture.finish().unwrap().body).unwrap();
    assert_eq!(request["method"], "message/stream");
    assert!(
        request["params"].get("configuration").is_none(),
        "{request}"
    );
}

// fake_stream: a card without streaming turns the stream into message/send, answered as one stream event
#[tokio::test]
async fn a2a_agent_without_streaming_answers_a_stream_from_one_reply() {
    let fixture = upstream("200 OK", &JSON_HEADERS, AGENT_REPLY);
    let card = r#"{"capabilities":{"streaming":false}}"#;
    let (_state, call) = agent_state(card, "{}");
    let outcome = bridged(call, Entry::AwaitStream, &agent_url(&fixture), "")
        .await
        .unwrap();
    let text = streamed(outcome).await;
    assert!(text.contains("agent-ok"), "{text}");
    let request: JsonValue = serde_json::from_str(&fixture.finish().unwrap().body).unwrap();
    assert_eq!(request["method"], "message/send");
}

#[tokio::test]
async fn a2a_json_rpc_error_in_a_200_reply_is_a_failure() {
    let error = r#"{"jsonrpc":"2.0","id":"test-0","error":{"code":-32000,"message":"boom"}}"#;
    let fixture = upstream("200 OK", &JSON_HEADERS, error);
    let (_state, call) = agent_state(NO_CARD_PARAMS, "{}");
    let failure = failed(bridged(call, Entry::Await, &agent_url(&fixture), "").await);
    assert!(
        failure.message.contains("A2A error: boom"),
        "{}",
        failure.message
    );
    fixture.finish().unwrap();
}

// exception_type over the agent's own status, so a 429 stays a rate limit and a timeout is litellm.Timeout
#[rstest]
#[case::rate_limited("429 Too Many Requests", 429)]
#[case::refused("401 Unauthorized", 401)]
#[tokio::test]
async fn a2a_agent_error_status_keeps_its_class(#[case] line: &str, #[case] status: u16) {
    let fixture = upstream(line, &JSON_HEADERS, r#"{"detail":"no"}"#);
    let (_state, call) = agent_state(NO_CARD_PARAMS, "{}");
    let failure = failed(bridged(call, Entry::Await, &agent_url(&fixture), "").await);
    assert_eq!(failure.status, Some(status), "{}", failure.message);
    fixture.finish().unwrap();
}

#[tokio::test]
async fn a2a_agent_that_answers_too_late_is_a_timeout() {
    let fixture = serve(
        reply("200 OK", &JSON_HEADERS, AGENT_REPLY),
        Duration::from_secs(2),
    )
    .unwrap();
    let (_state, mut call) = agent_state(NO_CARD_PARAMS, "{}");
    call.a2a.client.limits.read_timeout = Duration::from_millis(100);
    let failure = failed(bridged(call, Entry::Await, &agent_url(&fixture), "").await);
    assert_eq!(failure.status, Some(408), "{}", failure.message);
}

#[tokio::test]
async fn a2a_agent_that_refuses_the_connection_is_a_connection_error() {
    let (_state, call) = agent_state(NO_CARD_PARAMS, "{}");
    let failure = failed(bridged(call, Entry::Await, "http://127.0.0.1:1/a2a", "").await);
    assert_ne!(failure.status, Some(408), "{}", failure.message);
    assert!(
        failure.message.contains("connection"),
        "{}",
        failure.message
    );
}

#[tokio::test]
async fn a2a_entra_agent_is_refused_by_name_without_a_call() {
    let fixture = upstream("200 OK", &JSON_HEADERS, AGENT_REPLY);
    let params = r#"{"tenant_id":"tenant","client_id":"client","client_secret":"secret"}"#;
    let (_state, call) = agent_state(NO_CARD_PARAMS, params);
    let failure = failed(bridged(call, Entry::Await, &agent_url(&fixture), "").await);
    assert!(
        failure.message.contains("mint no Entra token"),
        "{}",
        failure.message
    );
    assert!(matches!(fixture.finish(), Err(FixtureError::NoRequest)));
}

#[test]
fn no_entra_refuses_the_hop_header_too() {
    let refused = NoEntra.auth_header(&Object::new()).unwrap_err();
    assert!(
        refused.to_string().contains("mint no Entra token"),
        "{refused}"
    );
}

#[rstest]
#[case::camel("systemInstruction")]
#[case::snake("system_instruction")]
#[tokio::test]
async fn a2a_bridge_keeps_instructions_and_uses_supplied_ids(#[case] field: &str) {
    let fixture = upstream("200 OK", &JSON_HEADERS, AGENT_REPLY);
    let (_state, call) = agent_state(NO_CARD_PARAMS, "{}");
    let extra = format!(r#","{field}":{{"parts":[{{"text":"be concise"}}]}}"#);
    bridged(call, Entry::Await, &agent_url(&fixture), &extra)
        .await
        .unwrap();
    let request: JsonValue = serde_json::from_str(&fixture.finish().unwrap().body).unwrap();
    assert_eq!(request["id"], "test-0");
    let message = &request["params"]["message"];
    assert_eq!(message["messageId"], "test-1");
    assert_eq!(message["parts"][0]["text"], "system: be concise\nuser: hi");
}

const STREAMING_CARD: &str = r#"{"capabilities":{"streaming":true}}"#;
const TEXT_EVENT: &str = concat!(
    "data: {\"jsonrpc\":\"2.0\",\"id\":\"test-0\",\"result\":{\"kind\":\"message\",\"role\":\"agent\",\"parts\":[{\"kind\":\"text\",\"text\":\"streamed-ok\"}]}}",
    "\n\n"
);
const FINISHED_EVENT: &str = concat!(
    "data: {\"jsonrpc\":\"2.0\",\"result\":{\"status\":{\"state\":\"completed\"},\"parts\":[{\"kind\":\"text\",\"text\":\"agent-finished\"}]}}",
    "\n\n"
);
const AFTER_DONE: &str = concat!(
    "data: [DONE]\n\n",
    "data: {\"jsonrpc\":\"2.0\",\"id\":\"test-0\",\"result\":{\"kind\":\"message\",\"role\":\"agent\",\"parts\":[{\"kind\":\"text\",\"text\":\"after-done\"}]}}",
    "\n\n"
);
const UNTERMINATED: &str = "data: {\"jsonrpc\":\"2.0\",\"id\":\"test-0\",\"result\":{\"kind\":\"message\",\"role\":\"agent\",\"parts\":[{\"kind\":\"text\",\"text\":\"tail-ok\"}]}}";
const KEYED_ERROR: &str = concat!(
    "data: {\"jsonrpc\":\"2.0\",\"id\":\"test-0\",\"error\":{\"code\":-32000,\"message\":\"bad key sk-live-1234567890abcdef\"}}",
    "\n\n"
);
const FIXED_SECONDS: u64 = 1_700_000_000;
const STOP_FINISH: &str = r#""finishReason":"STOP""#;

// CustomStreamWrapper's finish_reason_handler: a stream that ends at [DONE] or EOF gets one stop chunk, whether or not the agent sent a finish
#[rstest]
#[case::done_marker(AFTER_DONE, "streamed-ok")]
#[case::end_of_body("", "streamed-ok")]
#[case::last_event_without_a_blank_line(UNTERMINATED, "tail-ok")]
#[case::agent_finished(FINISHED_EVENT, "agent-finished")]
#[tokio::test]
async fn a2a_stream_ends_with_exactly_one_finish(#[case] tail: &str, #[case] last: &str) {
    let events = format!("{TEXT_EVENT}{tail}");
    let fixture = upstream("200 OK", &SSE_HEADERS, &events);
    let (_state, call) = agent_state(STREAMING_CARD, "{}");
    let outcome = bridged(call, Entry::AwaitStream, &agent_url(&fixture), "")
        .await
        .unwrap();
    let text = streamed(outcome).await;
    assert!(text.contains(last), "{text}");
    assert!(!text.contains("after-done"), "{text}");
    assert_eq!(text.matches(STOP_FINISH).count(), 1, "{text}");
    fixture.finish().unwrap();
}

const DONE_FLAG_EVENT: &str = concat!(
    "data: {\"jsonrpc\":\"2.0\",\"done\":true,\"result\":{\"kind\":\"message\",\"role\":\"agent\",\"parts\":[]}}",
    "\n\n"
);
const LATE_TEXT: &str = concat!(
    "data: {\"jsonrpc\":\"2.0\",\"id\":\"test-0\",\"result\":{\"kind\":\"message\",\"role\":\"agent\",\"parts\":[{\"kind\":\"text\",\"text\":\"late-text\"}]}}",
    "\n\n"
);

// CustomStreamWrapper strips the finish from a content chunk and sends it once on an empty last chunk, stopping at the first empty chunk after it
#[rstest]
#[case::agent_finished(&[FINISHED_EVENT], &["streamed-ok", "agent-finished"])]
#[case::repeated_finish(&[FINISHED_EVENT, DONE_FLAG_EVENT, LATE_TEXT], &["streamed-ok", "agent-finished"])]
#[case::text_after_the_finish(&[FINISHED_EVENT, LATE_TEXT], &["streamed-ok", "agent-finished", "late-text"])]
#[tokio::test]
async fn a2a_stream_sends_the_finish_alone_in_its_last_frame(
    #[case] tail: &[&str],
    #[case] expected: &[&str],
) {
    let events = format!("{TEXT_EVENT}{}", tail.concat());
    let fixture = upstream("200 OK", &SSE_HEADERS, &events);
    let (_state, call) = agent_state(STREAMING_CARD, "{}");
    let outcome = bridged(call, Entry::AwaitStream, &agent_url(&fixture), "")
        .await
        .unwrap();
    let text = streamed(outcome).await;
    let frames: Vec<JsonValue> = text
        .split("\n\n")
        .filter_map(|frame| frame.strip_prefix("data: "))
        .map(|data| serde_json::from_str(data).unwrap())
        .collect();
    let texts: Vec<&str> = frames
        .iter()
        .filter_map(|frame| frame["candidates"][0]["content"]["parts"][0]["text"].as_str())
        .filter(|piece| !piece.is_empty())
        .collect();
    assert_eq!(texts, expected, "{text}");
    let (last, content) = frames.split_last().unwrap();
    assert_eq!(last["candidates"][0]["finishReason"], "STOP", "{text}");
    assert!(last["usageMetadata"].is_object(), "{text}");
    assert!(
        content.iter().all(|frame| {
            frame["candidates"][0]["finishReason"].is_null() && frame["usageMetadata"].is_null()
        }),
        "{text}"
    );
    fixture.finish().unwrap();
}

#[tokio::test]
async fn a2a_stream_error_logs_its_status_without_the_agent_text() {
    let fixture = upstream("200 OK", &SSE_HEADERS, KEYED_ERROR);
    let (_state, call) = agent_state(STREAMING_CARD, "{}");
    let (text, logs) = capture_async_logs(async {
        let outcome = bridged(call, Entry::AwaitStream, &agent_url(&fixture), "")
            .await
            .unwrap();
        streamed(outcome).await
    })
    .await;
    assert!(!text.contains(STOP_FINISH), "{text}");
    let warned: Vec<&str> = logs
        .iter()
        .filter(|line| line.level == Level::WARN)
        .map(|line| line.message.as_str())
        .collect();
    assert!(
        warned.contains(&"the A2A stream answered an error with status 500"),
        "{warned:?}"
    );
    assert!(
        logs.iter().all(|line| !line.message.contains("sk-live")),
        "{warned:?}"
    );
}

struct FixedClock;

impl Clock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000, 0).unwrap()
    }
}

fn completion_call(api_base: &str, stream: bool) -> CompletionCall {
    let request = format!(
        r#"{{"model":"a2a/support","messages":[{{"role":"user","content":"hi"}}],"stream":{stream}}}"#
    );
    let params = format!(r#"{{"api_base":"{api_base}"}}"#);
    CompletionCall {
        request: serde_json::from_str(&request).unwrap(),
        litellm_params: Some(serde_json::from_str(&params).unwrap()),
        forwarded: ForwardedFields::default(),
    }
}

#[tokio::test]
async fn a2a_reply_takes_its_created_time_from_the_clock() {
    let fixture = upstream("200 OK", &JSON_HEADERS, AGENT_REPLY);
    let (_state, mut call) = agent_state(NO_CARD_PARAMS, "{}");
    call.a2a.clock = Arc::new(FixedClock);
    let output = call
        .a2a
        .acompletion(completion_call(&agent_url(&fixture), false))
        .await
        .unwrap();
    let CompletionOutput::Response(response) = output else {
        panic!("a non-streaming agent call answered a stream");
    };
    assert_eq!(response.created, FIXED_SECONDS);
}

#[tokio::test]
async fn a2a_stream_chunks_take_their_created_time_from_the_clock() {
    let fixture = upstream("200 OK", &SSE_HEADERS, TEXT_EVENT);
    let (_state, mut call) = agent_state(STREAMING_CARD, "{}");
    call.a2a.clock = Arc::new(FixedClock);
    let output = call
        .a2a
        .acompletion(completion_call(&agent_url(&fixture), true))
        .await
        .unwrap();
    let CompletionOutput::Stream(chunks) = output else {
        panic!("a streaming agent call answered no stream");
    };
    let created: Vec<u64> = chunks.map(|piece| piece.created).collect().await;
    assert_eq!(created, [FIXED_SECONDS, FIXED_SECONDS]);
}
