#![cfg(test)]

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::usage_cache::LegacyCacheValue;
use futures_util::StreamExt as _;
use futures_util::stream;

use super::super::handler::REJECTION_METADATA_KEY;
use super::support::{
    LegacyFixture, admit, assert_rate_limit_rejection, auth, error_information,
    failure_metadata_for, fixture, flush_tasks, hashed_key, key_for, log_failure, payload,
    payload_for_call, read_entry, request, requests_for,
};

async fn admit_global(fixture: &LegacyFixture, caller_auth: &UserAPIKeyAuth, call_id: &str) {
    let mut data = global_request(call_id);
    admit(&fixture.limiter, caller_auth, &mut data)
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

async fn shared_call_pair() -> (LegacyFixture, String, JsonMap, JsonMap) {
    let fixture = fixture();
    let auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&auth);
    let mut admitted = request(r#"{"model":"gpt-test","litellm_call_id":"shared-call"}"#);
    admit(&fixture.limiter, &auth, &mut admitted)
        .await
        .expect("the first call admits");
    flush_tasks(&fixture.tasks).await;
    let mut rejected = request(r#"{"model":"gpt-test","litellm_call_id":"shared-call"}"#);
    admit(&fixture.limiter, &auth, &mut rejected)
        .await
        .expect_err("the second call is refused");
    (fixture, hash, admitted, rejected)
}

#[tokio::test]
async fn legacy_failure_logger_keeps_slot_for_rejected_call_with_excluded_payload_fields() {
    let fixture = fixture();
    let auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&auth);
    let mut first = request(r#"{"model":"gpt-test","litellm_call_id":"call-first"}"#);
    admit(&fixture.limiter, &auth, &mut first)
        .await
        .expect("the first call admits");
    flush_tasks(&fixture.tasks).await;
    let mut second = request(r#"{"model":"gpt-test","litellm_call_id":"call-refused"}"#);
    let refused = admit(&fixture.limiter, &auth, &mut second)
        .await
        .expect_err("the second call is refused");
    assert_rate_limit_rejection(refused);
    let metadata = failure_metadata_for(&second, &hash);
    let key = key_for(&fixture.limiter, &hash);
    let mut all_absent = payload(None, None);
    assert!(all_absent.error_str.is_none());
    assert!(all_absent.error_information.is_none());
    assert!(all_absent.litellm_call_id.is_none());
    log_failure(&fixture, all_absent, metadata.clone()).await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
    let mut error_str_only = payload(Some("upstream failed"), None);
    assert!(error_str_only.error_information.is_none());
    assert!(error_str_only.litellm_call_id.is_none());
    log_failure(&fixture, error_str_only, metadata.clone()).await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
    let mut error_info_only = payload(None, None);
    error_info_only.error_information = Some(error_information(Some("upstream failed")));
    assert!(error_info_only.error_str.is_none());
    assert!(error_info_only.litellm_call_id.is_none());
    log_failure(&fixture, error_info_only, metadata.clone()).await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
    let identified = payload_for_call("call-refused", None);
    assert!(identified.error_str.is_none());
    assert!(identified.error_information.is_none());
    log_failure(&fixture, identified, metadata).await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
}

#[tokio::test]
async fn legacy_failure_logger_frees_slot_when_admitted_payload_fields_are_excluded() {
    let fixture = fixture();
    let auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&auth);
    let mut data = request(r#"{"model":"gpt-test","litellm_call_id":"call-admitted"}"#);
    admit(&fixture.limiter, &auth, &mut data)
        .await
        .expect("the first call admits");
    flush_tasks(&fixture.tasks).await;
    let metadata = failure_metadata_for(&data, &hash);
    let failed = payload(None, None);
    assert!(failed.error_str.is_none());
    assert!(failed.error_information.is_none());
    assert!(failed.litellm_call_id.is_none());
    log_failure(&fixture, failed, metadata).await;
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
}

#[tokio::test]
async fn legacy_failure_logger_keeps_slot_for_delayed_rejection_after_many_rejections() {
    let fixture = fixture();
    let auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&auth);
    let mut first = request(r#"{"model":"gpt-test","litellm_call_id":"call-first"}"#);
    admit(&fixture.limiter, &auth, &mut first)
        .await
        .expect("the first call admits");
    flush_tasks(&fixture.tasks).await;
    let mut stale = request(r#"{"model":"gpt-test","litellm_call_id":"call-old"}"#);
    admit(&fixture.limiter, &auth, &mut stale)
        .await
        .expect_err("the old call is refused");
    let metadata = failure_metadata_for(&stale, &hash);
    let limiter = &fixture.limiter;
    let caller = &auth;
    stream::iter(0..1025_u32)
        .for_each(|index| async move {
            let mut newer = request(r#"{"model":"gpt-test"}"#);
            let _previous = newer.insert(
                String::from("litellm_call_id"),
                JsonValue::String(format!("call-new-{index}")),
            );
            admit(limiter, caller, &mut newer)
                .await
                .expect_err("each newer call is refused");
        })
        .await;
    log_failure(
        &fixture,
        payload_for_call("call-old", None),
        metadata.clone(),
    )
    .await;
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
    log_failure(&fixture, payload(None, None), metadata).await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
}

#[tokio::test]
async fn legacy_failure_callbacks_shared_call_id_admitted_failure_first() {
    let (fixture, hash, admitted, rejected) = shared_call_pair().await;
    let key = key_for(&fixture.limiter, &hash);
    log_failure(
        &fixture,
        payload_for_call("shared-call", Some("upstream failed")),
        failure_metadata_for(&admitted, &hash),
    )
    .await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
    log_failure(
        &fixture,
        payload_for_call("shared-call", None),
        failure_metadata_for(&rejected, &hash),
    )
    .await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
}

#[tokio::test]
async fn legacy_failure_callbacks_shared_call_id_reverse_order_rejected_failure_first() {
    let (fixture, hash, admitted, rejected) = shared_call_pair().await;
    let key = key_for(&fixture.limiter, &hash);
    log_failure(
        &fixture,
        payload_for_call("shared-call", None),
        failure_metadata_for(&rejected, &hash),
    )
    .await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
    log_failure(
        &fixture,
        payload_for_call("shared-call", Some("upstream failed")),
        failure_metadata_for(&admitted, &hash),
    )
    .await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
}

#[tokio::test]
async fn legacy_failure_logger_ignores_client_supplied_rejection_marker() {
    let fixture = fixture();
    let auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&auth);
    let marker = fixture.limiter.handler.rejection_marker.clone();
    let mut metadata = JsonMap::new();
    let _previous = metadata.insert(
        String::from(REJECTION_METADATA_KEY),
        JsonValue::String(marker.clone()),
    );
    let mut litellm_metadata = JsonMap::new();
    let _nested = litellm_metadata.insert(
        String::from(REJECTION_METADATA_KEY),
        JsonValue::String(marker),
    );
    let mut data = request(r#"{"model":"gpt-test"}"#);
    let _replaced = data.insert(String::from("metadata"), JsonValue::Object(metadata));
    let _with_nested = data.insert(
        String::from("litellm_metadata"),
        JsonValue::Object(litellm_metadata),
    );
    admit(&fixture.limiter, &auth, &mut data)
        .await
        .expect("the forged marker does not block admission");
    let Some(JsonValue::Object(kept)) = data.get("metadata") else {
        panic!("the pre-call keeps the metadata object");
    };
    assert!(!kept.contains_key(REJECTION_METADATA_KEY));
    let Some(JsonValue::Object(kept_nested)) = data.get("litellm_metadata") else {
        panic!("the pre-call keeps the litellm metadata object");
    };
    assert!(!kept_nested.contains_key(REJECTION_METADATA_KEY));
    flush_tasks(&fixture.tasks).await;
    log_failure(
        &fixture,
        payload(None, None),
        failure_metadata_for(&data, &hash),
    )
    .await;
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
}

#[tokio::test]
async fn legacy_failure_logger_requires_the_handler_rejection_marker() {
    let fixture = fixture();
    let auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&auth);
    let mut data = request(r#"{"model":"gpt-test"}"#);
    admit(&fixture.limiter, &auth, &mut data)
        .await
        .expect("the call admits");
    flush_tasks(&fixture.tasks).await;
    let mut metadata = failure_metadata_for(&data, &hash);
    let _previous = metadata.insert(
        String::from(REJECTION_METADATA_KEY),
        Json::Text(String::from("another-handler")),
    );
    log_failure(&fixture, payload(None, None), metadata).await;
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
}

#[tokio::test]
async fn legacy_failure_logger_reads_marker_from_error_information() {
    let fixture = fixture();
    let auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&auth);
    let mut data = request(r#"{"model":"gpt-test"}"#);
    admit(&fixture.limiter, &auth, &mut data)
        .await
        .expect("the call admits");
    flush_tasks(&fixture.tasks).await;
    let marker = CommonProxyErrors::MaxParallelRequestLimitReached.as_str();
    let mut failed_payload = payload(None, None);
    failed_payload.error_information = Some(error_information(Some(marker)));
    log_failure(&fixture, failed_payload, failure_metadata_for(&data, &hash)).await;
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
}

#[tokio::test]
async fn legacy_global_rejection_failure_keeps_global_and_key_counts() {
    let fixture = fixture();
    let auth = auth(r#"{"api_key":"key-1"}"#);
    let hash = hashed_key(&auth);
    admit_global(&fixture, &auth, "global-1").await;
    admit_global(&fixture, &auth, "global-2").await;
    let mut refused_data = global_request("global-3");
    let refused = admit(&fixture.limiter, &auth, &mut refused_data)
        .await
        .expect_err("the third call exceeds the global cap");
    assert_rate_limit_rejection(refused);
    let metadata = failure_metadata_for(&refused_data, &hash);
    log_failure(&fixture, payload_for_call("global-3", None), metadata).await;
    assert_eq!(
        read_entry(&fixture.limiter, "global_max_parallel_requests").await,
        Some(LegacyCacheValue::Count(2))
    );
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 2);
}

#[tokio::test]
async fn legacy_rejection_marks_request_metadata_and_existing_litellm_metadata() {
    let fixture = fixture();
    let auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&auth);
    let mut admitted = request(r#"{"model":"gpt-test"}"#);
    admit(&fixture.limiter, &auth, &mut admitted)
        .await
        .expect("the first call admits");
    flush_tasks(&fixture.tasks).await;
    let mut refused_data = request(
        r#"{"model":"gpt-test","metadata":{"trace":"kept"},"litellm_metadata":{"team":"kept"}}"#,
    );
    let refused = admit(&fixture.limiter, &auth, &mut refused_data)
        .await
        .expect_err("the second call is refused");
    assert_rate_limit_rejection(refused);
    let marker = fixture.limiter.handler.rejection_marker.as_str();
    let Some(JsonValue::Object(metadata)) = refused_data.get("metadata") else {
        panic!("the rejected request keeps metadata");
    };
    assert_eq!(
        metadata
            .get(REJECTION_METADATA_KEY)
            .and_then(JsonValue::as_str),
        Some(marker)
    );
    assert_eq!(
        metadata.get("trace").and_then(JsonValue::as_str),
        Some("kept")
    );
    let Some(JsonValue::Object(litellm)) = refused_data.get("litellm_metadata") else {
        panic!("the rejected request keeps litellm metadata");
    };
    assert_eq!(
        litellm
            .get(REJECTION_METADATA_KEY)
            .and_then(JsonValue::as_str),
        Some(marker)
    );
    assert_eq!(
        litellm.get("team").and_then(JsonValue::as_str),
        Some("kept")
    );
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
}
