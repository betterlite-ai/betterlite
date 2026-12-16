#![cfg(test)]

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::usage_cache::LegacyCacheValue;
use serde_json::Number;

use super::support::{
    LegacyFixture, admit, assert_rate_limit_rejection, auth, entries, error_information, exception,
    fixture, flush_tasks, hashed_key, key_for, log_failure, payload, payload_for_call, read_entry,
    request, requests_for,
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
    data.insert(
        String::from("litellm_call_id"),
        JsonValue::String(String::from(call_id)),
    );
    data
}

fn remember_rejected_calls(fixture: &LegacyFixture, count: u32) {
    let handler = &fixture.limiter.handler;
    for index in 0..count {
        let mut data = request("{}");
        data.insert(
            String::from("litellm_call_id"),
            JsonValue::String(format!("call-{index}")),
        );
        handler.remember_rejection(&data);
    }
}

#[tokio::test]
async fn legacy_failure_logger_keeps_slot_for_rejected_call_without_error_text() {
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
    let marker = CommonProxyErrors::MaxParallelRequestLimitReached.as_str();
    let mut rejected_payload = payload_for_call("call-refused", None);
    rejected_payload.error_information = Some(error_information(Some(marker)));
    log_failure(
        &fixture,
        rejected_payload,
        entries(&[("user_api_key", Json::Text(hash.clone()))]),
    )
    .await;
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
    let mut third = request(r#"{"model":"gpt-test","litellm_call_id":"call-refused-again"}"#);
    admit(&fixture.limiter, &auth, &mut third)
        .await
        .expect_err("the third call is refused");
    log_failure(
        &fixture,
        payload_for_call("call-refused-again", None),
        entries(&[("user_api_key", Json::Text(hash.clone()))]),
    )
    .await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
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
    log_failure(
        &fixture,
        failed_payload,
        entries(&[("user_api_key", Json::Text(hash.clone()))]),
    )
    .await;
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
}

#[test]
fn legacy_rejection_ledger_keeps_most_recent_calls() {
    let fixture = fixture();
    let handler = &fixture.limiter.handler;
    let mut blank = request("{}");
    blank.insert(
        String::from("litellm_call_id"),
        JsonValue::String(String::new()),
    );
    handler.remember_rejection(&blank);
    assert!(!handler.take_rejected_call(Some("")));
    let mut numeric = request("{}");
    numeric.insert(String::from("litellm_call_id"), JsonValue::from(7_i64));
    handler.remember_rejection(&numeric);
    handler.remember_rejection(&request("{}"));
    remember_rejected_calls(&fixture, 1025_u32);
    assert!(!handler.take_rejected_call(Some("call-0")));
    assert!(handler.take_rejected_call(Some("call-1")));
    assert!(handler.take_rejected_call(Some("call-1024")));
    assert!(!handler.take_rejected_call(Some("call-1024")));
    assert!(!handler.take_rejected_call(None));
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
    assert_eq!(
        exception(refused).message,
        CommonProxyErrors::MaxParallelRequestLimitReached.as_str()
    );
    log_failure(
        &fixture,
        payload_for_call("global-3", None),
        entries(&[
            ("user_api_key", Json::Text(hash.clone())),
            (
                "global_max_parallel_requests",
                Json::Number(Number::from(2_i64)),
            ),
        ]),
    )
    .await;
    assert_eq!(
        read_entry(&fixture.limiter, "global_max_parallel_requests").await,
        Some(LegacyCacheValue::Count(2))
    );
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 2);
}
