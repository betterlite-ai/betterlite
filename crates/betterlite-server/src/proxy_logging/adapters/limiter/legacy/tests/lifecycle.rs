#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::responses_poll_state::record::{PollMetadata, queued_response};
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::usage_cache::LegacyCacheValue;
use indexmap::IndexMap;

use super::super::admissions::MAX_RECEIPTS;
use super::super::handler::RATE_LIMIT_REJECTION_MESSAGE;
use super::support::{
    LegacyFixture, admission_token, admit, assert_rate_limit_rejection, auth, decision,
    deliver_failure, delivered_event, delivery_options, details, entries, exception,
    failure_metadata_for, fixture, flush_tasks, hashed_key, key_for, payload_for_call, read_entry,
    request, requests_for, response, run_pre_call, run_pre_call_with_callbacks,
    set_admission_token, success_call, upstream_error,
};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::callback_caps::traits::FailureReply;
use crate::proxy_logging::adapters::limiter::error::proxy_error;
use crate::proxy_logging::adapters::limiter::support_guardrails::rejecting_guardrail;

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

async fn admit_many_parallel(
    fixture: &LegacyFixture,
    caller_auth: &UserAPIKeyAuth,
    count: usize,
) -> Vec<JsonMap> {
    let mut admitted = Vec::with_capacity(count);
    for index in 0..count {
        let wire = call_wire(&format!("parallel-{index}"));
        let data = request(&wire);
        let result = run_pre_call(&fixture.limiter, caller_auth, &data)
            .await
            .expect("the call admits under the parallel cap");
        flush_tasks(&fixture.tasks).await;
        admitted.push(result);
    }
    admitted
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
    let refusal = refused.clone();
    let reply = fail_via_callback(&fixture, &mut refused_data, &caller_auth, &refusal).await;
    assert!(matches!(reply, FailureReply::Original));
    assert_slot_state(&fixture, &hash, 1, 1).await;
    let rejected_event = fail_logger(&fixture, &refusal, &refused_data, &hash, "shared-call").await;
    assert_eq!(
        rejected_event.payload.litellm_call_id.as_deref(),
        Some("shared-call")
    );
    assert_slot_state(&fixture, &hash, 1, 1).await;
    let error = upstream_error("upstream failed");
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
    let mut held = request(
        r#"{"model":"gpt-test","litellm_call_id":"active-call","metadata":{"trace":"kept"}}"#,
    );
    set_admission_token(&mut held, &active_token);
    let refused = run_pre_call(&fixture.limiter, &caller_auth, &held)
        .await
        .expect_err("the second call is refused");
    assert_rate_limit_rejection(refused.clone());
    assert_eq!(
        admission_token(&held).as_deref(),
        Some(active_token.as_str())
    );
    assert_slot_state(&fixture, &hash, 1, 1).await;
    let refusal = refused.clone();
    let reply = fail_via_callback(&fixture, &mut held, &caller_auth, &refusal).await;
    assert!(matches!(reply, FailureReply::Original));
    assert_slot_state(&fixture, &hash, 1, 1).await;
    let _rejected_event = fail_logger(&fixture, &refusal, &held, &hash, "active-call").await;
    assert_slot_state(&fixture, &hash, 1, 1).await;
    let error = upstream_error("upstream failed");
    let _active_event = fail_logger(&fixture, &error, &active, &hash, "active-call").await;
    assert_slot_state(&fixture, &hash, 0, 0).await;
}

#[tokio::test]
async fn legacy_failure_callback_releases_provider_errors_with_limit_signals() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&caller_auth);
    let mut first = admit_call(&fixture, &caller_auth, "provider-429").await;
    let wrong_code = proxy_error(429, String::from("provider throttled"), BTreeMap::new());
    let reply = fail_via_callback(&fixture, &mut first, &caller_auth, &wrong_code).await;
    assert!(matches!(reply, FailureReply::Original));
    assert_slot_state(&fixture, &hash, 0, 0).await;
    let mut second = admit_call(&fixture, &caller_auth, "provider-message").await;
    let wrong_message = proxy_error(
        500,
        String::from(RATE_LIMIT_REJECTION_MESSAGE),
        BTreeMap::new(),
    );
    let reply = fail_via_callback(&fixture, &mut second, &caller_auth, &wrong_message).await;
    assert!(matches!(reply, FailureReply::Original));
    assert_slot_state(&fixture, &hash, 0, 0).await;
}

#[tokio::test]
async fn legacy_failure_callback_cleans_when_failure_logger_is_skipped() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&caller_auth);
    let mut admitted = admit_call(&fixture, &caller_auth, "call-admitted").await;
    assert!(admitted.get("metadata").is_none());
    assert!(admission_token(&admitted).is_some());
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
    let second_failure = fail_via_callback(&fixture, &mut admitted, &caller_auth, &error).await;
    assert!(matches!(second_failure, FailureReply::Original));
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

#[tokio::test]
async fn legacy_guardrail_rejection_after_admission_releases_slot_for_next_call() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&caller_auth);
    let callbacks = [
        Arc::clone(&fixture.limiter.proxy_hook),
        rejecting_guardrail(),
    ];
    let first = request(r#"{"model":"gpt-test","litellm_call_id":"guarded-first"}"#);
    let error = run_pre_call_with_callbacks(&caller_auth, &first, &callbacks)
        .await
        .expect_err("the guardrail rejects the admitted request");
    flush_tasks(&fixture.tasks).await;
    assert_slot_state(&fixture, &hash, 1, 1).await;
    let mut held = first.clone();
    assert!(admission_token(&held).is_none());
    let reply = fail_via_callback(&fixture, &mut held, &caller_auth, &error).await;
    assert!(matches!(reply, FailureReply::Original));
    assert_slot_state(&fixture, &hash, 0, 0).await;
    let second = request(r#"{"model":"gpt-test","litellm_call_id":"guarded-second"}"#);
    let logger_error = run_pre_call_with_callbacks(&caller_auth, &second, &callbacks)
        .await
        .expect_err("the guardrail rejects the second admitted request");
    flush_tasks(&fixture.tasks).await;
    assert_slot_state(&fixture, &hash, 1, 1).await;
    let _event = deliver_failure(
        &fixture,
        &logger_error,
        failure_metadata_for(&second, &hash),
        &delivery_options("guarded-second", &[]),
    )
    .await;
    assert_slot_state(&fixture, &hash, 0, 0).await;
    let _next = admit_call(&fixture, &caller_auth, "after-guardrail").await;
    assert_slot_state(&fixture, &hash, 1, 1).await;
}

#[tokio::test]
async fn legacy_guardrail_rejection_with_forged_token_releases_admitted_slot() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":2}"#);
    let hash = hashed_key(&caller_auth);
    let active = admit_call(&fixture, &caller_auth, "active-call").await;
    let callbacks = [
        Arc::clone(&fixture.limiter.proxy_hook),
        rejecting_guardrail(),
    ];
    let mut held = request(r#"{"model":"gpt-test","litellm_call_id":"guarded-call"}"#);
    set_admission_token(&mut held, "forged-token");
    let error = run_pre_call_with_callbacks(&caller_auth, &held, &callbacks)
        .await
        .expect_err("the guardrail rejects the admitted request");
    flush_tasks(&fixture.tasks).await;
    assert_slot_state(&fixture, &hash, 2, 2).await;
    let reply = fail_via_callback(&fixture, &mut held, &caller_auth, &error).await;
    assert!(matches!(reply, FailureReply::Original));
    assert_slot_state(&fixture, &hash, 1, 1).await;
    let error = upstream_error("active failed");
    let _active_event = fail_logger(&fixture, &error, &active, &hash, "active-call").await;
    assert_slot_state(&fixture, &hash, 0, 0).await;
}

#[tokio::test]
async fn legacy_oldest_admission_release_after_more_than_1024_running_calls() {
    let fixture = fixture();
    let limit = MAX_RECEIPTS.saturating_add(1_usize);
    let caller_auth = auth(&format!(
        r#"{{"api_key":"key-1","max_parallel_requests":{limit}}}"#
    ));
    let hash = hashed_key(&caller_auth);
    let admitted = admit_many_parallel(&fixture, &caller_auth, limit).await;
    let key = key_for(&fixture.limiter, &hash);
    let limit_count = i64::try_from(limit).expect("the parallel limit fits in i64");
    let remaining_count = i64::try_from(MAX_RECEIPTS).expect("the receipt cap fits in i64");
    assert_eq!(fixture.limiter.handler.admissions.active_count(), limit);
    assert_eq!(requests_for(&fixture.limiter, &key).await, limit_count);
    let mut oldest = admitted
        .first()
        .expect("the oldest admitted request exists")
        .clone();
    let error = upstream_error("upstream failed");
    let reply = fail_via_callback(&fixture, &mut oldest, &caller_auth, &error).await;
    assert!(matches!(reply, FailureReply::Original));
    assert_eq!(
        fixture.limiter.handler.admissions.active_count(),
        MAX_RECEIPTS
    );
    assert_eq!(requests_for(&fixture.limiter, &key).await, remaining_count);
    let _next = admit_call(&fixture, &caller_auth, "after-oldest").await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, limit_count);
}

#[tokio::test]
async fn legacy_failure_callback_uses_admitted_identity_over_caller_metadata() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&caller_auth);
    let mut data = request(
        r#"{"model":"gpt-test","litellm_call_id":"responses-call","metadata":{"user_api_key":"caller-forged"},"litellm_metadata":{"user_api_key":"litellm-forged"}}"#,
    );
    let mut held = data.clone();
    admit(&mut data, &caller_auth, &fixture.limiter)
        .await
        .expect("the responses call admits");
    flush_tasks(&fixture.tasks).await;
    assert!(admission_token(&held).is_none());
    let key = key_for(&fixture.limiter, &hash);
    let caller_key = key_for(&fixture.limiter, "caller-forged");
    let litellm_key = key_for(&fixture.limiter, "litellm-forged");
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
    assert_eq!(read_entry(&fixture.limiter, &caller_key).await, None);
    assert_eq!(read_entry(&fixture.limiter, &litellm_key).await, None);
    let error = upstream_error("upstream failed");
    let reply = fail_via_callback(&fixture, &mut held, &caller_auth, &error).await;
    assert!(matches!(reply, FailureReply::Original));
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
    assert_eq!(read_entry(&fixture.limiter, &caller_key).await, None);
    assert_eq!(read_entry(&fixture.limiter, &litellm_key).await, None);
    assert_eq!(fixture.limiter.handler.admissions.active_count(), 0_usize);
    let _next = admit_call(&fixture, &caller_auth, "next-call").await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
    assert!(admission_token(&held).is_none());
}

#[tokio::test]
async fn legacy_responses_admission_keeps_caller_metadata_out_of_queued_response() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let mut data = request(
        r#"{"model":"gpt-test","litellm_call_id":"responses-queued","metadata":{"safety_identifier":"user-1","trace":"caller"},"litellm_metadata":{"team":"caller-team"}}"#,
    );
    admit(&mut data, &caller_auth, &fixture.limiter)
        .await
        .expect("the queued responses call admits");
    flush_tasks(&fixture.tasks).await;
    let token = admission_token(&data).expect("the private request token is kept");
    let Some(JsonValue::Object(metadata)) = data.get("metadata") else {
        panic!("the admitted request keeps metadata");
    };
    let expected = request(r#"{"safety_identifier":"user-1","trace":"caller"}"#);
    assert_eq!(metadata, &expected);
    let Some(JsonValue::Object(litellm_metadata)) = data.get("litellm_metadata") else {
        panic!("the admitted request keeps litellm_metadata");
    };
    assert_eq!(litellm_metadata.len(), 1_usize);
    assert_eq!(
        litellm_metadata.get("team"),
        Some(&JsonValue::from("caller-team"))
    );
    let poll_metadata: PollMetadata =
        transcode(&JsonValue::Object(metadata.clone())).expect("the polling metadata transcodes");
    let queued = queued_response("poll-queued", 0_i64, Some(&poll_metadata));
    let queued_wire = serde_json::to_string(&queued).expect("the queued response serializes");
    let queued_value: JsonValue =
        serde_json::from_str(&queued_wire).expect("the queued response parses");
    let Some(JsonValue::Object(queued_metadata)) = queued_value.get("metadata") else {
        panic!("the queued response carries the caller metadata");
    };
    assert_eq!(queued_metadata, &expected);
    assert!(!queued_wire.contains(token.as_str()));
    assert!(!queued_wire.contains("_litellm_legacy_parallel_admission"));
}
