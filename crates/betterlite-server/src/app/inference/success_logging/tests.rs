#![cfg(test)]

pub(crate) mod guarded;
pub(crate) mod recording;
pub(crate) mod scripted;

use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::secret::Redactor;
use chrono::DateTime;
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;

use self::guarded::{Listed, guard_post_call, installed_parts};
use self::recording::{Logged, SeenSuccesses, record_successes};
use super::write_back::{metadata_snapshot, write_back_edits};
use super::{FullReply, SuccessExit, cache_hit, chat_reply};
use crate::proxy_logging::deferred_stream::post_call_guardrails_active;
use crate::proxy_logging::state::callbacks::add_guardrail_callbacks;
use crate::proxy_logging::stream_guardrails::install_stream_parts;
use crate::proxy_logging::testing::{TestProxyLogging, proxy_logging};
use crate::routes::chat::call_hooks::tests::{drain_tasks, hooked_app};
use crate::state::ServerState;

const ANSWER: &str = r#"{"id":"c1","object":"chat.completion","created":7,"model":"gpt-4o-mini","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}]}"#;
const STARTED: &str = "2026-01-01T00:00:00+00:00";
const ANSWERED: &str = "2026-01-01T00:00:05+00:00";

fn logging_state(call_id: &str) -> Arc<Mutex<LoggingState>> {
    let init = LoggingInit {
        model: "gpt-4o-mini".to_owned(),
        call_type: "acompletion".to_owned(),
        start_time: DateTime::parse_from_rfc3339(STARTED).unwrap(),
        litellm_call_id: call_id.to_owned(),
        function_id: "function-exit".to_owned(),
        messages: None,
        stream: Some(false),
        litellm_trace_id: Some("trace-exit".to_owned()),
        kwargs: IndexMap::new(),
        litellm_params: IndexMap::new(),
        callback_dynamic_params: IndexMap::new(),
        trusted_callback_vars: Vec::new(),
        standard_built_in_tools_params: IndexMap::new(),
        dynamic_callbacks: DynamicCallbacks::default(),
        applied_guardrails: None,
        request_logging: RequestLoggingFlags::default(),
        callback_policy: CallbackPolicy::default(),
    };
    let mut context = CorrelationContext::default();
    let state = LoggingState::new(
        init,
        CorrelationSetup {
            context: &mut context,
            settings: CorrelationSettings::default(),
        },
        &Redactor::new(16).unwrap(),
        || "trace-generated".to_owned(),
        || Duration::ZERO,
    )
    .unwrap();
    Arc::new(Mutex::new(state))
}

fn reply() -> FullReply {
    FullReply {
        result: SuccessResult::Chat(serde_json::from_str(ANSWER).unwrap()),
        answered_at: DateTime::parse_from_rfc3339(ANSWERED).unwrap(),
    }
}

fn response_id(logged: &Logged) -> Option<&Json> {
    let Some(Json::Object(fields)) = &logged.response else {
        return None;
    };
    fields.get("id")
}

// a booted test server whose success handler records into `seen`, and one request's logging state
struct Fixture {
    state: Arc<ServerState>,
    proxy: TestProxyLogging,
    exit: SuccessExit,
    seen: Arc<SeenSuccesses>,
    logging: Arc<Mutex<LoggingState>>,
}

async fn fixture() -> Fixture {
    let upstream = SocketAddr::from(([127, 0, 0, 1], 9));
    let (_router, state, proxy) = hooked_app("openai/gpt-4o-mini", upstream, "").await;
    let seen = Arc::new(SeenSuccesses::default());
    record_successes(&state, &seen);
    let exit = SuccessExit::for_server(&state).unwrap();
    Fixture {
        state,
        proxy,
        exit,
        seen,
        logging: logging_state("call-exit"),
    }
}

#[tokio::test]
async fn success_log_full_reply_reaches_the_logger_once_with_the_state_times() {
    let fixture = fixture().await;
    fixture.exit.log_full_reply(&fixture.logging, reply());
    drain_tasks(&fixture.state).await;
    let logged = fixture.seen.logged();
    assert_eq!(logged.len(), 1);
    assert_eq!(logged[0].call_id, "call-exit");
    assert_eq!(response_id(&logged[0]), Some(&Json::Text("c1".to_owned())));
    assert_eq!(logged[0].start_time, Decimal::from(1_767_225_600_u32));
    assert_eq!(logged[0].end_time, Decimal::from(1_767_225_605_u32));
}

#[tokio::test]
async fn success_log_second_exit_on_the_same_state_logs_nothing() {
    let fixture = fixture().await;
    fixture.exit.log_full_reply(&fixture.logging, reply());
    fixture.exit.log_full_reply(&fixture.logging, reply());
    drain_tasks(&fixture.state).await;
    assert_eq!(fixture.seen.logged().len(), 1);
}

#[tokio::test]
async fn success_log_exit_claims_the_requests_async_log() {
    let fixture = fixture().await;
    let before = fixture
        .logging
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .deferred
        .async_success_scheduled;
    fixture.exit.log_full_reply(&fixture.logging, reply());
    let after = fixture
        .logging
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .deferred
        .async_success_scheduled;
    drain_tasks(&fixture.state).await;
    assert!(!before);
    assert!(after);
}

#[rstest]
#[case::guarded_full_reply(true, false, true)]
#[case::guarded_stream(true, true, false)]
#[case::unguarded_full_reply(false, false, false)]
#[case::unguarded_stream(false, true, false)]
#[tokio::test]
async fn success_log_defers_only_a_non_streamed_request_with_a_guardrail(
    #[case] guarded: bool,
    #[case] streaming: bool,
    #[case] deferred: bool,
) {
    let fixture = fixture().await;
    guard_post_call(&fixture.proxy.logging, guarded);
    fixture
        .exit
        .defer_for_guardrails(&fixture.logging, streaming)
        .await;
    let flag = fixture
        .logging
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .deferred
        .defer_async_logging;
    assert_eq!(flag, deferred);
}

#[rstest]
#[case::guarded_hook_ok(true, true, false, 1)]
#[case::guarded_hook_raises(true, false, false, 0)]
#[case::unguarded_hook_ok(false, true, true, 1)]
#[case::unguarded_hook_raises(false, false, true, 1)]
#[tokio::test]
async fn success_log_follows_the_post_call_hook_only_when_a_guardrail_defers_it(
    #[case] guarded: bool,
    #[case] hook_ok: bool,
    #[case] logged_before_hook: bool,
    #[case] logged: usize,
) {
    let fixture = fixture().await;
    guard_post_call(&fixture.proxy.logging, guarded);
    fixture
        .exit
        .defer_for_guardrails(&fixture.logging, false)
        .await;
    let during = Arc::clone(&fixture.logging);
    let post_call = async move {
        let claimed = during
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .deferred
            .async_success_scheduled;
        if hook_ok { Ok(claimed) } else { Err(claimed) }
    };
    let answered = fixture
        .exit
        .log_around_hook(&fixture.logging, reply(), post_call)
        .await;
    let (Ok(claimed) | Err(claimed)) = answered;
    drain_tasks(&fixture.state).await;
    assert_eq!(claimed, logged_before_hook);
    assert_eq!(fixture.seen.logged().len(), logged);
}

#[rstest]
#[case::nothing_installed(false, false, false)]
#[case::parts_without_a_callback(true, false, false)]
#[case::callback_without_parts(false, true, false)]
#[case::parts_and_a_post_call_guardrail(true, true, true)]
#[tokio::test]
async fn success_log_guardrails_are_active_only_with_installed_parts_and_a_post_call_callback(
    #[case] parts: bool,
    #[case] callback: bool,
    #[case] active: bool,
) {
    let test = proxy_logging().unwrap();
    if parts {
        install_stream_parts(&test.logging, installed_parts()).unwrap();
    }
    if callback {
        add_guardrail_callbacks(&test.logging, Arc::new(Listed));
    }
    assert_eq!(post_call_guardrails_active(&test.logging).await, active);
}

#[rstest]
#[case::no_hidden_params(r#"{"id":"c1"}"#, None)]
#[case::hit(r#"{"_hidden_params":{"cache_hit":true}}"#, Some(true))]
#[case::miss(r#"{"_hidden_params":{"cache_hit":false}}"#, Some(false))]
#[case::hidden_params_without_a_verdict(r#"{"_hidden_params":{"model_id":"m"}}"#, None)]
#[case::null_verdict(r#"{"_hidden_params":{"cache_hit":null}}"#, None)]
#[case::not_an_object("[1]", None)]
fn success_log_cache_hit_comes_from_the_results_hidden_params(
    #[case] body: &str,
    #[case] expected: Option<bool>,
) {
    let result = SuccessResult::Chat(serde_json::from_str(body).unwrap());
    assert_eq!(cache_hit(&result), expected);
}

#[tokio::test]
async fn success_log_cache_hit_reaches_the_dispatch() {
    let fixture = fixture().await;
    let body = r#"{"id":"c1","object":"chat.completion","_hidden_params":{"cache_hit":true}}"#;
    let hit = FullReply {
        result: SuccessResult::Chat(serde_json::from_str(body).unwrap()),
        answered_at: DateTime::parse_from_rfc3339(ANSWERED).unwrap(),
    };
    fixture.exit.log_full_reply(&fixture.logging, hit);
    drain_tasks(&fixture.state).await;
    let state = fixture
        .logging
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    assert_eq!(
        state.model_call_details.get("cache_hit"),
        Some(&Json::Bool(true))
    );
}

#[test]
fn success_log_chat_reply_is_the_body_as_the_calls_chat_result() {
    let at = DateTime::parse_from_rfc3339(ANSWERED).unwrap();
    let answered = chat_reply(ANSWER.as_bytes(), at).unwrap();
    assert_eq!(answered.answered_at, at);
    let SuccessResult::Chat(Json::Object(fields)) = answered.result else {
        panic!("the body should be a chat result");
    };
    assert_eq!(fields.get("id"), Some(&Json::Text("c1".to_owned())));
}

#[test]
fn success_log_chat_reply_refuses_a_body_that_is_not_json() {
    let at = DateTime::parse_from_rfc3339(ANSWERED).unwrap();
    assert!(chat_reply(b"not json", at).is_err());
}

fn object(text: &str) -> JsonMap {
    serde_json::from_str(text).unwrap()
}

fn logged_metadata(logging: &Mutex<LoggingState>) -> (Option<Json>, Option<Json>) {
    let state = logging.lock().unwrap_or_else(PoisonError::into_inner);
    let top = state.litellm_params.get("metadata").cloned();
    let call = if let Some(Json::Object(params)) = state.model_call_details.get("litellm_params") {
        params.get("metadata").cloned()
    } else {
        None
    };
    (top, call)
}

#[test]
fn success_log_snapshot_keeps_only_the_metadata_buckets() {
    let data = object(r#"{"model":"m","metadata":{"a":1},"litellm_metadata":{"b":2},"user":"u"}"#);
    let kept = metadata_snapshot(&data);
    assert_eq!(
        kept,
        object(r#"{"metadata":{"a":1},"litellm_metadata":{"b":2}}"#)
    );
}

#[test]
fn success_log_write_back_copies_a_hook_edit_into_both_param_copies() {
    let logging = logging_state("call-edit");
    let held: Json = serde_json::from_str(r#"{"user":"alice","key_alias":"k"}"#).unwrap();
    let mut call_params = IndexMap::new();
    call_params.insert("metadata".to_owned(), held.clone());
    logging
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .litellm_params
        .insert("metadata".to_owned(), held);
    logging
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .model_call_details
        .insert("litellm_params".to_owned(), Json::Object(call_params));
    let before = metadata_snapshot(&object(r#"{"metadata":{"user":"alice"}}"#));
    let after = object(
        r#"{"metadata":{"user":"alice","standard_logging_guardrail_information":[{"guardrail_name":"g"}]}}"#,
    );
    write_back_edits(&logging, &before, &after);
    let expected: Json = serde_json::from_str(
        r#"{"user":"alice","key_alias":"k","standard_logging_guardrail_information":[{"guardrail_name":"g"}]}"#,
    )
    .unwrap();
    let (top, call) = logged_metadata(&logging);
    assert_eq!(top, Some(expected.clone()));
    assert_eq!(call, Some(expected));
}

#[test]
fn success_log_write_back_leaves_unedited_fields_alone() {
    let logging = logging_state("call-same");
    let held: Json = serde_json::from_str(r#"{"user":"bob"}"#).unwrap();
    logging
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .litellm_params
        .insert("metadata".to_owned(), held.clone());
    let same = object(r#"{"metadata":{"user":"alice"}}"#);
    write_back_edits(&logging, &metadata_snapshot(&same), &same);
    assert_eq!(logged_metadata(&logging).0, Some(held));
}
