#![cfg(test)]

use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::usage_cache::LegacyCacheValue;
use indexmap::IndexMap;

use super::support::{
    LegacyFixture, admission_token, admit, assert_rate_limit_rejection, auth, decision,
    deliver_failure, delivered_event, delivery_options, details, entries, exception,
    failure_metadata_for, fixture, flush_tasks, hashed_key, key_for, payload_for_call, read_entry,
    request, requests_for, response, set_admission_token, success_call, upstream_error,
};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::FailureReply;

fn call_wire(call_id: &str) -> String {
    format!(r#"{{"model":"gpt-test","litellm_call_id":"{call_id}"}}"#)
}

async fn admit_data(fixture: &LegacyFixture, caller_auth: &UserAPIKeyAuth, wire: &str) -> JsonMap {
    let mut data = request(wire);
    admit(&mut data, caller_auth, &fixture.limiter)
        .await
        .expect("the request admits");
    flush_tasks(&fixture.tasks).await;
    data
}

async fn admit_call(
    fixture: &LegacyFixture,
    caller_auth: &UserAPIKeyAuth,
    call_id: &str,
) -> JsonMap {
    let wire = call_wire(call_id);
    admit_data(fixture, caller_auth, &wire).await
}

async fn fail_via_callback(
    fixture: &LegacyFixture,
    request_data: &mut JsonMap,
    caller_auth: &UserAPIKeyAuth,
    error: &ProxyHookError,
) -> FailureReply {
    fixture
        .limiter
        .proxy_hook
        .post_call_failure(request_data, error, caller_auth, None)
        .await
        .expect("the failure callback runs")
}

async fn fail_logger(
    fixture: &LegacyFixture,
    error: &ProxyHookError,
    data: &JsonMap,
    hash: &str,
    call_id: &str,
) -> Arc<LoggerEvent> {
    deliver_failure(
        fixture,
        error,
        failure_metadata_for(data, hash),
        &delivery_options(call_id, &[]),
    )
    .await
}

async fn assert_slot_state(fixture: &LegacyFixture, hash: &str, requests: i64, active: usize) {
    let key = key_for(&fixture.limiter, hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, requests);
    assert_eq!(fixture.limiter.handler.admissions.active_count(), active);
}

async fn log_success(
    fixture: &LegacyFixture,
    call_id: &str,
    call_details: IndexMap<String, Json>,
    hash: &str,
    excluded_fields: &[String],
) -> bool {
    let call = success_call(
        call_details,
        decision(r#"{"object":"chat.completion","usage":{"total_tokens":0}}"#),
    );
    let event = delivered_event(
        payload_for_call(call_id, None),
        entries(&[("user_api_key", Json::Text(hash.to_owned()))]),
        &delivery_options(call_id, excluded_fields),
        fixture,
    );
    let hid_call_id = event.payload.litellm_call_id.is_none();
    fixture
        .limiter
        .success
        .async_log_success_call(Arc::new(event), call)
        .await
        .expect("the success logs");
    hid_call_id
}

async fn run_success_hook(
    fixture: &LegacyFixture,
    caller_auth: &UserAPIKeyAuth,
    data: &mut JsonMap,
) -> Result<Option<JsonValue>, ProxyHookError> {
    fixture
        .limiter
        .proxy_hook
        .post_call_success(
            data,
            Some(caller_auth),
            response(r#"{"_hidden_params":{}}"#),
        )
        .await
}

#[tokio::test]
async fn legacy_failure_logger_releases_call_without_id_when_logging_assigns_one() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&caller_auth);
    let admitted = admit_data(&fixture, &caller_auth, r#"{"model":"gpt-test"}"#).await;
    assert!(admitted.get("litellm_call_id").is_none());
    assert!(admission_token(&admitted).is_some());
    assert_slot_state(&fixture, &hash, 1, 1).await;
    let error = upstream_error("upstream failed");
    let event = fail_logger(&fixture, &error, &admitted, &hash, "assigned-call-id").await;
    assert_eq!(
        event.payload.litellm_call_id.as_deref(),
        Some("assigned-call-id")
    );
    assert_slot_state(&fixture, &hash, 0, 0).await;
    let _next = admit_data(&fixture, &caller_auth, r#"{"model":"gpt-test"}"#).await;
}

#[tokio::test]
async fn legacy_failure_callback_releases_call_without_id_when_assigning_one() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&caller_auth);
    let mut admitted = admit_data(&fixture, &caller_auth, r#"{"model":"gpt-test"}"#).await;
    assert!(admitted.get("litellm_call_id").is_none());
    let _inserted = admitted.insert(
        String::from("litellm_call_id"),
        JsonValue::String(String::from("assigned-call-id")),
    );
    let error = upstream_error("upstream failed");
    let reply = fail_via_callback(&fixture, &mut admitted, &caller_auth, &error).await;
    assert!(matches!(reply, FailureReply::Original));
    assert_slot_state(&fixture, &hash, 0, 0).await;
    let _next = admit_data(&fixture, &caller_auth, r#"{"model":"gpt-test"}"#).await;
}

#[tokio::test]
async fn legacy_failure_callback_rejected_shared_call_id_keeps_active_request() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&caller_auth);
    let active = admit_call(&fixture, &caller_auth, "shared-call").await;
    let mut refused_data = request(&call_wire("shared-call"));
    let refused = admit(&mut refused_data, &caller_auth, &fixture.limiter)
        .await
        .expect_err("the second call is refused");
    assert_rate_limit_rejection(refused.clone());
    assert!(admission_token(&refused_data).is_none());
    assert_slot_state(&fixture, &hash, 1, 1).await;
    let error = upstream_error("the refused request failed");
    let reply = fail_via_callback(&fixture, &mut refused_data, &caller_auth, &error).await;
    assert!(matches!(reply, FailureReply::Original));
    assert_slot_state(&fixture, &hash, 1, 1).await;
    let rejected_event = fail_logger(&fixture, &error, &refused_data, &hash, "shared-call").await;
    assert_eq!(
        rejected_event.payload.litellm_call_id.as_deref(),
        Some("shared-call")
    );
    assert_slot_state(&fixture, &hash, 1, 1).await;
    let _active_event = fail_logger(&fixture, &error, &active, &hash, "shared-call").await;
    assert_slot_state(&fixture, &hash, 0, 0).await;
    let _next = admit_call(&fixture, &caller_auth, "next-call").await;
}

#[tokio::test]
async fn legacy_rejected_request_cannot_forge_active_admission_token() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&caller_auth);
    let active = admit_call(&fixture, &caller_auth, "active-call").await;
    let active_token = admission_token(&active).expect("the active request carries a token");
    let mut refused_data = request(
        r#"{"model":"gpt-test","litellm_call_id":"refused-call","metadata":{"trace":"kept"}}"#,
    );
    set_admission_token(&mut refused_data, &active_token);
    let refused = admit(&mut refused_data, &caller_auth, &fixture.limiter)
        .await
        .expect_err("the second call is refused");
    assert_rate_limit_rejection(refused.clone());
    assert!(admission_token(&refused_data).is_none());
    assert_slot_state(&fixture, &hash, 1, 1).await;
    let error = upstream_error("the refused request failed");
    let reply = fail_via_callback(&fixture, &mut refused_data, &caller_auth, &error).await;
    assert!(matches!(reply, FailureReply::Original));
    assert_slot_state(&fixture, &hash, 1, 1).await;
    let _rejected_event = fail_logger(&fixture, &error, &refused_data, &hash, "refused-call").await;
    assert_slot_state(&fixture, &hash, 1, 1).await;
    let _active_event = fail_logger(&fixture, &error, &active, &hash, "active-call").await;
    assert_slot_state(&fixture, &hash, 0, 0).await;
}

#[tokio::test]
async fn legacy_failure_callback_cleans_when_failure_logger_is_skipped() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&caller_auth);
    let mut admitted = admit_call(&fixture, &caller_auth, "call-admitted").await;
    let Some(JsonValue::Object(metadata)) = admitted.get("metadata") else {
        panic!("the admitted request carries metadata");
    };
    assert!(!metadata.contains_key("user_api_key"));
    assert_slot_state(&fixture, &hash, 1, 1).await;
    let error = upstream_error("upstream failed");
    let reply = fail_via_callback(&fixture, &mut admitted, &caller_auth, &error).await;
    assert!(matches!(reply, FailureReply::Original));
    assert_slot_state(&fixture, &hash, 0, 0).await;
    let _next = admit_call(&fixture, &caller_auth, "next-call").await;
}

#[tokio::test]
async fn legacy_failure_callback_releases_global_and_key_only_once() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1"}"#);
    let hash = hashed_key(&caller_auth);
    let mut admitted = admit_data(
        &fixture,
        &caller_auth,
        r#"{"model":"gpt-test","litellm_call_id":"global-call","metadata":{"global_max_parallel_requests":2}}"#,
    )
    .await;
    assert_eq!(
        read_entry(&fixture.limiter, "global_max_parallel_requests").await,
        Some(LegacyCacheValue::Count(1))
    );
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
    let error = upstream_error("upstream failed");
    let reply = fail_via_callback(&fixture, &mut admitted, &caller_auth, &error).await;
    assert!(matches!(reply, FailureReply::Original));
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
    assert_eq!(
        read_entry(&fixture.limiter, "global_max_parallel_requests").await,
        Some(LegacyCacheValue::Count(0))
    );
    assert_eq!(fixture.limiter.handler.admissions.active_count(), 0_usize);
    let replay = fail_via_callback(&fixture, &mut admitted, &caller_auth, &error).await;
    assert!(matches!(replay, FailureReply::Original));
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
    assert_eq!(
        read_entry(&fixture.limiter, "global_max_parallel_requests").await,
        Some(LegacyCacheValue::Count(0))
    );
}

#[tokio::test]
async fn legacy_success_logger_cleans_admission_when_call_id_excluded() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&caller_auth);
    let admitted = admit_call(&fixture, &caller_auth, "call-success").await;
    assert!(admission_token(&admitted).is_some());
    let admissions = &fixture.limiter.handler.admissions;
    assert_eq!(admissions.active_count(), 1_usize);
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
    let excluded_fields = vec![String::from("litellm_call_id")];
    let logged = log_success(
        &fixture,
        "call-success",
        details(r#"{"litellm_call_id":"call-success"}"#),
        &hash,
        &excluded_fields,
    )
    .await;
    assert!(logged);
    assert_eq!(admissions.active_count(), 0_usize);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
}

#[tokio::test]
async fn legacy_success_logger_ignores_payload_call_id_without_call_details() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&caller_auth);
    let mut admitted = admit_call(&fixture, &caller_auth, "call-success").await;
    let admissions = &fixture.limiter.handler.admissions;
    assert_eq!(admissions.active_count(), 1_usize);
    assert!(!log_success(&fixture, "call-success", IndexMap::new(), &hash, &[]).await);
    assert_eq!(admissions.active_count(), 1_usize);
    let _updated = run_success_hook(&fixture, &caller_auth, &mut admitted)
        .await
        .expect("the post-call runs");
    assert_eq!(admissions.active_count(), 0_usize);
}

#[tokio::test]
async fn legacy_success_with_shared_call_id_keeps_other_admission() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":2}"#);
    let hash = hashed_key(&caller_auth);
    let mut first = admit_call(&fixture, &caller_auth, "shared-call").await;
    let second = admit_call(&fixture, &caller_auth, "shared-call").await;
    assert_slot_state(&fixture, &hash, 2, 2).await;
    let _updated = run_success_hook(&fixture, &caller_auth, &mut first)
        .await
        .expect("the post-call runs");
    assert_eq!(fixture.limiter.handler.admissions.active_count(), 1_usize);
    let excluded_fields = vec![String::from("litellm_call_id")];
    let logged = log_success(
        &fixture,
        "shared-call",
        details(r#"{"litellm_call_id":"shared-call"}"#),
        &hash,
        &excluded_fields,
    )
    .await;
    assert!(logged);
    assert_slot_state(&fixture, &hash, 1, 1).await;
    let error = upstream_error("the second request failed");
    let _failed = fail_logger(&fixture, &error, &second, &hash, "shared-call").await;
    assert_slot_state(&fixture, &hash, 0, 0).await;
}

#[tokio::test]
async fn legacy_success_hook_cleans_admission_when_settlement_errors() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let mut admitted = admit_data(&fixture, &caller_auth, r#"{"model":"gpt-test"}"#).await;
    let admissions = &fixture.limiter.handler.admissions;
    assert_eq!(admissions.active_count(), 1_usize);
    let error = fixture
        .limiter
        .proxy_hook
        .post_call_success(&mut admitted, None, response(r#"{"id":"r"}"#))
        .await
        .expect_err("the post-call needs the authenticated key");
    assert_eq!(exception(error).code, "500");
    assert_eq!(admissions.active_count(), 0_usize);
}
