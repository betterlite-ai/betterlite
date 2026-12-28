#![cfg(test)]

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::usage_cache::LegacyCacheValue;
use rstest::rstest;

use super::support::{
    LegacyFixture, admit, assert_global_cap_rejection, assert_rate_limit_rejection, auth,
    deliver_failure, delivery_options, exception, failure_metadata_only, fixture, flush_tasks,
    hashed_key, key_for, read_entry, request, requests_for, run_pre_call, upstream_error,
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
        failure_metadata_only(&admitted),
        Some(hash.as_str()),
        &delivery_options("call-admitted", &excluded_fields),
    )
    .await;
    assert!(event.payload.error_str.is_none());
    assert!(event.payload.error_information.is_none());
    assert!(event.payload.litellm_call_id.is_none());
    assert_eq!(event.payload.id, "call-admitted");
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
}

#[rstest]
#[case::error_fields_kept(&["messages"])]
#[case::error_str_excluded(&["error_str"])]
#[case::error_information_excluded(&["error_information"])]
#[tokio::test]
async fn legacy_own_rejection_and_its_failure_logger_release_nothing(#[case] fields: &[&str]) {
    let (fixture, _auth, hash, _first, refused_data, refused) =
        admitted_pair("call-first", "call-refused").await;
    let metadata = failure_metadata_only(&refused_data);
    let excluded_fields = excluded(fields);
    let event = deliver_failure(
        &fixture,
        &refused,
        metadata,
        Some(hash.as_str()),
        &delivery_options("call-refused", &excluded_fields),
    )
    .await;
    assert_eq!(event.payload.id, "call-refused");
    assert_eq!(
        event.payload.error_str.is_none(),
        fields.contains(&"error_str")
    );
    assert!(!fields.contains(&"error_information") || event.payload.error_information.is_none());
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
    assert_rate_limit_rejection(refused);
}

#[tokio::test]
async fn legacy_own_rejection_without_any_error_text_releases_like_a_failure() {
    let (fixture, _auth, hash, _first, refused_data, refused) =
        admitted_pair("call-first", "call-refused").await;
    let excluded_fields = excluded(&["error_str", "error_information"]);
    let event = deliver_failure(
        &fixture,
        &refused,
        failure_metadata_only(&refused_data),
        Some(hash.as_str()),
        &delivery_options("call-refused", &excluded_fields),
    )
    .await;
    assert!(event.payload.error_str.is_none());
    assert!(event.payload.error_information.is_none());
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
}

#[tokio::test]
async fn legacy_each_provider_failure_releases_one_slot() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":2}"#);
    let hash = hashed_key(&caller_auth);
    let first = admit_call(&fixture, &caller_auth, "call-first").await;
    let second = admit_call(&fixture, &caller_auth, "call-second").await;
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 2);
    let error = upstream_error("upstream failed");
    let first_options = delivery_options("call-first", &[]);
    let first_metadata = failure_metadata_only(&first);
    let _failed = deliver_failure(
        &fixture,
        &error,
        first_metadata,
        Some(hash.as_str()),
        &first_options,
    )
    .await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
    let second_options = delivery_options("call-second", &[]);
    let second_metadata = failure_metadata_only(&second);
    let _other = deliver_failure(
        &fixture,
        &error,
        second_metadata,
        Some(hash.as_str()),
        &second_options,
    )
    .await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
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
        failure_metadata_only(&admitted_second),
        Some(second_hash.as_str()),
        &delivery_options("call-second", &excluded_fields),
    )
    .await;
    assert!(event.payload.error_str.is_none());
    assert_eq!(event.payload.id, "call-second");
    let second_key = key_for(&fixture.limiter, &second_hash);
    assert_eq!(requests_for(&fixture.limiter, &second_key).await, 0);
    let first_key = key_for(&fixture.limiter, &first_hash);
    assert_eq!(requests_for(&fixture.limiter, &first_key).await, 1);
}

#[tokio::test]
async fn legacy_provider_error_holding_the_limit_text_keeps_its_slot() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&caller_auth);
    let admitted = admit_call(&fixture, &caller_auth, "call-admitted").await;
    let message = CommonProxyErrors::MaxParallelRequestLimitReached.as_str();
    let error = upstream_error(&format!("provider said: {message}"));
    let event = deliver_failure(
        &fixture,
        &error,
        failure_metadata_only(&admitted),
        Some(hash.as_str()),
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
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
}

#[tokio::test]
async fn legacy_global_rejection_failure_releases_global_and_key_slots() {
    let fixture = fixture();
    let auth = auth(r#"{"api_key":"key-1"}"#);
    let hash = hashed_key(&auth);
    admit_global(&fixture, &auth, "global-1").await;
    admit_global(&fixture, &auth, "global-2").await;
    let refused_data = global_request("global-3");
    let refused = run_pre_call(&fixture.limiter, &auth, &refused_data)
        .await
        .expect_err("the third call exceeds the global cap");
    let metadata = failure_metadata_only(&refused_data);
    let _event = deliver_failure(
        &fixture,
        &refused,
        metadata,
        Some(hash.as_str()),
        &delivery_options("global-3", &[]),
    )
    .await;
    assert_eq!(
        read_entry(&fixture.limiter, "global_max_parallel_requests").await,
        Some(LegacyCacheValue::Count(1))
    );
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
    assert_global_cap_rejection(refused, 2_i64);
    admit_global(&fixture, &auth, "global-4").await;
    assert_eq!(
        read_entry(&fixture.limiter, "global_max_parallel_requests").await,
        Some(LegacyCacheValue::Count(2))
    );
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
    let original = request(
        r#"{"model":"gpt-test","metadata":{"trace":"kept"},"litellm_metadata":{"team":"kept"}}"#,
    );
    let mut refused_data = original.clone();
    let refused = admit(&mut refused_data, &auth, &fixture.limiter)
        .await
        .expect_err("the second call is refused");
    assert_rate_limit_rejection(refused);
    assert_eq!(refused_data, original);
}

#[tokio::test]
async fn legacy_proxy_only_failure_releases_the_authenticated_key_not_a_named_one() {
    let fixture = fixture();
    let caller_hash = hash_token("sk-caller");
    let other_hash = hash_token("sk-other");
    let caller_auth = auth(&format!(
        r#"{{"api_key":"{caller_hash}","max_parallel_requests":1}}"#
    ));
    let other_auth = auth(&format!(
        r#"{{"api_key":"{other_hash}","max_parallel_requests":1}}"#
    ));
    let spoofed = request(&format!(
        r#"{{"model":"gpt-test","litellm_call_id":"call-caller","metadata":{{"user_api_key":"{other_hash}"}}}}"#
    ));
    let caller_admitted = run_pre_call(&fixture.limiter, &caller_auth, &spoofed)
        .await
        .expect("the caller call admits");
    flush_tasks(&fixture.tasks).await;
    let _other_admitted = admit_call(&fixture, &other_auth, "call-other").await;
    let caller_key = key_for(&fixture.limiter, &caller_hash);
    let other_key = key_for(&fixture.limiter, &other_hash);
    assert_eq!(requests_for(&fixture.limiter, &caller_key).await, 1);
    assert_eq!(requests_for(&fixture.limiter, &other_key).await, 1);
    let error = upstream_error("upstream failed");
    let event = deliver_failure(
        &fixture,
        &error,
        failure_metadata_only(&caller_admitted),
        Some(caller_hash.as_str()),
        &delivery_options("call-caller", &[]),
    )
    .await;
    assert_eq!(
        event.payload.metadata.user_api_key_hash.as_deref(),
        Some(caller_hash.as_str())
    );
    assert_eq!(requests_for(&fixture.limiter, &caller_key).await, 0);
    assert_eq!(requests_for(&fixture.limiter, &other_key).await, 1);
}
