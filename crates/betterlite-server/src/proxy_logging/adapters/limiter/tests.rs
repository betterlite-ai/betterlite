#![cfg(test)]

mod support;
mod support_guardrails;

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};
use std::time::{Duration, UNIX_EPOCH};

use axum::http::StatusCode;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::batch_enqueued_reserve::response::BatchResponseView;
use betterlite_core::routes::CallType;
use betterlite_error::rate_limit::{ProxyRateLimitError, ProxyRateLimitErrorInit};
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::passthrough_stream_logging::types::EndpointType;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::error::RegistryError;
use betterlite_logging::registry::identity::{Attribute, CallbackIdentity};
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::ResolutionError;
use betterlite_openai::batches::records::BatchStatus;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_rate_limit::concurrency_gauges::cache::{GaugeCache as _, GaugeCacheValue};
use betterlite_rate_limit::fail_closed::{RateLimitUnverifiableError, UNVERIFIABLE_MESSAGE};
use betterlite_rate_limit::limiter_records::CacheCounterValue;
use betterlite_rate_limit::post_call_settlement::batch_enqueued::BatchEnqueuedTokenStore;
use betterlite_rate_limit::pre_call_hook::PreCallHookError;
use betterlite_rate_limit::rate_limit_window_store::CounterCache as _;
use betterlite_rate_limit::request_stash::RequestStashSlot;
use betterlite_rate_limit::token_adjustments::store::UsageIncrements as _;
use betterlite_rate_limit::token_estimation::output_cap::CapEndpoint;
use betterlite_rate_limit::token_estimation::services::{
    GenAiTranslationRequest, ResponsesInputRequest, TokenCounterRequest,
};
use betterlite_rate_limit::windowed_admission::WindowedAdmissionError;
use betterlite_redact::structured::Payload;
use betterlite_redis::cache_primitives::pipeline_increment::IncrementOperation;
use betterlite_server_ops::hooks::rate_limit_pre_call::RateLimitPreCallError;
use indexmap::IndexMap;

use super::convert::{
    batch_response_view, cap_endpoint, decision_usage, hidden_additional_headers,
    response_has_hidden_params, response_usage, write_hidden_headers,
};
use super::error::{gate_error, proxy_error};
use super::loggers::logger_identity;
use super::shared::CLASS_NAME;
use super::stashes::RequestStashes;
use super::testing_support::fake_limiter;
use crate::api::proxy_endpoint_support::{
    DisconnectRelease as _, ParallelLimiterHook, ParallelLimiterHooks as _,
};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::{FailureReply, PreCallReturn};
use crate::guardrails::pre_call_hook::walk::ports::{PreCallMode, PreCallRequest};
use crate::proxy_logging::startup;
use crate::proxy_logging::state::{ProxyLoggingError, callbacks};
use crate::proxy_logging::testing;

include!("tests/loggers.rs");
include!("tests/lifecycle.rs");
include!("tests/convert_error.rs");

const RESPONSE_USAGE: &str =
    r#"{"usage":{"prompt_tokens":5,"completion_tokens":15,"total_tokens":20}}"#;
const COMBINED_USAGE: &str = r#"{"prompt_tokens":1,"completion_tokens":3,"total_tokens":4}"#;
const PARTIAL_USAGE: &str = r#"{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5}"#;

fn owner(slot: &RequestStashSlot) -> Option<String> {
    let stash = slot.get()?;
    let state = stash.state.lock().unwrap_or_else(PoisonError::into_inner);
    state.owner_litellm_call_id.clone()
}

fn reserved(slot: &RequestStashSlot) -> i64 {
    let stash = slot.get().expect("the slot holds a stash");
    let state = stash.state.lock().unwrap_or_else(PoisonError::into_inner);
    state.reserved_tokens
}

fn increment(ops: &[IncrementOperation], key: &str) -> (f64, Option<i64>) {
    let Some(found) = ops.iter().find(|operation| operation.key == key) else {
        panic!("the increment {key} is missing");
    };
    (found.increment_value, found.ttl)
}

fn assert_key_and_model_usage(
    ops: &[IncrementOperation],
    key: &str,
    key_delta: f64,
    model_usage: f64,
) {
    assert_eq!(
        increment(ops, &format!("{{api_key:{key}}}:tokens")),
        (key_delta, Some(60))
    );
    assert_eq!(
        increment(ops, &format!("{{model_per_key:{key}:gpt-test}}:tokens")),
        (model_usage, Some(60))
    );
}

fn nested<'value>(
    value: &'value JsonValue,
    first: &str,
    second: &str,
) -> Option<&'value JsonValue> {
    let JsonValue::Object(top) = value else {
        return None;
    };
    let Some(JsonValue::Object(hidden)) = top.get(first) else {
        return None;
    };
    hidden.get(second)
}

fn header_value<'value>(response: &'value JsonValue, name: &str) -> Option<&'value JsonValue> {
    let Some(JsonValue::Object(headers)) = nested(response, "_hidden_params", "additional_headers")
    else {
        return None;
    };
    headers.get(name)
}

fn rate_limited_error(message: &str) -> ProxyRateLimitError {
    let headers = BTreeMap::from([
        (
            String::from("retry-after"),
            Payload::String(String::from("0")),
        ),
        (
            String::from("x-ratelimit-reset"),
            Payload::String(String::from("9")),
        ),
    ]);
    ProxyRateLimitError::new(ProxyRateLimitErrorInit {
        detail: Payload::String(String::from(message)),
        headers: Some(headers),
        category: None,
        rate_limit_type: None,
        model: None,
        llm_provider: None,
    })
    .expect("the rate limit error builds")
}

fn unverifiable_error(status: u16, detail: BTreeMap<String, String>) -> PreCallHookError {
    PreCallHookError::Admission(WindowedAdmissionError::Unverifiable(
        RateLimitUnverifiableError {
            status_code: status,
            detail,
        },
    ))
}

async fn log_event(fixture: &support::LimiterFixture, success: bool, recorded: LoggerEvent) {
    let callbacks = &fixture.set.callbacks;
    let event = Arc::new(recorded);
    let answer = if success {
        callbacks.success.async_log_success_event(event).await
    } else {
        callbacks.failure.async_log_failure_event(event).await
    };
    answer.expect("the limiter event logs");
}

async fn success_hook(
    fixture: &support::LimiterFixture,
    data: &mut JsonMap,
    auth: &UserAPIKeyAuth,
    response: JsonValue,
) -> JsonValue {
    let proxy = Arc::clone(&fixture.set.callbacks.proxy_hook);
    proxy
        .post_call_success(data, Some(auth), response)
        .await
        .expect("the success hook settles")
        .expect("the success hook returns the response")
}

async fn failure_hook(
    fixture: &support::LimiterFixture,
    data: &mut JsonMap,
    auth: &UserAPIKeyAuth,
) -> FailureReply {
    let proxy = Arc::clone(&fixture.set.callbacks.proxy_hook);
    let error = ProxyHookError::Http {
        status: 500_u16,
        detail: String::from("upstream failed"),
    };
    proxy
        .post_call_failure(data, &error, auth, None)
        .await
        .expect("the failure hook settles")
}

fn usage_event(call_id: Option<&str>, response: Option<&str>, usage: Option<&str>) -> LoggerEvent {
    support::event(
        support::with_usage(support::payload(call_id), response, usage),
        IndexMap::new(),
    )
}

#[tokio::test]
async fn limiter_fixture_keeps_local_counters_and_gauges_separate() {
    let fake = fake_limiter();
    let cache = fake.cache;
    let keys = [String::from("key")];
    assert!(cache.redis_cache_kind().is_none());
    assert!(cache.batch_get_cache(&keys, true).await.is_none());
    assert!(cache.batch_get(&keys, true).await.is_none());
    let tokens = CacheCounterValue::Int(10);
    let gauge = GaugeCacheValue::Counter(CacheCounterValue::Int(2));
    cache.set_cache("key", tokens.clone(), 60, true).await;
    cache
        .set("key", gauge.clone(), Duration::from_secs(60), true)
        .await;
    assert_eq!(cache.get_cache("key", true).await, Some(tokens));
    assert_eq!(cache.get("key", true).await, Some(gauge));
    assert_eq!(
        fake.hook
            .assembly
            .clock
            .current_time()
            .duration_since(UNIX_EPOCH)
            .unwrap(),
        Duration::from_secs(1_700_000_000)
    );
}

#[tokio::test]
async fn limiter_fixture_records_both_usage_write_paths() {
    let cache = fake_limiter().cache;
    let operation = IncrementOperation {
        key: String::from("tokens"),
        increment_value: 5.0_f64,
        ttl: Some(60),
    };
    cache.increment(&operation).await;
    cache.set_local_counter("local", 3.0_f64, None).await;
    let writes = cache.increments();
    assert_eq!(writes.len(), 2_usize);
    assert_eq!(increment(&writes, "tokens"), (5.0_f64, Some(60)));
    assert_eq!(increment(&writes, "local"), (3.0_f64, None));
}

#[tokio::test]
async fn limiter_fixture_has_no_external_limits_or_reservations() {
    let fake = fake_limiter();
    let hook = fake.hook;
    assert!(hook.agents.agent_by_id("agent").is_none());
    assert!(hook.model_groups.resolve("model").is_none());
    assert!(matches!(
        hook.native.resolve("model"),
        Err(ResolutionError::MissingProvider { model }) if model == "model"
    ));
    assert!(hook.tags.resolve(&[String::from("tag")]).await.is_empty());
    assert!(
        hook.health
            .deployments_for_model("model")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(
        hook.health
            .failures_this_minute("deployment")
            .await
            .unwrap(),
        0_i64
    );
    assert!(
        fake.batch_store
            .pop_reservation("batch")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn limiter_fixture_falls_back_to_input_estimates() {
    let hook = fake_limiter().hook;
    let text = Json::Text(String::from("hello"));
    let generation = GenAiTranslationRequest {
        model: "model",
        contents: &text,
        config: None,
        system_instruction: None,
        system_instruction_snake: None,
        tools: None,
        tool_config: None,
        tool_config_snake: None,
    };
    assert!(
        hook.translation
            .translate_generate_content(&generation)
            .is_none()
    );
    let response = ResponsesInputRequest {
        input: &text,
        instructions: None,
    };
    assert!(
        hook.responses
            .transform_responses_api_input(&response)
            .is_empty()
    );
    let request = TokenCounterRequest {
        model: "model",
        messages: None,
        text: Some(&text),
        tools: None,
        tool_choice: None,
    };
    assert!(hook.input_tokens.count_tokens(&request).await.is_none());
}

#[test]
fn limiter_request_stashes_claim_reuses_and_removes_slots() {
    let stashes = RequestStashes::default();
    let empty = stashes.claim(None);
    assert!(empty.get().is_none());
    assert!(stashes.is_empty());
    let first = stashes.claim(Some("call-1"));
    assert_eq!(owner(&first).as_deref(), Some("call-1"));
    let first_stash = first.get().expect("the claim built a stash");
    let again = stashes.claim(Some("call-1"));
    let again_stash = again.get().expect("the repeated claim shares the stash");
    assert!(Arc::ptr_eq(&first_stash, &again_stash));
    let other = stashes.claim(Some("call-2"));
    let other_stash = other.get().expect("the other claim built a stash");
    assert!(!Arc::ptr_eq(&first_stash, &other_stash));
    let looked_up = stashes.slot(Some("call-1"));
    let looked_up_stash = looked_up.get().expect("slot reads the claimed entry");
    assert!(Arc::ptr_eq(&first_stash, &looked_up_stash));
    assert!(stashes.slot(Some("missing")).get().is_none());
    assert!(stashes.slot(None).get().is_none());
    assert!(stashes.remove(Some("missing")).get().is_none());
    assert!(stashes.remove(None).get().is_none());
    let removed = stashes.remove(Some("call-1"));
    let removed_stash = removed.get().expect("remove returns the stash");
    assert!(Arc::ptr_eq(&first_stash, &removed_stash));
    assert!(stashes.slot(Some("call-1")).get().is_none());
    assert!(!stashes.is_empty());
    let removed_other = stashes.remove(Some("call-2"));
    assert_eq!(owner(&removed_other).as_deref(), Some("call-2"));
    assert!(stashes.is_empty());
}

#[test]
fn limiter_request_stashes_is_empty_tracks_claimed_slots() {
    let stashes = RequestStashes::default();
    assert!(stashes.is_empty());
    let _slot = stashes.claim(Some("call-1"));
    assert!(!stashes.is_empty());
    let _removed = stashes.remove(Some("call-1"));
    assert!(stashes.is_empty());
}

#[test]
fn limiter_request_stashes_finish_success_once_both_sides_run() {
    let stashes = RequestStashes::default();
    assert!(stashes.claim(Some("call-1")).get().is_some());
    stashes.finish_success(Some("call-1"), true);
    assert!(!stashes.is_empty());
    stashes.finish_success(Some("call-1"), true);
    assert!(!stashes.is_empty());
    stashes.finish_success(Some("call-1"), false);
    assert!(stashes.is_empty());
    assert!(stashes.claim(Some("call-2")).get().is_some());
    stashes.finish_success(Some("call-2"), false);
    assert!(!stashes.is_empty());
    stashes.finish_success(Some("call-2"), false);
    assert!(!stashes.is_empty());
    stashes.finish_success(Some("call-2"), true);
    assert!(stashes.is_empty());
    stashes.finish_success(Some("missing"), true);
    stashes.finish_success(Some("missing"), false);
    stashes.finish_success(None, true);
    stashes.finish_success(None, false);
    assert!(stashes.claim(Some("call-3")).get().is_some());
    stashes.finish_success(None, true);
    stashes.finish_success(Some("call-3"), false);
    assert!(!stashes.is_empty());
    let removed = stashes.remove(Some("call-3"));
    assert_eq!(owner(&removed).as_deref(), Some("call-3"));
    assert!(stashes.is_empty());
}

#[test]
fn limiter_hook_metadata_and_logger_identities() {
    let fixture = support::limiter_fixture();
    let proxy = Arc::clone(&fixture.set.callbacks.proxy_hook);
    assert_eq!(proxy.class_name(), CLASS_NAME);
    let overrides = proxy.overrides();
    assert!(overrides.request.pre_call);
    assert!(!overrides.request.moderation);
    assert!(overrides.post_call.success);
    assert!(overrides.post_call.failure);
    assert!(!overrides.apply_guardrail);
    assert!(!overrides.filter_listed_models);
    assert!(!overrides.headers.response_headers);
    assert!(!overrides.headers.accepts_call_info);
    assert!(!overrides.streaming.chunk);
    assert!(!overrides.streaming.iterator);
    assert!(!proxy.is_base_logger());
    assert!(!proxy.enforces_request_content());
    assert!(!proxy.use_native_lifecycle_hooks());
    assert!(proxy.guardrail().is_none());
    assert_eq!(fixture.set.callbacks.success.callback_name(), CLASS_NAME);
    assert_eq!(fixture.set.callbacks.failure.callback_name(), CLASS_NAME);
    assert_eq!(
        logger_identity("success").key(),
        format!("{CLASS_NAME}-phase=success")
    );
    assert_eq!(
        logger_identity("failure").key(),
        format!("{CLASS_NAME}-phase=failure")
    );
}

#[tokio::test]
async fn limiter_pre_call_callback_edits_generic_request() {
    let fixture = support::limiter_fixture();
    let auth = support::limited_auth();
    let mut data = support::data(
        r#"{"model":"gpt-test","litellm_call_id":"call-1","messages":[{"role":"user","content":"hi"}]}"#,
    );
    let proxy = Arc::clone(&fixture.set.callbacks.proxy_hook);
    let answer = proxy
        .pre_call(&auth, &mut data, CallType::Acompletion)
        .await
        .expect("the pre-call passes");
    assert!(matches!(answer, PreCallReturn::Unchanged));
    assert_eq!(
        data.get("max_tokens").and_then(JsonValue::as_i64),
        Some(25_i64)
    );
    assert_eq!(fixture.cache.active_slots(), 1_usize);
    assert!(!fixture.set.stashes.is_empty());
}

#[tokio::test]
async fn limiter_admitted_request_slot_released_and_tpm_counted_by_success_logger() {
    let fixture = support::limiter_fixture();
    let auth = support::limited_auth();
    let mut data =
        support::data(r#"{"model":"gpt-test","litellm_call_id":"call-1","max_tokens":10}"#);
    support::admit_with_endpoint(
        &fixture,
        &auth,
        &mut data,
        CallType::Acompletion,
        EndpointType::Generic,
    )
    .await
    .expect("the request admits");
    let slot = fixture.set.stashes.slot(Some("call-1"));
    assert_eq!(reserved(&slot), 10_i64);
    assert_eq!(fixture.cache.active_slots(), 1_usize);
    fixture.cache.clear_increments();
    log_event(
        &fixture,
        true,
        usage_event(Some("call-1"), Some(RESPONSE_USAGE), None),
    )
    .await;
    assert_eq!(fixture.cache.active_slots(), 0_usize);
    let ops = fixture.cache.increments();
    assert_eq!(ops.len(), 2_usize);
    assert_key_and_model_usage(&ops, "key-1", 10.0_f64, 20.0_f64);
    assert!(!fixture.set.stashes.is_empty());
    let updated = success_hook(
        &fixture,
        &mut data,
        &auth,
        support::json_value(r#"{"id":"response-1"}"#),
    )
    .await;
    assert_eq!(updated, support::json_value(r#"{"id":"response-1"}"#));
    assert!(fixture.set.stashes.is_empty());
    assert_eq!(fixture.cache.active_slots(), 0_usize);
    assert_eq!(fixture.cache.increments().len(), 2_usize);
}

#[tokio::test]
async fn limiter_success_logger_first_then_hook_clears_stash() {
    let fixture = support::limiter_fixture();
    let auth = support::limited_auth();
    let mut data =
        support::data(r#"{"model":"gpt-test","litellm_call_id":"call-1","max_tokens":10}"#);
    support::admit_with_endpoint(
        &fixture,
        &auth,
        &mut data,
        CallType::Acompletion,
        EndpointType::Generic,
    )
    .await
    .expect("the request admits");
    log_event(
        &fixture,
        true,
        usage_event(Some("call-1"), Some(RESPONSE_USAGE), None),
    )
    .await;
    assert!(!fixture.set.stashes.is_empty());
    let _updated = success_hook(
        &fixture,
        &mut data,
        &auth,
        support::json_value(r#"{"id":"response-1"}"#),
    )
    .await;
    assert!(fixture.set.stashes.is_empty());
}

#[tokio::test]
async fn limiter_success_hook_first_then_logger_clears_stash() {
    let fixture = support::limiter_fixture();
    let auth = support::limited_auth();
    let mut data =
        support::data(r#"{"model":"gpt-test","litellm_call_id":"call-1","max_tokens":10}"#);
    support::admit_with_endpoint(
        &fixture,
        &auth,
        &mut data,
        CallType::Acompletion,
        EndpointType::Generic,
    )
    .await
    .expect("the request admits");
    let _updated = success_hook(
        &fixture,
        &mut data,
        &auth,
        support::json_value(r#"{"id":"response-1"}"#),
    )
    .await;
    assert!(!fixture.set.stashes.is_empty());
    log_event(
        &fixture,
        true,
        usage_event(Some("call-1"), Some(RESPONSE_USAGE), None),
    )
    .await;
    assert!(fixture.set.stashes.is_empty());
}

#[tokio::test]
async fn limiter_failed_call_refunds_tokens_through_failure_logger() {
    let fixture = support::limiter_fixture();
    let auth = support::limited_auth();
    let mut data =
        support::data(r#"{"model":"gpt-test","litellm_call_id":"call-1","max_tokens":10}"#);
    support::admit_with_endpoint(
        &fixture,
        &auth,
        &mut data,
        CallType::Acompletion,
        EndpointType::Generic,
    )
    .await
    .expect("the request admits");
    fixture.cache.clear_increments();
    log_event(&fixture, false, usage_event(Some("call-1"), None, None)).await;
    assert_eq!(fixture.cache.active_slots(), 0_usize);
    assert!(fixture.set.stashes.is_empty());
    let ops = fixture.cache.increments();
    assert_eq!(ops.len(), 1_usize);
    assert_eq!(
        increment(&ops, "{api_key:key-1}:tokens"),
        (-10.0_f64, Some(60))
    );
    log_event(&fixture, false, usage_event(Some("call-1"), None, None)).await;
    assert_eq!(fixture.cache.increments().len(), 1_usize);
    log_event(&fixture, false, usage_event(None, None, None)).await;
    assert_eq!(fixture.cache.increments().len(), 1_usize);
}

#[tokio::test]
async fn limiter_failure_logger_refunds_partial_usage() {
    let fixture = support::limiter_fixture();
    let auth = support::limited_auth();
    let mut data =
        support::data(r#"{"model":"gpt-test","litellm_call_id":"call-1","max_tokens":10}"#);
    support::admit_with_endpoint(
        &fixture,
        &auth,
        &mut data,
        CallType::Acompletion,
        EndpointType::Generic,
    )
    .await
    .expect("the request admits");
    fixture.cache.clear_increments();
    log_event(
        &fixture,
        false,
        usage_event(Some("call-1"), None, Some(PARTIAL_USAGE)),
    )
    .await;
    assert_eq!(fixture.cache.active_slots(), 0_usize);
    assert!(fixture.set.stashes.is_empty());
    let ops = fixture.cache.increments();
    assert_eq!(ops.len(), 1_usize);
    assert_eq!(
        increment(&ops, "{api_key:key-1}:tokens"),
        (-5.0_f64, Some(60))
    );
}

#[tokio::test]
async fn limiter_post_call_failure_hook_refunds_without_failure_logger() {
    let fixture = support::limiter_fixture();
    let auth = support::limited_auth();
    let mut data =
        support::data(r#"{"model":"gpt-test","litellm_call_id":"call-1","max_tokens":10}"#);
    support::admit_with_endpoint(
        &fixture,
        &auth,
        &mut data,
        CallType::Acompletion,
        EndpointType::Generic,
    )
    .await
    .expect("the request admits");
    fixture.cache.clear_increments();
    let reply = failure_hook(&fixture, &mut data, &auth).await;
    assert!(matches!(reply, FailureReply::Original));
    assert_eq!(fixture.cache.active_slots(), 0_usize);
    assert!(fixture.set.stashes.is_empty());
    let ops = fixture.cache.increments();
    assert_eq!(ops.len(), 1_usize);
    assert_eq!(
        increment(&ops, "{api_key:key-1}:tokens"),
        (-10.0_f64, Some(60))
    );
    log_event(&fixture, false, usage_event(Some("call-1"), None, None)).await;
    assert_eq!(fixture.cache.increments().len(), 1_usize);
}

#[tokio::test]
async fn limiter_post_call_failure_hook_uses_combined_usage_object() {
    let fixture = support::limiter_fixture();
    let auth = support::limited_auth();
    let mut data = support::data(
        r#"{"model":"gpt-test","litellm_call_id":"call-1","max_tokens":10,"combined_usage_object":{"prompt_tokens":2,"completion_tokens":3,"total_tokens":5}}"#,
    );
    support::admit_with_endpoint(
        &fixture,
        &auth,
        &mut data,
        CallType::Acompletion,
        EndpointType::Generic,
    )
    .await
    .expect("the request admits");
    fixture.cache.clear_increments();
    let _reply = failure_hook(&fixture, &mut data, &auth).await;
    assert!(fixture.set.stashes.is_empty());
    let ops = fixture.cache.increments();
    assert_eq!(ops.len(), 1_usize);
    assert_eq!(
        increment(&ops, "{api_key:key-1}:tokens"),
        (-5.0_f64, Some(60))
    );
}

#[tokio::test]
async fn limiter_two_concurrent_requests_keep_separate_stashes() {
    let fixture = support::limiter_fixture();
    let first_auth = support::key_auth("key-1");
    let second_auth = support::key_auth("key-2");
    let mut first =
        support::data(r#"{"model":"gpt-test","litellm_call_id":"call-1","max_tokens":10}"#);
    let mut second =
        support::data(r#"{"model":"gpt-test","litellm_call_id":"call-2","max_tokens":20}"#);
    support::admit_with_endpoint(
        &fixture,
        &first_auth,
        &mut first,
        CallType::Acompletion,
        EndpointType::Generic,
    )
    .await
    .expect("the first request admits");
    support::admit_with_endpoint(
        &fixture,
        &second_auth,
        &mut second,
        CallType::Acompletion,
        EndpointType::Generic,
    )
    .await
    .expect("the second request admits");
    assert_eq!(fixture.cache.active_slots(), 2_usize);
    assert_eq!(reserved(&fixture.set.stashes.slot(Some("call-1"))), 10_i64);
    assert_eq!(reserved(&fixture.set.stashes.slot(Some("call-2"))), 20_i64);
    fixture.cache.clear_increments();
    let mut payload = support::payload(Some("call-1"));
    payload.metadata.user_api_key_hash = Some(String::from("key-1"));
    log_event(
        &fixture,
        true,
        support::event(
            support::with_usage(payload, Some(RESPONSE_USAGE), None),
            IndexMap::new(),
        ),
    )
    .await;
    assert_eq!(fixture.cache.active_slots(), 1_usize);
    assert!(fixture.set.stashes.slot(Some("call-2")).get().is_some());
    let ops = fixture.cache.increments();
    assert_eq!(ops.len(), 2_usize);
    assert_key_and_model_usage(&ops, "key-1", 10.0_f64, 20.0_f64);
    let _updated = success_hook(
        &fixture,
        &mut first,
        &first_auth,
        support::json_value(r#"{"id":"response-1"}"#),
    )
    .await;
    assert!(fixture.set.stashes.slot(Some("call-1")).get().is_none());
    assert!(fixture.set.stashes.slot(Some("call-2")).get().is_some());
    fixture.cache.clear_increments();
    let mut payload = support::payload(Some("call-2"));
    payload.metadata.user_api_key_hash = Some(String::from("key-2"));
    log_event(&fixture, false, support::event(payload, IndexMap::new())).await;
    assert_eq!(fixture.cache.active_slots(), 0_usize);
    assert!(fixture.set.stashes.is_empty());
    let ops = fixture.cache.increments();
    assert_eq!(ops.len(), 1_usize);
    assert_eq!(
        increment(&ops, "{api_key:key-2}:tokens"),
        (-20.0_f64, Some(60))
    );
}

#[tokio::test]
async fn limiter_disconnect_releases_only_named_call_id() {
    let fixture = support::limiter_fixture();
    let auth = support::limited_auth();
    let mut first =
        support::data(r#"{"model":"gpt-test","litellm_call_id":"call-1","max_tokens":10}"#);
    let mut second =
        support::data(r#"{"model":"gpt-test","litellm_call_id":"call-2","max_tokens":10}"#);
    support::admit_with_endpoint(
        &fixture,
        &auth,
        &mut first,
        CallType::Acompletion,
        EndpointType::Generic,
    )
    .await
    .expect("the first request admits");
    support::admit_with_endpoint(
        &fixture,
        &auth,
        &mut second,
        CallType::Acompletion,
        EndpointType::Generic,
    )
    .await
    .expect("the second request admits");
    assert_eq!(fixture.cache.active_slots(), 2_usize);
    fixture
        .set
        .callbacks
        .release
        .release_on_disconnect(&auth, Some("call-1"))
        .await
        .expect("the named call releases");
    assert_eq!(fixture.cache.active_slots(), 1_usize);
    assert!(fixture.set.stashes.slot(Some("call-1")).get().is_none());
    assert!(fixture.set.stashes.slot(Some("call-2")).get().is_some());
    fixture
        .set
        .callbacks
        .release
        .release_on_disconnect(&auth, None)
        .await
        .expect("a missing call id releases nothing");
    fixture
        .set
        .callbacks
        .release
        .release_on_disconnect(&auth, Some("missing"))
        .await
        .expect("an unknown call id releases nothing");
    assert_eq!(fixture.cache.active_slots(), 1_usize);
    fixture
        .set
        .callbacks
        .release
        .release_on_disconnect(&auth, Some("call-2"))
        .await
        .expect("the second call releases");
    assert_eq!(fixture.cache.active_slots(), 0_usize);
    assert!(fixture.set.stashes.is_empty());
    fixture
        .set
        .callbacks
        .release
        .release_on_disconnect(&auth, Some("call-1"))
        .await
        .expect("a repeated disconnect is a no-op");
    assert_eq!(fixture.cache.active_slots(), 0_usize);
    assert!(fixture.set.stashes.is_empty());
}

#[tokio::test]
async fn limiter_pre_call_rejection_clears_stash() {
    let fixture = support::limiter_fixture();
    let auth = support::auth(r#"{"api_key":"key-1","rpm_limit":0,"tpm_limit":100}"#);
    let mut data =
        support::data(r#"{"model":"gpt-test","litellm_call_id":"call-1","max_tokens":10}"#);
    let error = support::admit_with_endpoint(
        &fixture,
        &auth,
        &mut data,
        CallType::Acompletion,
        EndpointType::Generic,
    )
    .await
    .expect_err("the zero rpm limit rejects the request");
    let exception = support::proxy_exception(error);
    assert_eq!(exception.code, "429");
    assert_eq!(exception.error_type, "rate_limit_error");
    assert!(fixture.set.stashes.is_empty());
}

#[tokio::test]
async fn limiter_batch_call_without_batch_limiter_clears_stash() {
    let fixture = support::limiter_fixture();
    let auth = support::limited_auth();
    let mut data =
        support::data(r#"{"model":"gpt-test","litellm_call_id":"call-1","max_tokens":10}"#);
    let error = support::admit_with_endpoint(
        &fixture,
        &auth,
        &mut data,
        CallType::AcreateBatch,
        EndpointType::Generic,
    )
    .await
    .expect_err("the batch call has no batch limiter");
    let exception = support::proxy_exception(error);
    assert_eq!(
        exception.message,
        "the batch rate limiter is not registered for AcreateBatch"
    );
    assert_eq!(exception.code, "503");
    assert!(fixture.set.stashes.is_empty());
}
