#![cfg(test)]

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_logging::logging_success::recognized::MCP_TOOL_CALL_TYPE;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::usage_cache::LegacyCacheValue;
use indexmap::IndexMap;
use rstest::rstest;

use super::super::handler::RATE_LIMIT_REJECTION_MESSAGE;
use super::support::{
    FailureOptions, LegacyFixture, admit, admitted_count, assert_rate_limit_rejection, auth,
    deliver_failure, delivery_options, exception, failure_metadata_for, fixture, flush_tasks,
    hashed_key, key_for, read_entry, request, requests_for, run_pre_call, unnamed_admissions,
    upstream_error,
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
    assert_eq!(admitted_count(&fixture.limiter, "call-admitted"), 0_usize);
}

#[rstest]
#[case::error_fields_kept(&["messages"])]
#[case::error_str_excluded(&["error_str"])]
#[case::error_information_excluded(&["error_information"])]
#[case::every_error_field_excluded(&[
    "messages",
    "response",
    "error_str",
    "error_information",
    "litellm_call_id",
    "hidden_params",
])]
#[tokio::test]
async fn legacy_own_rejection_and_its_failure_logger_release_nothing(#[case] fields: &[&str]) {
    let (fixture, _auth, hash, _first, refused_data, refused) =
        admitted_pair("call-first", "call-refused").await;
    let metadata = failure_metadata_for(&refused_data, &hash);
    let excluded_fields = excluded(fields);
    let event = deliver_failure(
        &fixture,
        &refused,
        metadata,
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
    assert_eq!(admitted_count(&fixture.limiter, "call-first"), 1_usize);
    assert_eq!(admitted_count(&fixture.limiter, "call-refused"), 0_usize);
    assert_rate_limit_rejection(refused);
}

#[tokio::test]
async fn legacy_calls_sharing_a_key_release_only_their_own_slots() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":2}"#);
    let hash = hashed_key(&caller_auth);
    let first = admit_call(&fixture, &caller_auth, "call-first").await;
    let second = admit_call(&fixture, &caller_auth, "call-second").await;
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 2);
    let error = upstream_error("upstream failed");
    let first_options = delivery_options("call-first", &[]);
    let first_metadata = failure_metadata_for(&first, &hash);
    let _failed = deliver_failure(&fixture, &error, first_metadata.clone(), &first_options).await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
    assert_eq!(admitted_count(&fixture.limiter, "call-first"), 0_usize);
    assert_eq!(admitted_count(&fixture.limiter, "call-second"), 1_usize);
    let _repeated = deliver_failure(&fixture, &error, first_metadata, &first_options).await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
    let second_options = delivery_options("call-second", &[]);
    let second_metadata = failure_metadata_for(&second, &hash);
    let _other = deliver_failure(&fixture, &error, second_metadata, &second_options).await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
    assert_eq!(admitted_count(&fixture.limiter, "call-second"), 0_usize);
}

#[tokio::test]
async fn legacy_refused_call_reusing_an_active_call_id_keeps_that_slot() {
    let (fixture, _auth, hash, first, refused_data, refused) =
        admitted_pair("call-shared", "call-shared").await;
    assert_eq!(admitted_count(&fixture.limiter, "call-shared"), 1_usize);
    let options = delivery_options("call-shared", &[]);
    let _refused_event = deliver_failure(
        &fixture,
        &refused,
        failure_metadata_for(&refused_data, &hash),
        &options,
    )
    .await;
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
    assert_eq!(admitted_count(&fixture.limiter, "call-shared"), 1_usize);
    let error = upstream_error("upstream failed");
    let _active_event = deliver_failure(
        &fixture,
        &error,
        failure_metadata_for(&first, &hash),
        &options,
    )
    .await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
    assert_eq!(admitted_count(&fixture.limiter, "call-shared"), 0_usize);
    assert_rate_limit_rejection(refused);
}

#[tokio::test]
async fn legacy_active_failure_before_a_reused_id_refusal_failure_releases_once() {
    let (fixture, _auth, hash, first, refused_data, refused) =
        admitted_pair("call-shared", "call-shared").await;
    let options = delivery_options("call-shared", &[]);
    let error = upstream_error("upstream failed");
    let _active_event = deliver_failure(
        &fixture,
        &error,
        failure_metadata_for(&first, &hash),
        &options,
    )
    .await;
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
    assert_eq!(admitted_count(&fixture.limiter, "call-shared"), 1_usize);
    let refused_metadata = failure_metadata_for(&refused_data, &hash);
    let _refused_event =
        deliver_failure(&fixture, &refused, refused_metadata.clone(), &options).await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
    assert_eq!(admitted_count(&fixture.limiter, "call-shared"), 0_usize);
    let _repeated = deliver_failure(&fixture, &refused, refused_metadata, &options).await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
}

#[tokio::test]
async fn legacy_rejected_call_leaves_admission_empty() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":0}"#);
    let data = request(r#"{"model":"gpt-test","litellm_call_id":"call-refused"}"#);
    let _refused = run_pre_call(&fixture.limiter, &caller_auth, &data)
        .await
        .expect_err("the zero limit refuses the call");
    assert_eq!(admitted_count(&fixture.limiter, "call-refused"), 0_usize);
    let hash = hashed_key(&caller_auth);
    assert_eq!(
        unnamed_admissions(&fixture.limiter, &hash),
        (0_usize, 0_usize)
    );
}

#[tokio::test]
async fn legacy_refusal_with_nothing_in_flight_where_it_lands_is_not_counted() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":2}"#);
    let hash = hashed_key(&caller_auth);
    let first = admit_call(&fixture, &caller_auth, "call-first").await;
    let _second = admit_call(&fixture, &caller_auth, "call-second").await;
    let idless = request(r#"{"model":"gpt-test"}"#);
    let _refused = run_pre_call(&fixture.limiter, &caller_auth, &idless)
        .await
        .expect_err("the third call is refused at the cap");
    let error = upstream_error("upstream failed");
    let first_metadata = failure_metadata_for(&first, &hash);
    let first_options = delivery_options("call-first", &[]);
    let _first_failed = deliver_failure(&fixture, &error, first_metadata, &first_options).await;
    let admitted = run_pre_call(&fixture.limiter, &caller_auth, &idless)
        .await
        .expect("the freed slot admits a call without an id");
    flush_tasks(&fixture.tasks).await;
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 2);
    let idless_metadata = failure_metadata_for(&admitted, &hash);
    let idless_options = FailureOptions {
        call_type: MCP_TOOL_CALL_TYPE,
        ..delivery_options("logger-assigned-id", &[])
    };
    let _idless_failed = deliver_failure(&fixture, &error, idless_metadata, &idless_options).await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
    assert_eq!(
        unnamed_admissions(&fixture.limiter, &hash),
        (0_usize, 1_usize)
    );
}

#[tokio::test]
async fn legacy_delayed_named_rejection_leaves_a_later_mcp_admission_counted() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&caller_auth);
    let active = admit_call(&fixture, &caller_auth, "call-active").await;
    let refused_data = request(r#"{"model":"gpt-test","litellm_call_id":"call-refused"}"#);
    let refused = run_pre_call(&fixture.limiter, &caller_auth, &refused_data)
        .await
        .expect_err("the second call is refused at the cap");
    let error = upstream_error("upstream failed");
    let active_options = delivery_options("call-active", &[]);
    let active_metadata = failure_metadata_for(&active, &hash);
    let _active_failed = deliver_failure(&fixture, &error, active_metadata, &active_options).await;
    let idless = request(r#"{"model":"gpt-test"}"#);
    let precheck = run_pre_call(&fixture.limiter, &caller_auth, &idless)
        .await
        .expect("the freed slot admits an MCP precheck without an id");
    flush_tasks(&fixture.tasks).await;
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
    let refused_options = delivery_options("call-refused", &[]);
    let refused_metadata = failure_metadata_for(&refused_data, &hash);
    let _late = deliver_failure(&fixture, &refused, refused_metadata, &refused_options).await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
    let still_held = unnamed_admissions(&fixture.limiter, &hash);
    assert_eq!(still_held, (1_usize, 1_usize));
    let tool_options = FailureOptions {
        call_type: MCP_TOOL_CALL_TYPE,
        ..delivery_options("mcp-tool-call", &[])
    };
    let tool_metadata = failure_metadata_for(&precheck, &hash);
    let _tool_failed = deliver_failure(&fixture, &error, tool_metadata, &tool_options).await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
    let released = unnamed_admissions(&fixture.limiter, &hash);
    assert_eq!(released, (0_usize, 0_usize));
}

struct KeysSharingACallId {
    fixture: LegacyFixture,
    admitted_hash: String,
    admitted_failure: (ProxyHookError, IndexMap<String, Json>),
    busy_hash: String,
    refused_failure: (ProxyHookError, IndexMap<String, Json>),
}

// key A runs call-shared, key B is busy with call-busy and is refused when it reuses call-shared
async fn keys_sharing_a_call_id() -> KeysSharingACallId {
    let fixture = fixture();
    let admitted_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let busy_auth = auth(r#"{"api_key":"key-2","max_parallel_requests":1}"#);
    let admitted_hash = hashed_key(&admitted_auth);
    let busy_hash = hashed_key(&busy_auth);
    let _busy = admit_call(&fixture, &busy_auth, "call-busy").await;
    let shared = admit_call(&fixture, &admitted_auth, "call-shared").await;
    let refused_data = request(r#"{"model":"gpt-test","litellm_call_id":"call-shared"}"#);
    let refused = run_pre_call(&fixture.limiter, &busy_auth, &refused_data)
        .await
        .expect_err("the busy key refuses the shared call id");
    let admitted_metadata = failure_metadata_for(&shared, &admitted_hash);
    let refused_metadata = failure_metadata_for(&refused_data, &busy_hash);
    KeysSharingACallId {
        fixture,
        admitted_hash,
        admitted_failure: (upstream_error("upstream failed"), admitted_metadata),
        busy_hash,
        refused_failure: (refused, refused_metadata),
    }
}

#[tokio::test]
async fn legacy_admitted_failure_first_with_another_key_sharing_its_call_id() {
    let KeysSharingACallId {
        fixture,
        admitted_hash,
        admitted_failure,
        busy_hash,
        refused_failure,
    } = keys_sharing_a_call_id().await;
    let options = delivery_options("call-shared", &[]);
    let admitted_key = key_for(&fixture.limiter, &admitted_hash);
    let busy_key = key_for(&fixture.limiter, &busy_hash);
    let (admitted_error, admitted_metadata) = admitted_failure;
    let _admitted = deliver_failure(&fixture, &admitted_error, admitted_metadata, &options).await;
    assert_eq!(requests_for(&fixture.limiter, &admitted_key).await, 0);
    assert_eq!(requests_for(&fixture.limiter, &busy_key).await, 1);
    let (refused_error, refused_metadata) = refused_failure;
    let _refused = deliver_failure(&fixture, &refused_error, refused_metadata, &options).await;
    assert_eq!(requests_for(&fixture.limiter, &admitted_key).await, 0);
    assert_eq!(requests_for(&fixture.limiter, &busy_key).await, 1);
    assert_eq!(admitted_count(&fixture.limiter, "call-busy"), 1_usize);
}

#[tokio::test]
async fn legacy_refused_failure_first_with_another_key_sharing_its_call_id() {
    let KeysSharingACallId {
        fixture,
        admitted_hash,
        admitted_failure,
        busy_hash,
        refused_failure,
    } = keys_sharing_a_call_id().await;
    let options = delivery_options("call-shared", &[]);
    let admitted_key = key_for(&fixture.limiter, &admitted_hash);
    let busy_key = key_for(&fixture.limiter, &busy_hash);
    let (refused_error, refused_metadata) = refused_failure;
    let _refused = deliver_failure(&fixture, &refused_error, refused_metadata, &options).await;
    assert_eq!(requests_for(&fixture.limiter, &admitted_key).await, 1);
    assert_eq!(requests_for(&fixture.limiter, &busy_key).await, 1);
    let (admitted_error, admitted_metadata) = admitted_failure;
    let _admitted = deliver_failure(&fixture, &admitted_error, admitted_metadata, &options).await;
    assert_eq!(requests_for(&fixture.limiter, &admitted_key).await, 0);
    assert_eq!(requests_for(&fixture.limiter, &busy_key).await, 1);
    assert_eq!(admitted_count(&fixture.limiter, "call-busy"), 1_usize);
}

#[tokio::test]
async fn legacy_admitted_call_keeps_admission_without_failure_callback() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let _admitted = admit_call(&fixture, &caller_auth, "call-admitted").await;
    assert_eq!(admitted_count(&fixture.limiter, "call-admitted"), 1_usize);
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
    assert_eq!(admitted_count(&fixture.limiter, "call-first"), 1_usize);
    assert_eq!(admitted_count(&fixture.limiter, "call-second"), 0_usize);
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
    assert_eq!(admitted_count(&fixture.limiter, "call-admitted"), 0_usize);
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
    assert_eq!(admitted_count(&fixture.limiter, "global-1"), 1_usize);
    assert_eq!(admitted_count(&fixture.limiter, "global-2"), 1_usize);
    assert_eq!(admitted_count(&fixture.limiter, "global-3"), 0_usize);
    assert_rate_limit_rejection(refused);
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
async fn legacy_failure_logger_keeps_slot_when_rejection_gains_call_id_during_logging() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&caller_auth);
    let _active = admit_call(&fixture, &caller_auth, "call-active").await;
    let refused_data = request(r#"{"model":"gpt-test"}"#);
    let refused = run_pre_call(&fixture.limiter, &caller_auth, &refused_data)
        .await
        .expect_err("the second call is refused");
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
    assert_eq!(admitted_count(&fixture.limiter, "call-active"), 1_usize);
    assert_rate_limit_rejection(refused);
}
