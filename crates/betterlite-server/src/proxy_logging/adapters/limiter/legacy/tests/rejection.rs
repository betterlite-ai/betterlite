#![cfg(test)]

use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::logging_failure::request_redaction::RequestRedaction;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::usage_cache::LegacyCacheValue;
use futures_util::StreamExt as _;
use futures_util::stream;

use super::super::handler::RATE_LIMIT_REJECTION_MESSAGE;
use super::support::{
    FailureOptions, LegacyFixture, admit, assert_rate_limit_rejection, auth, deliver_event,
    deliver_failure, delivered_event, delivery_options, error_information, exception,
    failure_metadata_for, failure_payload, fixture, flush_tasks, hashed_key, key_for, payload,
    read_entry, request, requests_for, run_pre_call, upstream_error, upstream_error_with_headers,
};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::proxy_logging::adapters::limiter::error::proxy_error;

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
    let first = request(&format!(
        r#"{{"model":"gpt-test","litellm_call_id":"{first_id}"}}"#
    ));
    let _admitted = run_pre_call(&fixture.limiter, &caller_auth, &first)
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

async fn rejected_call(
    fixture: &LegacyFixture,
    caller_auth: &UserAPIKeyAuth,
    call_id: &str,
) -> (JsonMap, ProxyHookError) {
    let data = request(&format!(
        r#"{{"model":"gpt-test","litellm_call_id":"{call_id}"}}"#
    ));
    let refused = run_pre_call(&fixture.limiter, caller_auth, &data)
        .await
        .expect_err("the call is refused");
    (data, refused)
}

async fn deliver_rejection(
    fixture: &LegacyFixture,
    error: &ProxyHookError,
    data: &JsonMap,
    call_id: &str,
    hash: &str,
) {
    let _event = deliver_failure(
        fixture,
        error,
        failure_metadata_for(data, hash),
        &delivery_options(call_id, &[]),
    )
    .await;
}

fn assert_provider_metadata_preserved(admitted: &JsonMap) {
    let Some(JsonValue::Object(metadata)) = admitted.get("metadata") else {
        panic!("the admitted request keeps its metadata");
    };
    assert_eq!(
        metadata
            .get("litellm_legacy_limiter_rejected")
            .and_then(JsonValue::as_str),
        Some("provider-value")
    );
    assert_eq!(
        metadata.get("trace").and_then(JsonValue::as_str),
        Some("kept")
    );
    let Some(JsonValue::Object(nested)) = admitted.get("litellm_metadata") else {
        panic!("the admitted request keeps its litellm_metadata");
    };
    assert_eq!(
        nested
            .get("litellm_legacy_limiter_rejected")
            .and_then(JsonValue::as_str),
        Some("provider-nested")
    );
}

fn excluded(fields: &[&str]) -> Vec<String> {
    fields.iter().copied().map(str::to_owned).collect()
}

async fn refuse_more(fixture: &LegacyFixture, caller: &UserAPIKeyAuth, count: u32) {
    let limiter = &fixture.limiter;
    stream::iter(0..count)
        .for_each(|index| async move {
            let mut newer = request(r#"{"model":"gpt-test"}"#);
            let _previous = newer.insert(
                String::from("litellm_call_id"),
                JsonValue::String(format!("call-new-{index}")),
            );
            run_pre_call(limiter, caller, &newer)
                .await
                .expect_err("each newer call is refused");
        })
        .await;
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
}

#[tokio::test]
async fn legacy_failure_logger_keeps_slot_for_rejected_call_with_message_redaction() {
    let (fixture, _auth, hash, _first, refused_data, refused) =
        admitted_pair("call-first", "call-refused").await;
    let metadata = failure_metadata_for(&refused_data, &hash);
    let options = FailureOptions {
        call_id: "call-refused",
        excluded_fields: &[],
        redaction: RequestRedaction::Redact,
    };
    let _event = deliver_failure(&fixture, &refused, metadata, &options).await;
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
}

#[tokio::test]
async fn legacy_failure_logger_keeps_slot_for_rejected_call_with_populated_error_str() {
    let (fixture, _auth, hash, _first, refused_data, refused) =
        admitted_pair("call-first", "call-refused").await;
    let metadata = failure_metadata_for(&refused_data, &hash);
    let excluded_fields = excluded(&["error_information", "litellm_call_id"]);
    let options = delivery_options("call-refused", &excluded_fields);
    let payload = failure_payload(&refused, options.call_id);
    let event = Arc::new(delivered_event(payload, metadata, &options, &fixture));
    let error_str = event
        .payload
        .error_str
        .as_deref()
        .expect("the failure payload keeps error_str");
    assert!(error_str.contains(RATE_LIMIT_REJECTION_MESSAGE));
    assert!(event.payload.error_information.is_none());
    assert!(event.payload.litellm_call_id.is_none());
    deliver_event(&fixture, event).await;
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
}

#[tokio::test]
async fn legacy_failure_logger_releases_slot_when_provider_error_overwrites_rejection_message() {
    let (fixture, _auth, hash, _first, refused_data, refused) =
        admitted_pair("call-first", "call-refused").await;
    let metadata = failure_metadata_for(&refused_data, &hash);
    let rejection_options = delivery_options("call-refused", &[]);
    let rejection_payload = failure_payload(&refused, rejection_options.call_id);
    let rejection_event = Arc::new(delivered_event(
        rejection_payload,
        metadata.clone(),
        &rejection_options,
        &fixture,
    ));
    let mut failed_payload = payload(None, Some("upstream failed"));
    failed_payload.hidden_params = rejection_event.payload.hidden_params.clone();
    let error_str = failed_payload
        .error_str
        .as_deref()
        .expect("error_str is populated");
    assert!(error_str.contains("upstream failed"));
    let failed_event = Arc::new(delivered_event(
        failed_payload,
        metadata,
        &delivery_options("call-refused", &[]),
        &fixture,
    ));
    deliver_event(&fixture, failed_event).await;
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
}

#[tokio::test]
async fn legacy_failure_logger_keeps_slot_for_rejected_call_with_only_error_information() {
    let (fixture, _auth, hash, _first, refused_data, refused) =
        admitted_pair("call-first", "call-refused").await;
    let metadata = failure_metadata_for(&refused_data, &hash);
    let excluded_fields = excluded(&["error_str", "litellm_call_id", "messages", "response"]);
    let event = deliver_failure(
        &fixture,
        &refused,
        metadata,
        &delivery_options("call-refused", &excluded_fields),
    )
    .await;
    assert!(event.payload.error_str.is_none());
    assert!(event.payload.error_information.is_some());
    assert!(event.payload.litellm_call_id.is_none());
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
}

#[tokio::test]
async fn legacy_failure_logger_frees_slot_when_admitted_payload_fields_are_excluded() {
    let fixture = fixture();
    let auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&auth);
    let data = request(r#"{"model":"gpt-test","litellm_call_id":"call-admitted"}"#);
    let admitted = run_pre_call(&fixture.limiter, &auth, &data)
        .await
        .expect("the first call admits");
    flush_tasks(&fixture.tasks).await;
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
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
}

#[tokio::test]
async fn legacy_failure_logger_frees_slot_when_provider_error_uses_rejection_header() {
    let fixture = fixture();
    let auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&auth);
    let data = request(r#"{"model":"gpt-test","litellm_call_id":"call-admitted"}"#);
    let admitted = run_pre_call(&fixture.limiter, &auth, &data)
        .await
        .expect("the call admits");
    flush_tasks(&fixture.tasks).await;
    let error = upstream_error_with_headers(&[
        ("x-betterlite-legacy-limiter-rejected", "1"),
        ("x-upstream-trace", "1"),
    ]);
    let event = deliver_failure(
        &fixture,
        &error,
        failure_metadata_for(&admitted, &hash),
        &delivery_options("call-admitted", &[]),
    )
    .await;
    let headers = event
        .payload
        .hidden_params
        .additional_headers
        .as_ref()
        .expect("the failure payload keeps its additional headers");
    assert!(matches!(
        headers.get("x-betterlite-legacy-limiter-rejected"),
        Some(Json::Text(text)) if text.as_str() == "1"
    ));
    assert!(matches!(
        headers.get("x-upstream-trace"),
        Some(Json::Text(text)) if text.as_str() == "1"
    ));
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
}

#[tokio::test]
async fn legacy_failure_logger_keeps_slot_for_delayed_rejection_after_many_rejections() {
    let fixture = fixture();
    let auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&auth);
    let first = request(r#"{"model":"gpt-test","litellm_call_id":"call-first"}"#);
    let _admitted = run_pre_call(&fixture.limiter, &auth, &first)
        .await
        .expect("the first call admits");
    flush_tasks(&fixture.tasks).await;
    let stale = request(r#"{"model":"gpt-test","litellm_call_id":"call-old"}"#);
    let refused = run_pre_call(&fixture.limiter, &auth, &stale)
        .await
        .expect_err("the old call is refused");
    let metadata = failure_metadata_for(&stale, &hash);
    refuse_more(&fixture, &auth, 1025_u32).await;
    let event = deliver_failure(
        &fixture,
        &refused,
        metadata,
        &delivery_options("call-old", &[]),
    )
    .await;
    assert_eq!(event.payload.litellm_call_id.as_deref(), Some("call-old"));
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
}

#[tokio::test]
async fn legacy_failure_callbacks_shared_call_id_admitted_failure_first() {
    let (fixture, _auth, hash, admitted, rejected, refused) =
        admitted_pair("shared-call", "shared-call").await;
    let key = key_for(&fixture.limiter, &hash);
    let error = upstream_error("upstream failed");
    let admitted_event = deliver_failure(
        &fixture,
        &error,
        failure_metadata_for(&admitted, &hash),
        &delivery_options("shared-call", &[]),
    )
    .await;
    assert_eq!(
        admitted_event.payload.litellm_call_id.as_deref(),
        Some("shared-call")
    );
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
    let rejected_event = deliver_failure(
        &fixture,
        &refused,
        failure_metadata_for(&rejected, &hash),
        &delivery_options("shared-call", &[]),
    )
    .await;
    assert_eq!(
        rejected_event.payload.litellm_call_id.as_deref(),
        Some("shared-call")
    );
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
}

#[tokio::test]
async fn legacy_failure_callbacks_shared_call_id_reverse_order_rejected_failure_first() {
    let (fixture, _auth, hash, admitted, rejected, refused) =
        admitted_pair("shared-call", "shared-call").await;
    let key = key_for(&fixture.limiter, &hash);
    let rejected_event = deliver_failure(
        &fixture,
        &refused,
        failure_metadata_for(&rejected, &hash),
        &delivery_options("shared-call", &[]),
    )
    .await;
    assert_eq!(
        rejected_event.payload.litellm_call_id.as_deref(),
        Some("shared-call")
    );
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
    let error = upstream_error("upstream failed");
    let admitted_event = deliver_failure(
        &fixture,
        &error,
        failure_metadata_for(&admitted, &hash),
        &delivery_options("shared-call", &[]),
    )
    .await;
    assert_eq!(
        admitted_event.payload.litellm_call_id.as_deref(),
        Some("shared-call")
    );
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
}

#[tokio::test]
async fn legacy_admission_preserves_provider_metadata_named_like_a_rejection_marker() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&caller_auth);
    let data = request(
        r#"{"model":"gpt-test","metadata":{"litellm_legacy_limiter_rejected":"provider-value","trace":"kept"},"litellm_metadata":{"litellm_legacy_limiter_rejected":"provider-nested"}}"#,
    );
    let admitted = run_pre_call(&fixture.limiter, &caller_auth, &data)
        .await
        .expect("the request admits");
    assert_provider_metadata_preserved(&admitted);
    flush_tasks(&fixture.tasks).await;
    let error = upstream_error("upstream failed");
    let _event = deliver_failure(
        &fixture,
        &error,
        failure_metadata_for(&admitted, &hash),
        &delivery_options("call-admitted", &[]),
    )
    .await;
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
}

#[tokio::test]
async fn legacy_failure_logger_ignores_metadata_rejection_marker() {
    let fixture = fixture();
    let auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&auth);
    let data = request(r#"{"model":"gpt-test"}"#);
    let admitted = run_pre_call(&fixture.limiter, &auth, &data)
        .await
        .expect("the call admits");
    flush_tasks(&fixture.tasks).await;
    let mut metadata = failure_metadata_for(&admitted, &hash);
    let _previous = metadata.insert(
        String::from("litellm_legacy_limiter_rejected"),
        Json::Text(String::from("another-handler")),
    );
    let raw_event = Arc::new(delivered_event(
        payload(None, None),
        metadata,
        &delivery_options("call-admitted", &[]),
        &fixture,
    ));
    deliver_event(&fixture, raw_event).await;
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
}

#[tokio::test]
async fn legacy_failure_logger_releases_slot_when_provider_error_contains_rejection_message() {
    let fixture = fixture();
    let auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&auth);
    let data = request(r#"{"model":"gpt-test","litellm_call_id":"call-admitted"}"#);
    let admitted = run_pre_call(&fixture.limiter, &auth, &data)
        .await
        .expect("the call admits");
    flush_tasks(&fixture.tasks).await;
    let error = upstream_error(RATE_LIMIT_REJECTION_MESSAGE);
    let event = deliver_failure(
        &fixture,
        &error,
        failure_metadata_for(&admitted, &hash),
        &delivery_options("call-admitted", &[]),
    )
    .await;
    assert!(
        event
            .payload
            .error_str
            .as_deref()
            .expect("the provider error keeps its message")
            .contains(RATE_LIMIT_REJECTION_MESSAGE)
    );
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
}

#[tokio::test]
async fn legacy_failure_logger_releases_slot_for_error_information_rejection_message() {
    let fixture = fixture();
    let auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&auth);
    let data = request(r#"{"model":"gpt-test","litellm_call_id":"call-admitted"}"#);
    let admitted = run_pre_call(&fixture.limiter, &auth, &data)
        .await
        .expect("the call admits");
    flush_tasks(&fixture.tasks).await;
    let mut failed_payload = payload(None, None);
    failed_payload.error_information = Some(error_information(Some(RATE_LIMIT_REJECTION_MESSAGE)));
    let raw_event = Arc::new(delivered_event(
        failed_payload,
        failure_metadata_for(&admitted, &hash),
        &delivery_options("call-admitted", &[]),
        &fixture,
    ));
    deliver_event(&fixture, raw_event).await;
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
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
}

#[tokio::test]
async fn legacy_failure_logger_keeps_slot_when_rejection_gains_call_id_during_logging() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&caller_auth);
    let active = request(r#"{"model":"gpt-test","litellm_call_id":"call-active"}"#);
    let _admitted = run_pre_call(&fixture.limiter, &caller_auth, &active)
        .await
        .expect("the first call admits");
    flush_tasks(&fixture.tasks).await;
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
}

#[tokio::test]
async fn legacy_failure_logger_releases_slot_when_admitted_error_carries_rejection_headers() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&caller_auth);
    let first = request(r#"{"model":"gpt-test","litellm_call_id":"shared-call"}"#);
    let admitted = run_pre_call(&fixture.limiter, &caller_auth, &first)
        .await
        .expect("the first call admits");
    flush_tasks(&fixture.tasks).await;
    let second = request(r#"{"model":"gpt-test","litellm_call_id":"shared-call"}"#);
    let refused = run_pre_call(&fixture.limiter, &caller_auth, &second)
        .await
        .expect_err("the second call is refused");
    assert_rate_limit_rejection(refused.clone());
    let rejection_headers = exception(refused).headers;
    assert!(rejection_headers.contains_key("retry-after"));
    let error = proxy_error(500, String::from("upstream failed"), rejection_headers);
    let _event = deliver_failure(
        &fixture,
        &error,
        failure_metadata_for(&admitted, &hash),
        &delivery_options("shared-call", &[]),
    )
    .await;
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
}

#[tokio::test]
async fn legacy_failure_logger_counts_each_matching_rejection() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&caller_auth);
    let active = request(r#"{"model":"gpt-test","litellm_call_id":"call-active"}"#);
    let _admitted = run_pre_call(&fixture.limiter, &caller_auth, &active)
        .await
        .expect("the active call admits");
    flush_tasks(&fixture.tasks).await;
    let (first_data, first_refused) = rejected_call(&fixture, &caller_auth, "call-first").await;
    let (second_data, second_refused) = rejected_call(&fixture, &caller_auth, "call-second").await;
    let rejection_headers = exception(first_refused.clone()).headers;
    let key = key_for(&fixture.limiter, &hash);
    deliver_rejection(&fixture, &first_refused, &first_data, "call-first", &hash).await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
    deliver_rejection(
        &fixture,
        &second_refused,
        &second_data,
        "call-second",
        &hash,
    )
    .await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
    let repeated_signature = proxy_error(
        429,
        String::from(RATE_LIMIT_REJECTION_MESSAGE),
        rejection_headers,
    );
    deliver_rejection(&fixture, &repeated_signature, &active, "call-active", &hash).await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
}

#[tokio::test]
async fn legacy_failure_logger_releases_slot_when_rejection_signature_has_upstream_code() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&caller_auth);
    let active = request(r#"{"model":"gpt-test","litellm_call_id":"call-active"}"#);
    let _admitted = run_pre_call(&fixture.limiter, &caller_auth, &active)
        .await
        .expect("the active call admits");
    flush_tasks(&fixture.tasks).await;
    let refused_data = request(r#"{"model":"gpt-test","litellm_call_id":"call-refused"}"#);
    let refused = run_pre_call(&fixture.limiter, &caller_auth, &refused_data)
        .await
        .expect_err("the second call is refused");
    let rejection_headers = exception(refused).headers;
    let error = proxy_error(
        500,
        String::from(RATE_LIMIT_REJECTION_MESSAGE),
        rejection_headers,
    );
    let _event = deliver_failure(
        &fixture,
        &error,
        failure_metadata_for(&active, &hash),
        &delivery_options("call-active", &[]),
    )
    .await;
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
}

#[tokio::test]
async fn legacy_failure_logger_releases_slot_when_rejection_signature_has_other_headers() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&caller_auth);
    let active = request(r#"{"model":"gpt-test","litellm_call_id":"call-active"}"#);
    let _admitted = run_pre_call(&fixture.limiter, &caller_auth, &active)
        .await
        .expect("the active call admits");
    flush_tasks(&fixture.tasks).await;
    let refused_data = request(r#"{"model":"gpt-test","litellm_call_id":"call-refused"}"#);
    let refused = run_pre_call(&fixture.limiter, &caller_auth, &refused_data)
        .await
        .expect_err("the second call is refused");
    let mut provider_headers = exception(refused).headers;
    let _previous = provider_headers.insert(String::from("retry-after"), String::from("1"));
    let error = proxy_error(
        429,
        String::from(RATE_LIMIT_REJECTION_MESSAGE),
        provider_headers,
    );
    let _event = deliver_failure(
        &fixture,
        &error,
        failure_metadata_for(&active, &hash),
        &delivery_options("call-active", &[]),
    )
    .await;
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
}

#[tokio::test]
async fn legacy_failure_logger_releases_slot_for_message_only_failure() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&caller_auth);
    let active = request(r#"{"model":"gpt-test","litellm_call_id":"call-active"}"#);
    let _admitted = run_pre_call(&fixture.limiter, &caller_auth, &active)
        .await
        .expect("the active call admits");
    flush_tasks(&fixture.tasks).await;
    let refused_data = request(r#"{"model":"gpt-test","litellm_call_id":"call-refused"}"#);
    let _refused = run_pre_call(&fixture.limiter, &caller_auth, &refused_data)
        .await
        .expect_err("the second call is refused");
    let raw_event = Arc::new(delivered_event(
        payload(None, Some(RATE_LIMIT_REJECTION_MESSAGE)),
        failure_metadata_for(&active, &hash),
        &delivery_options("call-active", &[]),
        &fixture,
    ));
    deliver_event(&fixture, raw_event).await;
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
}
