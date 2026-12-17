#![cfg(test)]

use std::sync::{Arc, Mutex};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_logging::logging_success::recognized::MCP_TOOL_CALL_TYPE;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::usage_cache::LegacyCacheValue;

use super::super::admitted::{AdmittedCalls, Logged, Settlement};
use super::support::{
    FailureOptions, LegacyFixture, admit, admitted_count, auth, decision, deliver_failure,
    delivered_event, delivery_options, details, entries, exception, failure_metadata_for, fixture,
    flush_tasks, hashed_key, key_for, payload_for_call, read_entry, request, requests_for,
    response, run_pre_call, run_pre_call_with_callbacks, success_call, unnamed_admissions,
    upstream_error,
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

async fn log_success(fixture: &LegacyFixture, key: Option<&str>, options: &FailureOptions<'_>) {
    let call = success_call(
        details(&format!(r#"{{"litellm_call_id":"{}"}}"#, options.call_id)),
        decision(r#"{"object":"chat.completion","usage":{"total_tokens":0}}"#),
    );
    let mut logged = payload_for_call(options.call_id, None);
    options.call_type.clone_into(&mut logged.call_type);
    let key_entry = key.map(|known| ("user_api_key", Json::Text(known.to_owned())));
    let event = delivered_event(logged, entries(key_entry.as_slice()), options, fixture);
    assert_eq!(
        event.payload.litellm_call_id.is_none(),
        options
            .excluded_fields
            .iter()
            .any(|field| field == "litellm_call_id")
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
    log_success(
        &fixture,
        Some(&hash),
        &delivery_options("call-success", &excluded),
    )
    .await;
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
    log_success(&fixture, Some(&hash), &delivery_options("call-broken", &[])).await;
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
    log_success(
        &fixture,
        Some(&hash),
        &delivery_options("rerank-first", &[]),
    )
    .await;
    log_success(
        &fixture,
        Some(&hash),
        &delivery_options("rerank-second", &[]),
    )
    .await;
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
    log_success(&fixture, Some(&hash), &delivery_options("shared-call", &[])).await;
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
    log_success(&fixture, Some(&hash), &delivery_options("shared-call", &[])).await;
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
    let tool_options = FailureOptions {
        call_type: MCP_TOOL_CALL_TYPE,
        ..delivery_options("logger-assigned-id", &[])
    };
    let _event = deliver_failure(
        &fixture,
        &upstream_error("upstream failed"),
        failure_metadata_for(&admitted, &hash),
        &tool_options,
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
    let first_tool = FailureOptions {
        call_type: MCP_TOOL_CALL_TYPE,
        ..delivery_options("mcp-tool-first", &[])
    };
    log_success(&fixture, Some(&hash), &first_tool).await;
    assert_eq!(
        unnamed_admissions(&fixture.limiter, &hash),
        (1_usize, 1_usize)
    );
    let second_tool = FailureOptions {
        call_type: MCP_TOOL_CALL_TYPE,
        ..delivery_options("mcp-tool-second", &[])
    };
    log_success(&fixture, Some(&hash), &second_tool).await;
    assert_eq!(
        unnamed_admissions(&fixture.limiter, &hash),
        (0_usize, 0_usize)
    );
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
}

#[tokio::test]
async fn legacy_success_of_an_unknown_id_settles_no_admission_without_an_id() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":2}"#);
    let hash = hashed_key(&caller_auth);
    let _idless = admit_data(&fixture, &caller_auth, r#"{"model":"gpt-test"}"#).await;
    log_success(
        &fixture,
        Some(&hash),
        &delivery_options("call-unknown", &[]),
    )
    .await;
    assert_eq!(
        unnamed_admissions(&fixture.limiter, &hash),
        (1_usize, 1_usize)
    );
}

#[tokio::test]
async fn legacy_session_token_admissions_settle_under_their_key_alias() {
    let fixture = fixture();
    let caller_auth = auth(
        r#"{"api_key":"key-1","key_alias":"alias-1","is_session_token":true,"max_parallel_requests":1}"#,
    );
    let key = key_for(&fixture.limiter, "alias-1");
    let _succeeding = admit_data(
        &fixture,
        &caller_auth,
        r#"{"model":"gpt-test","litellm_call_id":"session-success"}"#,
    )
    .await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
    log_success(
        &fixture,
        Some("alias-1"),
        &delivery_options("session-success", &[]),
    )
    .await;
    assert_eq!(admitted_count(&fixture.limiter, "session-success"), 0_usize);
    assert_eq!(
        unnamed_admissions(&fixture.limiter, "alias-1"),
        (0_usize, 0_usize)
    );
    let failing = admit_data(
        &fixture,
        &caller_auth,
        r#"{"model":"gpt-test","litellm_call_id":"session-failure"}"#,
    )
    .await;
    let _event = deliver_failure(
        &fixture,
        &upstream_error("upstream failed"),
        failure_metadata_for(&failing, "alias-1"),
        &delivery_options("session-failure", &[]),
    )
    .await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
    assert_eq!(admitted_count(&fixture.limiter, "session-failure"), 0_usize);
}

#[tokio::test]
async fn legacy_keyless_success_retires_its_admission_and_releases_nothing() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&caller_auth);
    let _admitted = admit_data(
        &fixture,
        &caller_auth,
        r#"{"model":"gpt-test","litellm_call_id":"call-keyless"}"#,
    )
    .await;
    log_success(&fixture, None, &delivery_options("call-keyless", &[])).await;
    assert_eq!(admitted_count(&fixture.limiter, "call-keyless"), 0_usize);
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
}

#[test]
fn legacy_admissions_past_the_cap_forget_the_oldest_call_id() {
    let admitted = AdmittedCalls {
        ledger: Mutex::default(),
        capacity: 2_usize,
    };
    let failed = Logged {
        call_id: None,
        tool_call: false,
        settlement: Settlement::Failure,
    };
    admitted.admit("key-1", Some("call-old"));
    admitted.admit("key-2", Some("call-middle"));
    admitted.admit("key-2", Some("call-middle"));
    admitted.admit("key-1", None);
    admitted.admit("key-1", Some("call-new"));
    let oldest = Logged {
        call_id: Some("call-old"),
        ..failed
    };
    assert!(!admitted.settle("key-1", oldest));
    let middle = Logged {
        call_id: Some("call-middle"),
        ..failed
    };
    assert!(admitted.settle("key-2", middle));
    assert!(admitted.settle("key-2", middle));
    let newest = Logged {
        call_id: Some("call-new"),
        ..failed
    };
    assert!(admitted.settle("key-1", newest));
    assert!(admitted.settle("key-1", failed));
}

#[test]
fn legacy_keyless_retirement_skips_an_id_two_keys_hold() {
    let admitted = AdmittedCalls {
        ledger: Mutex::default(),
        capacity: 4_usize,
    };
    let shared = Logged {
        call_id: Some("call-shared"),
        tool_call: false,
        settlement: Settlement::Failure,
    };
    admitted.admit("key-1", Some("call-shared"));
    admitted.admit("key-2", Some("call-shared"));
    admitted.retire(shared);
    admitted.retire(Logged {
        call_id: None,
        ..shared
    });
    assert!(admitted.settle("key-1", shared));
    assert!(admitted.settle("key-2", shared));
}
