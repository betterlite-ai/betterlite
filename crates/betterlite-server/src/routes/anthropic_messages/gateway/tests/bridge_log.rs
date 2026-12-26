#![cfg(test)]

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::summary_execution::completion::SummaryCall;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_logging::logging_state::events::claim_async_success_log;
use betterlite_logging::logging_state::parked_stream::{ParkedArgs, StreamCompletion};
use betterlite_logging::passthrough_stream_lifecycle::ports::StreamWork;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_prompts::arguments::json::{Json as PromptJson, Object as PromptObject};
use futures_util::StreamExt as _;

use super::super::summary_call::request_data;
use super::{
    COMPLETION, GatewayMessagesDispatch, SUMMARY_COMPLETION, answer_of, answering, chat_config,
    clock, no_interceptors, object, openai_request, summary_config, text_of,
};
use crate::api::anthropic_messages_routes::tests::support::{CALL_ID, logging_state};
use crate::app::inference::success_logging::tests::recording::{
    Logged, SeenSuccesses, record_successes,
};
use crate::messages_call::outcome::{MessagesDispatch as _, MessagesOutcome};
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::routes::tests::state_for;
use crate::state::ServerState;

const CHUNKS: &str = concat!(
    "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1730000000,\"model\":\"gpt-4o-mini\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"bridged\"},\"finish_reason\":null}]}\n\n",
    "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1730000000,\"model\":\"gpt-4o-mini\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
    "data: [DONE]\n\n"
);

// the proxy keeps the hashed key under user_api_key; a 64-digit hex value becomes the payload's user_api_key_hash
const KEY_HASH: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

// the parked completion post-call guardrails arm; the test reads the parked reply, so the closure never runs
struct Armed;

impl StreamCompletion for Armed {
    fn complete(&self, _args: ParkedArgs) -> StreamWork {
        Box::pin(async {})
    }
}

fn recorded(state: &Arc<ServerState>) -> (Arc<SeenSuccesses>, GatewayMessagesDispatch) {
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(state, &seen);
    let dispatch = GatewayMessagesDispatch::new(state, no_interceptors(), clock());
    (seen, dispatch)
}

fn bridged_request(state: &ServerState, api_base: &str, extra: &str) -> JsonMap {
    let model_id = &state.executor.deployments[0].model_id;
    openai_request(&format!(
        r#",{extra}"api_base":"{api_base}","api_key":"sk-upstream","litellm_metadata":{{"model_info":{{"id":"{model_id}"}}}}"#
    ))
}

fn response_text(logged: &Logged) -> String {
    serde_json::to_string(logged.response.as_ref().unwrap_or(&Json::Null)).unwrap()
}

async fn read_stream(outcome: MessagesOutcome, seen: &SeenSuccesses) {
    let MessagesOutcome::Stream { mut source, .. } = outcome else {
        panic!("the call answered a message");
    };
    assert!(seen.logged().is_empty(), "the stream logged before its end");
    while let Some(item) = source.items.next().await {
        item.unwrap();
    }
}

#[tokio::test]
async fn gateway_bridge_log_a_bridged_reply_logs_the_chat_response_once_under_the_request_call_id()
{
    let upstream = answering(COMPLETION);
    let api_base = format!("http://{}/v1", upstream.address);
    let state = state_for(&chat_config(&api_base));
    let (seen, dispatch) = recorded(&state);
    let logging = Arc::new(Mutex::new(logging_state()));
    let data = bridged_request(&state, &api_base, "");
    let outcome = dispatch.dispatch(data, Some(Arc::clone(&logging))).await;
    assert_eq!(text_of(&answer_of(outcome.unwrap())), Some("bridged"));
    let _sent = upstream.finish().unwrap();
    drain_tasks(&state).await;
    let logged = seen.logged();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].call_id, CALL_ID);
    let response = response_text(&logged[0]);
    assert!(
        response.contains(r#""object":"chat.completion""#),
        "{response}"
    );
    assert!(response.contains("bridged"), "{response}");
}

#[tokio::test]
async fn gateway_bridge_log_a_bridged_stream_logs_the_assembled_chat_response_at_its_end() {
    let upstream = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], CHUNKS),
        Duration::ZERO,
    )
    .unwrap();
    let api_base = format!("http://{}/v1", upstream.address);
    let state = state_for(&chat_config(&api_base));
    let (seen, dispatch) = recorded(&state);
    let logging = Arc::new(Mutex::new(logging_state()));
    let data = bridged_request(&state, &api_base, r#""stream":true,"#);
    let outcome = dispatch.dispatch(data, Some(Arc::clone(&logging))).await;
    read_stream(outcome.unwrap(), &seen).await;
    let _sent = upstream.finish().unwrap();
    drain_tasks(&state).await;
    let logged = seen.logged();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].call_id, CALL_ID);
    let response = response_text(&logged[0]);
    assert!(
        response.contains(r#""object":"chat.completion""#),
        "{response}"
    );
    assert!(response.contains("bridged"), "{response}");
}

#[tokio::test]
async fn gateway_bridge_log_an_armed_stream_parks_its_reply_and_dispatches_nothing() {
    let upstream = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], CHUNKS),
        Duration::ZERO,
    )
    .unwrap();
    let api_base = format!("http://{}/v1", upstream.address);
    let state = state_for(&chat_config(&api_base));
    let (seen, dispatch) = recorded(&state);
    let mut armed = logging_state();
    armed.parked.on_complete = Some(Arc::new(Armed));
    let logging = Arc::new(Mutex::new(armed));
    let data = bridged_request(&state, &api_base, r#""stream":true,"#);
    let outcome = dispatch.dispatch(data, Some(Arc::clone(&logging))).await;
    read_stream(outcome.unwrap(), &seen).await;
    let _sent = upstream.finish().unwrap();
    drain_tasks(&state).await;
    assert!(seen.logged().is_empty());
    let parked = logging.lock().unwrap_or_else(PoisonError::into_inner);
    let assembled = parked
        .parked
        .assembled
        .as_ref()
        .expect("the reply is parked");
    let response = serde_json::to_string(&assembled.response).unwrap();
    assert!(response.contains("bridged"), "{response}");
}

#[tokio::test]
async fn gateway_bridge_log_a_deferring_request_leaves_the_full_reply_to_the_route() {
    let upstream = answering(COMPLETION);
    let api_base = format!("http://{}/v1", upstream.address);
    let state = state_for(&chat_config(&api_base));
    let (seen, dispatch) = recorded(&state);
    let mut deferring = logging_state();
    deferring.deferred.defer_async_logging = true;
    let logging = Arc::new(Mutex::new(deferring));
    let data = bridged_request(&state, &api_base, "");
    let outcome = dispatch.dispatch(data, Some(Arc::clone(&logging))).await;
    assert_eq!(text_of(&answer_of(outcome.unwrap())), Some("bridged"));
    let _sent = upstream.finish().unwrap();
    drain_tasks(&state).await;
    assert!(seen.logged().is_empty());
    let mut left = logging.lock().unwrap_or_else(PoisonError::into_inner);
    assert!(
        claim_async_success_log(&mut left),
        "the bridge claimed the route's log"
    );
}

#[tokio::test]
async fn gateway_bridge_log_the_compaction_summary_logs_its_own_acompletion_row() {
    let main = answering(COMPLETION);
    let summary = answering(SUMMARY_COMPLETION);
    let api_base = format!("http://{}/v1", main.address);
    let summary_base = format!("http://{}/v1", summary.address);
    let state = state_for(&summary_config(&api_base, &summary_base));
    let (seen, dispatch) = recorded(&state);
    let model_id = state.executor.deployments[0].model_id.clone();
    let question = "hello world ".repeat(60_000);
    let data = object(&format!(
        r#"{{"model":"openai/gpt-4o-mini","max_tokens":16,"messages":[{{"role":"user","content":"{question}"}}],"api_base":"{api_base}","api_key":"sk-upstream","litellm_metadata":{{"user_api_key":"{KEY_HASH}","model_info":{{"id":"{model_id}"}}}},"context_management":{{"edits":[{{"type":"compact_20260112","trigger":{{"type":"input_tokens","value":50000}}}}]}}}}"#
    ));
    let logging = Arc::new(Mutex::new(logging_state()));
    let outcome = dispatch.dispatch(data, Some(Arc::clone(&logging))).await;
    let body = serde_json::to_string(&answer_of(outcome.unwrap())).unwrap();
    assert!(body.contains("condensed"), "{body}");
    let _main = main.finish().unwrap();
    let _summary = summary.finish().unwrap();
    drain_tasks(&state).await;
    let logged = seen.logged();
    assert_eq!(logged.len(), 2, "{logged:?}");
    let own = logged
        .iter()
        .find(|row| row.call_type == "acompletion")
        .expect("the summary call logs a row of its own");
    assert_ne!(own.call_id, CALL_ID);
    assert_eq!(own.key_hash.as_deref(), Some(KEY_HASH));
    assert!(response_text(own).contains("condensed"));
    let parent = logged
        .iter()
        .find(|row| row.call_id == CALL_ID)
        .expect("the bridged reply logs on the request's state");
    assert_eq!(parent.call_type, "anthropic_messages");
}

#[test]
fn gateway_bridge_log_the_summary_state_reads_every_call_kwarg() {
    let messages: Vec<PromptJson> =
        serde_json::from_str(r#"[{"role":"user","content":"summarize"}]"#).unwrap();
    let metadata: PromptObject =
        serde_json::from_str(&format!(r#"{{"user_api_key":"{KEY_HASH}"}}"#)).unwrap();
    let mut call = SummaryCall {
        model: "openai/gpt-4o-mini",
        messages: &messages,
        max_tokens: 2048,
        timeout_seconds: 120.5,
        metadata: &metadata,
        user: Some("end-user-1"),
        allowed_model_region: Some("eu"),
    };
    let data = request_data(&call).unwrap();
    assert_eq!(
        data.get("model").and_then(JsonValue::as_str),
        Some("openai/gpt-4o-mini")
    );
    assert_eq!(data.get("max_tokens"), Some(&JsonValue::from(2048_u64)));
    assert_eq!(data.get("timeout"), Some(&JsonValue::from(120.5_f64)));
    assert_eq!(
        data.get("user").and_then(JsonValue::as_str),
        Some("end-user-1")
    );
    assert_eq!(
        data.get("allowed_model_region").and_then(JsonValue::as_str),
        Some("eu")
    );
    assert!(data.contains_key("messages") && data.contains_key("litellm_metadata"));
    call.user = None;
    call.allowed_model_region = None;
    let unset = request_data(&call).unwrap();
    assert!(!unset.contains_key("user"), "{unset:?}");
    assert!(!unset.contains_key("allowed_model_region"), "{unset:?}");
}
