#![cfg(test)]

use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::support::{
    LegacyFixture, admit, auth, deliver_failure, delivery_options, failure_metadata_for, fixture,
    flush_tasks, hashed_key, key_for, request, requests_for, run_pre_call_with_callbacks,
};
use crate::proxy_logging::adapters::limiter::support_guardrails::rejecting_guardrail;

async fn admit_data(fixture: &LegacyFixture, caller_auth: &UserAPIKeyAuth, wire: &str) -> JsonMap {
    let mut data = request(wire);
    admit(&mut data, caller_auth, &fixture.limiter)
        .await
        .expect("the request admits");
    flush_tasks(&fixture.tasks).await;
    data
}

#[tokio::test]
async fn legacy_guardrail_rejection_after_admission_releases_slot_through_failure_logger() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&caller_auth);
    let callbacks = [
        Arc::clone(&fixture.limiter.proxy_hook),
        rejecting_guardrail(),
    ];
    let guarded = request(r#"{"model":"gpt-test","litellm_call_id":"guarded-call"}"#);
    let error = run_pre_call_with_callbacks(&caller_auth, &guarded, &callbacks)
        .await
        .expect_err("the guardrail rejects the admitted request");
    flush_tasks(&fixture.tasks).await;
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
    let _event = deliver_failure(
        &fixture,
        &error,
        failure_metadata_for(&guarded, &hash),
        Some(hash.as_str()),
        &delivery_options("guarded-call", &[]),
    )
    .await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
    let _next = admit_data(
        &fixture,
        &caller_auth,
        r#"{"model":"gpt-test","litellm_call_id":"after-guardrail"}"#,
    )
    .await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
}

#[tokio::test]
async fn legacy_admission_writes_no_limiter_state_into_the_request() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let original = request(
        r#"{"model":"gpt-test","litellm_call_id":"responses-queued","metadata":{"safety_identifier":"user-1","trace":"caller"},"litellm_metadata":{"team":"caller-team"}}"#,
    );
    let admitted = admit_data(
        &fixture,
        &caller_auth,
        &serde_json::to_string(&original).expect("the request serializes"),
    )
    .await;
    assert_eq!(admitted, original);
}
