#![cfg(test)]

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::usage_cache::LegacyCacheValue;
use rstest::rstest;

use super::super::handler::RATE_LIMIT_REJECTION_MESSAGE;
use super::support::{
    LegacyFixture, admission_token, admit, assert_rate_limit_rejection, auth, deliver_failure,
    delivery_options, exception, failure_metadata_for, fixture, flush_tasks, hashed_key, key_for,
    read_entry, request, requests_for, run_pre_call, upstream_error,
};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::proxy_logging::adapters::limiter::error::proxy_error;

async fn admit_call(
    fixture: &LegacyFixture,
    caller_auth: &UserAPIKeyAuth,
    call_id: &str,
) -> JsonMap {
    let data = request(&format!(
        r#"{{"model":"gpt-test","litellm_call_id":"{call_id}"}}"#
    ));
    let admitted = run_pre_call(&fixture.limiter, caller_auth, &data)
        .await
        .expect("the call admits");
    flush_tasks(&fixture.tasks).await;
    admitted
}

async fn admit_global(fixture: &LegacyFixture, caller_auth: &UserAPIKeyAuth, call_id: &str) {
    let data = global_request(call_id);
    run_pre_call(&fixture.limiter, caller_auth, &data)
        .await
        .expect("the call admits under the global cap");
    flush_tasks(&fixture.tasks).await;
}

fn global_request(call_id: &str) -> JsonMap {
    let mut data = request(r#"{"model":"gpt-test","metadata":{"global_max_parallel_requests":2}}"#);
    let _previous = data.insert(
        String::from("litellm_call_id"),
        JsonValue::String(String::from(call_id)),
    );
    data
}

async fn admitted_pair(
    first_id: &str,
    second_id: &str,
) -> (
    LegacyFixture,
    UserAPIKeyAuth,
    String,
    JsonMap,
    JsonMap,
    ProxyHookError,
) {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&caller_auth);
    let first_data = request(&format!(
        r#"{{"model":"gpt-test","litellm_call_id":"{first_id}"}}"#
    ));
    let first = run_pre_call(&fixture.limiter, &caller_auth, &first_data)
        .await
        .expect("the first call admits");
    flush_tasks(&fixture.tasks).await;
    let second = request(&format!(
        r#"{{"model":"gpt-test","litellm_call_id":"{second_id}"}}"#
    ));
    let refused = run_pre_call(&fixture.limiter, &caller_auth, &second)
        .await
        .expect_err("the second call is refused");
    (fixture, caller_auth, hash, first, second, refused)
}

fn excluded(fields: &[&str]) -> Vec<String> {
    fields.iter().copied().map(str::to_owned).collect()
}

#[tokio::test]
async fn legacy_failure_logger_frees_slot_when_admitted_payload_fields_are_excluded() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&caller_auth);
    let admitted = admit_call(&fixture, &caller_auth, "call-admitted").await;
    let excluded_fields = excluded(&[
        "messages",
        "response",
        "error_str",
        "error_information",
        "litellm_call_id",
    ]);
    let error = upstream_error("upstream failed");
    let event = deliver_failure(
        &fixture,
        &error,
        failure_metadata_for(&admitted, &hash),
        &delivery_options("call-admitted", &excluded_fields),
    )
    .await;
    assert!(event.payload.error_str.is_none());
    assert!(event.payload.error_information.is_none());
    assert!(event.payload.litellm_call_id.is_none());
    assert_eq!(event.payload.id, "call-admitted");
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
    assert_eq!(fixture.limiter.handler.admissions.active_count(), 0_usize);
}

#[tokio::test]
async fn legacy_failure_logger_keeps_slot_for_rejected_call_with_excluded_payload_fields() {
    let (fixture, _auth, hash, _first, refused_data, refused) =
        admitted_pair("call-first", "call-refused").await;
    assert_rate_limit_rejection(refused.clone());
    let metadata = failure_metadata_for(&refused_data, &hash);
    let excluded_fields = excluded(&[
        "messages",
        "response",
        "error_str",
        "error_information",
        "litellm_call_id",
        "hidden_params",
    ]);
    let event = deliver_failure(
        &fixture,
        &refused,
        metadata,
        &delivery_options("call-refused", &excluded_fields),
    )
    .await;
    assert!(event.payload.error_str.is_none());
    assert!(event.payload.error_information.is_none());
    assert!(event.payload.litellm_call_id.is_none());
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
    assert_eq!(fixture.limiter.handler.admissions.active_count(), 1_usize);
}

#[tokio::test]
async fn legacy_rejected_call_leaves_admission_empty() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":0}"#);
    let data = request(r#"{"model":"gpt-test","litellm_call_id":"call-refused"}"#);
    let _refused = run_pre_call(&fixture.limiter, &caller_auth, &data)
        .await
        .expect_err("the zero limit refuses the call");
    assert_eq!(fixture.limiter.handler.admissions.active_count(), 0_usize);
}

#[tokio::test]
async fn legacy_admitted_call_keeps_admission_without_failure_callback() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let _admitted = admit_call(&fixture, &caller_auth, "call-admitted").await;
    assert_ne!(fixture.limiter.handler.admissions.active_count(), 0_usize);
    assert_eq!(fixture.limiter.handler.admissions.active_count(), 1_usize);
}

#[tokio::test]
async fn legacy_admitted_failure_with_rejection_headers_releases_only_admitted_slot() {
    let fixture = fixture();
    let first_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let second_auth = auth(r#"{"api_key":"key-2","max_parallel_requests":1}"#);
    let first_hash = hashed_key(&first_auth);
    let second_hash = hashed_key(&second_auth);
    let _first = admit_call(&fixture, &first_auth, "call-first").await;
    let refused_data = request(r#"{"model":"gpt-test","litellm_call_id":"call-refused"}"#);
    let refused = run_pre_call(&fixture.limiter, &first_auth, &refused_data)
        .await
        .expect_err("the first key refuses the second call");
    let rejection_headers = exception(refused).headers;
    let admitted_second = admit_call(&fixture, &second_auth, "call-second").await;
    let excluded_fields = excluded(&["error_str", "error_information", "litellm_call_id"]);
    let error = proxy_error(500, String::from("upstream failed"), rejection_headers);
    let event = deliver_failure(
        &fixture,
        &error,
        failure_metadata_for(&admitted_second, &second_hash),
        &delivery_options("call-second", &excluded_fields),
    )
    .await;
    assert!(event.payload.error_str.is_none());
    assert_eq!(event.payload.id, "call-second");
    let second_key = key_for(&fixture.limiter, &second_hash);
    assert_eq!(requests_for(&fixture.limiter, &second_key).await, 0);
    let first_key = key_for(&fixture.limiter, &first_hash);
    assert_eq!(requests_for(&fixture.limiter, &first_key).await, 1);
    assert_eq!(fixture.limiter.handler.admissions.active_count(), 1_usize);
}

#[rstest]
#[case::limit_message(CommonProxyErrors::MaxParallelRequestLimitReached.as_str())]
#[case::rejection_message(RATE_LIMIT_REJECTION_MESSAGE)]
#[tokio::test]
async fn legacy_failure_logger_releases_slot_for_provider_error_messages(
    #[case] message: &'static str,
) {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&caller_auth);
    let admitted = admit_call(&fixture, &caller_auth, "call-admitted").await;
    let error = upstream_error(message);
    let event = deliver_failure(
        &fixture,
        &error,
        failure_metadata_for(&admitted, &hash),
        &delivery_options("call-admitted", &[]),
    )
    .await;
    let error_str = event
        .payload
        .error_str
        .as_deref()
        .expect("the provider error keeps its message");
    assert!(error_str.contains(message));
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
    assert_eq!(fixture.limiter.handler.admissions.active_count(), 0_usize);
}

#[tokio::test]
async fn legacy_global_rejection_failure_keeps_global_and_key_counts() {
    let fixture = fixture();
    let auth = auth(r#"{"api_key":"key-1"}"#);
    let hash = hashed_key(&auth);
    admit_global(&fixture, &auth, "global-1").await;
    admit_global(&fixture, &auth, "global-2").await;
    let refused_data = global_request("global-3");
    let refused = run_pre_call(&fixture.limiter, &auth, &refused_data)
        .await
        .expect_err("the third call exceeds the global cap");
    assert_rate_limit_rejection(refused.clone());
    let metadata = failure_metadata_for(&refused_data, &hash);
    let _event = deliver_failure(
        &fixture,
        &refused,
        metadata,
        &delivery_options("global-3", &[]),
    )
    .await;
    assert_eq!(
        read_entry(&fixture.limiter, "global_max_parallel_requests").await,
        Some(LegacyCacheValue::Count(2))
    );
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 2);
    assert_eq!(fixture.limiter.handler.admissions.active_count(), 2_usize);
}

#[tokio::test]
async fn legacy_rejection_keeps_remaining_metadata_written_before_failure() {
    let fixture = fixture();
    let caller_auth = auth(
        r#"{"api_key":"key-1","metadata":{"model_tpm_limit":{"gpt-test":10}},"end_user_id":"end-user-1","end_user_rpm_limit":0}"#,
    );
    let mut data = request(r#"{"model":"gpt-test"}"#);
    let refused = admit(&mut data, &caller_auth, &fixture.limiter)
        .await
        .expect_err("the end-user limit refuses the call");
    assert_rate_limit_rejection(refused);
    let Some(JsonValue::Object(metadata)) = data.get("metadata") else {
        panic!("the rejection writes the remaining limits back");
    };
    assert_eq!(
        metadata.get("litellm-key-remaining-tokens-gpt-test"),
        Some(&JsonValue::from(10_i64))
    );
    assert_eq!(
        metadata.get("litellm-key-remaining-requests-gpt-test"),
        Some(&JsonValue::Null)
    );
    assert!(admission_token(&data).is_none());
}

#[tokio::test]
async fn legacy_rejection_leaves_request_metadata_unchanged() {
    let fixture = fixture();
    let auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let mut admitted = request(r#"{"model":"gpt-test"}"#);
    admit(&mut admitted, &auth, &fixture.limiter)
        .await
        .expect("the first call admits");
    flush_tasks(&fixture.tasks).await;
    let mut refused_data = request(
        r#"{"model":"gpt-test","metadata":{"trace":"kept"},"litellm_metadata":{"team":"kept"}}"#,
    );
    let refused = admit(&mut refused_data, &auth, &fixture.limiter)
        .await
        .expect_err("the second call is refused");
    assert_rate_limit_rejection(refused);
    let Some(JsonValue::Object(metadata)) = refused_data.get("metadata") else {
        panic!("the refused request keeps its metadata");
    };
    assert_eq!(metadata.len(), 1);
    assert_eq!(
        metadata.get("trace").and_then(JsonValue::as_str),
        Some("kept")
    );
    let Some(JsonValue::Object(nested)) = refused_data.get("litellm_metadata") else {
        panic!("the refused request keeps its litellm_metadata");
    };
    assert_eq!(nested.len(), 1);
    assert_eq!(nested.get("team").and_then(JsonValue::as_str), Some("kept"));
    assert!(admission_token(&refused_data).is_none());
}

#[tokio::test]
async fn legacy_failure_logger_keeps_slot_when_rejection_gains_call_id_during_logging() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&caller_auth);
    let _active = admit_call(&fixture, &caller_auth, "call-active").await;
    let refused_data = request(r#"{"model":"gpt-test"}"#);
    let refused = run_pre_call(&fixture.limiter, &caller_auth, &refused_data)
        .await
        .expect_err("the second call is refused");
    assert_rate_limit_rejection(refused.clone());
    let event = deliver_failure(
        &fixture,
        &refused,
        failure_metadata_for(&refused_data, &hash),
        &delivery_options("generated-call-id", &[]),
    )
    .await;
    assert_eq!(
        event.payload.litellm_call_id.as_deref(),
        Some("generated-call-id")
    );
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
    assert_eq!(fixture.limiter.handler.admissions.active_count(), 1_usize);
}

#[tokio::test]
async fn legacy_failure_logger_releases_admitted_call_despite_payload_call_id() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&caller_auth);
    let admitted = admit_call(&fixture, &caller_auth, "call-admitted").await;
    let error = upstream_error("upstream failed");
    let event = deliver_failure(
        &fixture,
        &error,
        failure_metadata_for(&admitted, &hash),
        &delivery_options("unknown-call", &[]),
    )
    .await;
    assert_eq!(event.payload.id, "unknown-call");
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
    assert_eq!(fixture.limiter.handler.admissions.active_count(), 0_usize);
}
