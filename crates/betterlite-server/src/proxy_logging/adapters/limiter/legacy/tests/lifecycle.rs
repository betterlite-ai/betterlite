#![cfg(test)]

use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::usage_cache::LegacyCacheValue;

use super::support::{
    LegacyFixture, admit, admitted_count, auth, decision, deliver_failure, delivered_event,
    delivery_options, details, entries, exception, failure_metadata_for, fixture, flush_tasks,
    hashed_key, key_for, payload_for_call, read_entry, request, requests_for, response,
    run_pre_call, run_pre_call_with_callbacks, success_call, unnamed_admissions, upstream_error,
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

async fn log_success(fixture: &LegacyFixture, call_id: &str, hash: &str, excluded: &[String]) {
    let call = success_call(
        details(&format!(r#"{{"litellm_call_id":"{call_id}"}}"#)),
        decision(r#"{"object":"chat.completion","usage":{"total_tokens":0}}"#),
    );
    let event = delivered_event(
        payload_for_call(call_id, None),
        entries(&[("user_api_key", Json::Text(hash.to_owned()))]),
        &delivery_options(call_id, excluded),
        fixture,
    );
    assert_eq!(
        event.payload.litellm_call_id.is_none(),
        excluded.iter().any(|field| field == "litellm_call_id")
    );
    fixture
        .limiter
        .success
        .async_log_success_call(Arc::new(event), call)
        .await
        .expect("the success logs");
}

#[tokio::test]
async fn legacy_failure_logger_releases_global_and_key_only_once() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1"}"#);
    let hash = hashed_key(&caller_auth);
    let admitted = admit_data(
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
    let options = delivery_options("global-call", &[]);
    let metadata = failure_metadata_for(&admitted, &hash);
    let _first = deliver_failure(&fixture, &error, metadata.clone(), &options).await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
    assert_eq!(
        read_entry(&fixture.limiter, "global_max_parallel_requests").await,
        Some(LegacyCacheValue::Count(0))
    );
    let _repeated = deliver_failure(&fixture, &error, metadata, &options).await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
    assert_eq!(
        read_entry(&fixture.limiter, "global_max_parallel_requests").await,
        Some(LegacyCacheValue::Count(0))
    );
    assert_eq!(admitted_count(&fixture.limiter, "global-call"), 0_usize);
}

#[tokio::test]
async fn legacy_success_logger_cleans_admission_when_call_id_excluded() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&caller_auth);
    let mut admitted = admit_data(
        &fixture,
        &caller_auth,
        r#"{"model":"gpt-test","litellm_call_id":"call-success"}"#,
    )
    .await;
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
    let _updated = fixture
        .limiter
        .proxy_hook
        .post_call_success(
            &mut admitted,
            Some(&caller_auth),
            response(r#"{"_hidden_params":{}}"#),
        )
        .await
        .expect("the post-call runs");
    assert_eq!(admitted_count(&fixture.limiter, "call-success"), 1_usize);
    let excluded = vec![String::from("litellm_call_id")];
    log_success(&fixture, "call-success", &hash, &excluded).await;
    assert_eq!(admitted_count(&fixture.limiter, "call-success"), 0_usize);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
}

#[tokio::test]
async fn legacy_failed_success_hook_leaves_retirement_to_the_logger() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&caller_auth);
    let mut admitted = admit_data(
        &fixture,
        &caller_auth,
        r#"{"model":"gpt-test","litellm_call_id":"call-broken"}"#,
    )
    .await;
    let error = fixture
        .limiter
        .proxy_hook
        .post_call_success(&mut admitted, None, response(r#"{"id":"r"}"#))
        .await
        .expect_err("the post-call needs the authenticated key");
    assert_eq!(exception(error).code, "500");
    assert_eq!(admitted_count(&fixture.limiter, "call-broken"), 1_usize);
    log_success(&fixture, "call-broken", &hash, &[]).await;
    assert_eq!(admitted_count(&fixture.limiter, "call-broken"), 0_usize);
}

#[tokio::test]
async fn legacy_logger_only_successes_leave_no_entries() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":2}"#);
    let hash = hashed_key(&caller_auth);
    let _first = admit_data(
        &fixture,
        &caller_auth,
        r#"{"model":"gpt-test","litellm_call_id":"rerank-first"}"#,
    )
    .await;
    let _second = admit_data(
        &fixture,
        &caller_auth,
        r#"{"model":"gpt-test","litellm_call_id":"rerank-second"}"#,
    )
    .await;
    log_success(&fixture, "rerank-first", &hash, &[]).await;
    log_success(&fixture, "rerank-second", &hash, &[]).await;
    assert_eq!(admitted_count(&fixture.limiter, "rerank-first"), 0_usize);
    assert_eq!(admitted_count(&fixture.limiter, "rerank-second"), 0_usize);
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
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
    assert_eq!(admitted_count(&fixture.limiter, "guarded-call"), 1_usize);
    let _event = deliver_failure(
        &fixture,
        &error,
        failure_metadata_for(&guarded, &hash),
        &delivery_options("guarded-call", &[]),
    )
    .await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
    assert_eq!(admitted_count(&fixture.limiter, "guarded-call"), 0_usize);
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
    assert_eq!(
        admitted_count(&fixture.limiter, "responses-queued"),
        1_usize
    );
}

#[tokio::test]
async fn legacy_delayed_success_leaves_reused_call_id_slot_to_its_own_failure() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":2}"#);
    let hash = hashed_key(&caller_auth);
    let wire = r#"{"model":"gpt-test","litellm_call_id":"shared-call"}"#;
    let _first = admit_data(&fixture, &caller_auth, wire).await;
    let second = admit_data(&fixture, &caller_auth, wire).await;
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 2);
    assert_eq!(admitted_count(&fixture.limiter, "shared-call"), 2_usize);
    log_success(&fixture, "shared-call", &hash, &[]).await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
    assert_eq!(admitted_count(&fixture.limiter, "shared-call"), 1_usize);
    let _event = deliver_failure(
        &fixture,
        &upstream_error("upstream failed"),
        failure_metadata_for(&second, &hash),
        &delivery_options("shared-call", &[]),
    )
    .await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
    assert_eq!(admitted_count(&fixture.limiter, "shared-call"), 0_usize);
}

#[tokio::test]
async fn legacy_success_drops_a_pending_reused_id_refusal() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&caller_auth);
    let wire = r#"{"model":"gpt-test","litellm_call_id":"shared-call"}"#;
    let _active = admit_data(&fixture, &caller_auth, wire).await;
    let mut refused_data = request(wire);
    let refused = admit(&mut refused_data, &caller_auth, &fixture.limiter)
        .await
        .expect_err("the reused id is refused at the cap");
    log_success(&fixture, "shared-call", &hash, &[]).await;
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
    assert_eq!(admitted_count(&fixture.limiter, "shared-call"), 0_usize);
    let _event = deliver_failure(
        &fixture,
        &refused,
        failure_metadata_for(&refused_data, &hash),
        &delivery_options("shared-call", &[]),
    )
    .await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
    assert_eq!(
        unnamed_admissions(&fixture.limiter, &hash),
        (0_usize, 0_usize)
    );
}

#[tokio::test]
async fn legacy_failure_logger_releases_call_without_id_when_logging_assigns_one() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":2}"#);
    let hash = hashed_key(&caller_auth);
    let idless = request(r#"{"model":"gpt-test"}"#);
    let admitted = run_pre_call(&fixture.limiter, &caller_auth, &idless)
        .await
        .expect("the pre-call walk admits the request");
    flush_tasks(&fixture.tasks).await;
    assert!(!admitted.contains_key("litellm_call_id"));
    let _other = admit_data(&fixture, &caller_auth, r#"{"model":"gpt-test"}"#).await;
    assert_eq!(
        unnamed_admissions(&fixture.limiter, &hash),
        (2_usize, 1_usize)
    );
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 2);
    let _event = deliver_failure(
        &fixture,
        &upstream_error("upstream failed"),
        failure_metadata_for(&admitted, &hash),
        &delivery_options("logger-assigned-id", &[]),
    )
    .await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
    assert_eq!(
        unnamed_admissions(&fixture.limiter, &hash),
        (1_usize, 1_usize)
    );
}

#[tokio::test]
async fn legacy_repeated_successes_of_requests_without_call_id_leave_no_entries() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":2}"#);
    let hash = hashed_key(&caller_auth);
    let _first = admit_data(&fixture, &caller_auth, r#"{"model":"gpt-test"}"#).await;
    let _second = admit_data(&fixture, &caller_auth, r#"{"model":"gpt-test"}"#).await;
    assert_eq!(
        unnamed_admissions(&fixture.limiter, &hash),
        (2_usize, 1_usize)
    );
    log_success(&fixture, "mcp-tool-first", &hash, &[]).await;
    assert_eq!(
        unnamed_admissions(&fixture.limiter, &hash),
        (1_usize, 1_usize)
    );
    log_success(&fixture, "mcp-tool-second", &hash, &[]).await;
    assert_eq!(
        unnamed_admissions(&fixture.limiter, &hash),
        (0_usize, 0_usize)
    );
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
}
