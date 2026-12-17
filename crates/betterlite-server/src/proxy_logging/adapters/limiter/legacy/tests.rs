#![cfg(test)]

mod construction;
mod facts;
mod lifecycle;
mod rejection;
mod support;

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::auth_limit_inputs::deployment::{
    DeploymentLimitCatalog as _, DeploymentLimitValue, DeploymentLimits,
};
use betterlite_auth::rejection_provider::{DeploymentSnapshot as _, ProviderResolution as _};
use betterlite_cache::dual_cache::Ttl;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::phases::{CallbackList, CallbackPhase};
use betterlite_models::decisions::Json;
use betterlite_models::resolution::ResolutionError;
use betterlite_rate_limit::legacy_completion_accounting::counter_cache::CounterCache as _;
use betterlite_rate_limit::legacy_completion_accounting::response_tokens::{
    CompletionResponse, ResponseUsage,
};
use betterlite_rate_limit::legacy_completion_accounting::success_event::UserApiKeyField;
use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::usage_cache::{
    LegacyCacheValue, LegacyUsageCache as _,
};
use indexmap::IndexMap;
use serde_json::Number;

use super::super::support_guardrails::stub_builtins;
use super::CLASS_NAME;
use super::cache::{LegacyDualCache, value_from_json, value_to_json};
use super::events;
use super::ports::{HandleDeploymentSnapshot, HandleProviderResolution};
use super::slot::InstalledLimiter;
use crate::api::proxy_endpoint_support::ParallelLimiterHooks as _;
use crate::proxy_logging::startup;
use crate::proxy_logging::state::{ProxyLoggingError, callbacks};
use crate::proxy_logging::testing;
use crate::proxy_router::handle::RouterHandle;
use support::{
    admit, admitted_count, assert_header, assert_rate_limit_rejection, auth, count, decision,
    delivered_event, details, entries, exception, expect_success_counters, failure_metadata_for,
    failure_metadata_only, fixture, fixture_with, flush_tasks, hashed_key, install_default_router,
    key_for, memory_cache, minute_counter, payload, payload_for_call, plain_delivery, read_counter,
    read_entry, request, requests_for, response, success_call, text, unnamed_admissions, v3_set,
};

#[tokio::test]
async fn legacy_second_concurrent_call_is_refused_and_admitted_after_success() {
    let fixture = fixture();
    let auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&auth);
    let mut data = request(r#"{"model":"gpt-test"}"#);
    admit(&mut data, &auth, &fixture.limiter)
        .await
        .expect("the first call admits");
    flush_tasks(&fixture.tasks).await;
    let refused = admit(&mut data, &auth, &fixture.limiter)
        .await
        .expect_err("the second concurrent call is refused");
    assert_rate_limit_rejection(refused);
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(
        read_counter(&fixture.limiter, &key).await,
        Some(minute_counter(1, 0, 1))
    );
    let metadata = entries(&[("user_api_key", Json::Text(hash))]);
    let call = success_call(
        IndexMap::new(),
        decision(r#"{"object":"chat.completion","usage":{"total_tokens":0}}"#),
    );
    let event = delivered_event(payload(None, None), metadata, &plain_delivery(), &fixture);
    fixture
        .limiter
        .success
        .async_log_success_call(Arc::new(event), call)
        .await
        .expect("the success logs");
    admit(&mut data, &auth, &fixture.limiter)
        .await
        .expect("the finished call frees the slot");
    flush_tasks(&fixture.tasks).await;
    assert_eq!(requests_for(&fixture.limiter, &key).await, 1);
}

#[tokio::test]
async fn legacy_pre_call_reads_global_cap_from_request_metadata() {
    let fixture = fixture();
    let auth = auth(r#"{"api_key":"key-1"}"#);
    let mut data = request(r#"{"model":"gpt-test","metadata":{"global_max_parallel_requests":1}}"#);
    let refused = admit(&mut data, &auth, &fixture.limiter)
        .await
        .expect_err("the global cap refuses the first call at one");
    assert_rate_limit_rejection(refused);
}

#[tokio::test]
async fn legacy_failed_call_frees_the_slot() {
    let fixture = fixture();
    let auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&auth);
    let mut data = request(r#"{"model":"gpt-test","litellm_call_id":"call-admitted"}"#);
    admit(&mut data, &auth, &fixture.limiter)
        .await
        .expect("the first call admits");
    flush_tasks(&fixture.tasks).await;
    let mut concurrent = request(r#"{"model":"gpt-test","litellm_call_id":"call-refused"}"#);
    let refused = admit(&mut concurrent, &auth, &fixture.limiter)
        .await
        .expect_err("the second concurrent call is refused");
    assert_eq!(exception(refused).code, "429");
    let metadata = failure_metadata_for(&data, &hash);
    let mut failed = payload_for_call("call-admitted", Some("upstream failed"));
    failed.id = String::from("chatcmpl-response");
    fixture
        .limiter
        .failure
        .async_log_failure_event(Arc::new(delivered_event(
            failed,
            metadata,
            &plain_delivery(),
            &fixture,
        )))
        .await
        .expect("the failure logs");
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
    assert_eq!(admitted_count(&fixture.limiter, "call-admitted"), 0_usize);
    assert_eq!(admitted_count(&fixture.limiter, "call-refused"), 0_usize);
    admit(&mut data, &auth, &fixture.limiter)
        .await
        .expect("the failed call frees the slot");
    flush_tasks(&fixture.tasks).await;
}

#[tokio::test]
async fn legacy_success_counts_response_tokens_in_minute_tpm() {
    let fixture = fixture();
    let auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&auth);
    let mut data = request(r#"{"model":"gpt-test"}"#);
    admit(&mut data, &auth, &fixture.limiter)
        .await
        .expect("the call admits");
    flush_tasks(&fixture.tasks).await;
    let metadata = entries(&[("user_api_key", Json::Text(hash.clone()))]);
    let call = success_call(
        IndexMap::new(),
        decision(r#"{"object":"chat.completion","usage":{"total_tokens":42}}"#),
    );
    let event = delivered_event(payload(None, None), metadata, &plain_delivery(), &fixture);
    fixture
        .limiter
        .success
        .async_log_success_call(Arc::new(event), call)
        .await
        .expect("the success logs");
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(
        read_counter(&fixture.limiter, &key).await,
        Some(minute_counter(0, 42, 1))
    );
}

#[tokio::test]
async fn legacy_catalog_reads_deployment_defaults_and_none_without_router() {
    let handle = Arc::new(RouterHandle::new(None));
    let fixture = fixture_with(Arc::clone(&handle));
    assert!(fixture.limiter.catalog.model_list("gpt-test").is_none());
    assert!(install_default_router(&handle));
    assert_eq!(
        fixture.limiter.catalog.model_list("gpt-test"),
        Some(vec![DeploymentLimits {
            default_api_key_rpm_limit: Some(DeploymentLimitValue::Integer(5)),
            default_api_key_tpm_limit: Some(DeploymentLimitValue::Integer(100)),
        }])
    );
    assert_eq!(
        fixture.limiter.catalog.model_list("unknown"),
        Some(Vec::new())
    );
    let auth = auth(r#"{"api_key":"key-1"}"#);
    let mut data = request(r#"{"model":"gpt-test"}"#);
    admit(&mut data, &auth, &fixture.limiter)
        .await
        .expect("the model limits admit");
    flush_tasks(&fixture.tasks).await;
    let Some(JsonValue::Object(metadata)) = data.get("metadata") else {
        panic!("the pre-call writes the metadata back");
    };
    assert_eq!(
        metadata.get("litellm-key-remaining-requests-gpt-test"),
        Some(&JsonValue::from(4_i64))
    );
    assert_eq!(
        metadata.get("litellm-key-remaining-tokens-gpt-test"),
        Some(&JsonValue::from(100_i64))
    );
}

#[test]
fn legacy_install_after_v3_fails() {
    let harness = testing::proxy_logging().expect("the test logging builds");
    assert!(harness.logging.limiter.get().is_none());
    assert!(
        harness
            .logging
            .parallel_limiter()
            .parallel_request_limiter()
            .is_none()
    );
    harness
        .logging
        .install_limiter(v3_set())
        .expect("the v3 limiter installs");
    assert!(harness.logging.limiter.get().is_some());
    let legacy = fixture();
    assert!(matches!(
        harness.logging.install_legacy_limiter(legacy.limiter),
        Err(ProxyLoggingError::LimiterAlreadyInstalled)
    ));
    assert!(matches!(
        harness.logging.limiter.inner.get(),
        Some(InstalledLimiter::V3(_))
    ));
    let mut registry = CallbackRegistry::new(100_usize);
    harness.logging.register_limiter_loggers(&mut registry);
    assert_eq!(
        registry.list_identities(CallbackList::Callbacks).len(),
        2_usize
    );
}

#[test]
fn legacy_install_rejects_both_kinds_of_replacement() {
    let harness = testing::proxy_logging().expect("the test logging builds");
    let original = fixture();
    let installed = Arc::clone(&original.limiter.proxy_hook);
    harness
        .logging
        .install_legacy_limiter(original.limiter)
        .expect("the legacy limiter installs");
    assert!(matches!(
        harness.logging.install_limiter(v3_set()),
        Err(ProxyLoggingError::LimiterAlreadyInstalled)
    ));
    let next = fixture();
    assert!(matches!(
        harness.logging.install_legacy_limiter(next.limiter),
        Err(ProxyLoggingError::LimiterAlreadyInstalled)
    ));
    assert!(harness.logging.limiter.get().is_none());
    let Some(InstalledLimiter::Legacy(stored)) = harness.logging.limiter.inner.get() else {
        panic!("the legacy limiter stays installed");
    };
    assert!(Arc::ptr_eq(&stored.proxy_hook, &installed));
}

#[tokio::test]
async fn legacy_register_builtin_hooks_answers_legacy_hook() {
    let mut harness = testing::proxy_logging().expect("the test logging builds");
    let logging = Arc::get_mut(&mut harness.logging).expect("the harness owns its logging");
    logging.builtin_proxy_hooks = stub_builtins();
    let legacy = fixture();
    let installed = Arc::clone(&legacy.limiter.proxy_hook);
    logging
        .install_legacy_limiter(legacy.limiter)
        .expect("the legacy limiter installs");
    startup::init_callbacks(&harness.logging, Vec::new()).expect("the built-in hooks register");
    let mapped = callbacks::get_proxy_hook(&harness.logging, "parallel_request_limiter")
        .expect("the legacy limiter is mapped");
    assert!(Arc::ptr_eq(&mapped, &installed));
    assert_eq!(mapped.class_name(), CLASS_NAME);
    let other = callbacks::get_proxy_hook(&harness.logging, "cache_control_check")
        .expect("the other built-in hooks are mapped");
    assert_eq!(other.class_name(), "cache_control_check");
    let listed = callbacks::callbacks(&harness.logging).await;
    assert_eq!(listed.len(), 8_usize);
    assert!(
        listed
            .iter()
            .any(|callback| Arc::ptr_eq(callback, &installed))
    );
}

#[test]
fn legacy_register_limiter_loggers_and_release_port() {
    let harness = testing::proxy_logging().expect("the test logging builds");
    let legacy = fixture();
    let shared = Arc::clone(&legacy.limiter.success);
    assert!(Arc::ptr_eq(&shared, &legacy.limiter.failure));
    harness
        .logging
        .install_legacy_limiter(legacy.limiter)
        .expect("the legacy limiter installs");
    let mut registry = CallbackRegistry::new(100_usize);
    harness.logging.register_limiter_loggers(&mut registry);
    harness.logging.register_limiter_loggers(&mut registry);
    let success_loggers = registry.loggers(CallbackPhase::Success);
    let failure_loggers = registry.loggers(CallbackPhase::Failure);
    assert!(matches!(success_loggers.as_slice(), [logger] if Arc::ptr_eq(logger, &shared)));
    assert!(matches!(failure_loggers.as_slice(), [logger] if Arc::ptr_eq(logger, &shared)));
    let success = super::logger_identity("success");
    let failure = super::logger_identity("failure");
    assert_ne!(success.key(), failure.key());
    assert_eq!(registry.list_identities(CallbackList::Success), &[success]);
    assert_eq!(registry.list_identities(CallbackList::Failure), &[failure]);
    assert!(
        harness
            .logging
            .parallel_limiter()
            .parallel_request_limiter()
            .is_none()
    );
}

#[test]
fn legacy_hook_reports_overrides_and_logger_flags() {
    let fixture = fixture();
    let hook = &fixture.limiter.proxy_hook;
    let overrides = hook.overrides();
    assert!(overrides.request.pre_call);
    assert!(overrides.post_call.success);
    assert!(!overrides.post_call.failure);
    assert!(!hook.is_base_logger());
    assert!(!hook.enforces_request_content());
    assert!(!hook.use_native_lifecycle_hooks());
    assert!(hook.guardrail().is_none());
    assert_eq!(hook.class_name(), CLASS_NAME);
    assert_eq!(fixture.limiter.success.callback_name(), CLASS_NAME);
    assert!(fixture.limiter.success.reads_call_details());
    assert_eq!(fixture.limiter.failure.callback_name(), CLASS_NAME);
    assert!(fixture.limiter.failure.reads_call_details());
}

#[tokio::test]
async fn legacy_post_call_success_adds_remaining_headers_and_preserves_hidden() {
    let fixture = fixture();
    let auth = auth(
        r#"{"api_key":"key-1","tpm_limit":100,"rpm_limit":10,"max_parallel_requests":2,"budget_reset_at":"2024-01-01T00:00:00"}"#,
    );
    let mut data = request(r#"{"model":"gpt-test"}"#);
    admit(&mut data, &auth, &fixture.limiter)
        .await
        .expect("the call admits");
    flush_tasks(&fixture.tasks).await;
    let original = response(
        r#"{"id":"r","_hidden_params":{"other":"keep","additional_headers":{"x-existing":"keep"}}}"#,
    );
    let updated = fixture
        .limiter
        .proxy_hook
        .post_call_success(&mut data, Some(&auth), original)
        .await
        .expect("the post-call runs")
        .expect("hidden params answer an updated response");
    assert_header(&updated, "x-existing", &text("keep"));
    assert_header(&updated, "x-ratelimit-remaining-requests", &count(9));
    assert_header(&updated, "x-ratelimit-limit-requests", &count(10));
    assert_header(&updated, "x-ratelimit-remaining-tokens", &count(100));
    assert_header(&updated, "x-ratelimit-limit-tokens", &count(100));
    let JsonValue::Object(fields) = &updated else {
        panic!("the updated response is an object");
    };
    let Some(JsonValue::Object(hidden)) = fields.get("_hidden_params") else {
        panic!("the hidden params stay an object");
    };
    assert_eq!(hidden.get("other"), Some(&JsonValue::from("keep")));
}

#[tokio::test]
async fn legacy_post_call_success_keeps_missing_hidden_and_needs_auth() {
    let fixture = fixture();
    let auth = auth(r#"{"api_key":"key-1"}"#);
    let mut data = request("{}");
    let unchanged = fixture
        .limiter
        .proxy_hook
        .post_call_success(&mut data, Some(&auth), response(r#"{"id":"r"}"#))
        .await
        .expect("the post-call runs");
    assert!(unchanged.is_none());
    let missing_auth = fixture
        .limiter
        .proxy_hook
        .post_call_success(&mut data, None, response(r#"{"_hidden_params":{}}"#))
        .await
        .expect_err("the post-call needs the authenticated key");
    assert_eq!(exception(missing_auth).code, "500");
}

#[tokio::test]
async fn legacy_post_call_success_reports_a_broken_counter() {
    let fixture = fixture();
    let auth = auth(r#"{"api_key":"key-1","rpm_limit":10}"#);
    let hash = hashed_key(&auth);
    let key = key_for(&fixture.limiter, &hash);
    fixture
        .limiter
        .handler
        .counters
        .set(&key, LegacyCacheValue::Count(1), 60, None)
        .await
        .expect("the broken counter is written");
    let mut data = request("{}");
    let error = fixture
        .limiter
        .proxy_hook
        .post_call_success(&mut data, Some(&auth), response(r#"{"_hidden_params":{}}"#))
        .await
        .expect_err("a bare number counter fails the post-call");
    assert_eq!(exception(error).code, "500");
}

#[tokio::test]
async fn legacy_success_hook_and_logger_clean_admission() {
    let fixture = fixture();
    let caller_auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&caller_auth);
    let mut data = request(r#"{"model":"gpt-test","litellm_call_id":"call-success"}"#);
    admit(&mut data, &caller_auth, &fixture.limiter)
        .await
        .expect("the call admits");
    flush_tasks(&fixture.tasks).await;
    assert_eq!(admitted_count(&fixture.limiter, "call-success"), 1_usize);
    let _updated = fixture
        .limiter
        .proxy_hook
        .post_call_success(
            &mut data,
            Some(&caller_auth),
            response(r#"{"_hidden_params":{}}"#),
        )
        .await
        .expect("the post-call runs");
    assert_eq!(admitted_count(&fixture.limiter, "call-success"), 1_usize);
    let call = success_call(
        details(r#"{"litellm_call_id":"call-success"}"#),
        decision(r#"{"object":"chat.completion","usage":{"total_tokens":0}}"#),
    );
    let event = delivered_event(
        payload_for_call("call-success", None),
        entries(&[("user_api_key", Json::Text(hash))]),
        &plain_delivery(),
        &fixture,
    );
    fixture
        .limiter
        .success
        .async_log_success_call(Arc::new(event), call)
        .await
        .expect("the success logs");
    assert_eq!(admitted_count(&fixture.limiter, "call-success"), 0_usize);
}

#[tokio::test]
async fn legacy_success_logger_settles_key_user_team_end_user_and_model_counters() {
    let fixture = fixture();
    let auth = auth(r#"{"api_key":"key-1","max_parallel_requests":2}"#);
    let hash = hashed_key(&auth);
    let mut data = request(r#"{"model":"gpt-test"}"#);
    admit(&mut data, &auth, &fixture.limiter)
        .await
        .expect("the call admits");
    flush_tasks(&fixture.tasks).await;
    let minute = fixture.limiter.handler.admission.handler.precise_minute();
    let metadata = entries(&[
        ("user_api_key", Json::Text(hash.clone())),
        ("user_api_key_user_id", Json::Text(String::from("user-1"))),
        ("user_api_key_team_id", Json::Text(String::from("team-1"))),
        (
            "user_api_key_metadata",
            decision(r#"{"model_rpm_limit":{"gpt-test":5}}"#),
        ),
    ]);
    let call_details =
        details(r#"{"user":"end-1","litellm_params":{"metadata":{"model_group":"gpt-test"}}}"#);
    let call = success_call(
        call_details,
        decision(r#"{"object":"chat.completion","usage":{"total_tokens":7}}"#),
    );
    let event = delivered_event(payload(None, None), metadata, &plain_delivery(), &fixture);
    fixture
        .limiter
        .success
        .async_log_success_call(Arc::new(event), call)
        .await
        .expect("the success logs");
    expect_success_counters(&fixture.limiter, &hash, &minute).await;
}

#[tokio::test]
async fn legacy_success_logger_ignores_payload_end_user_without_kwargs_user() {
    let fixture = fixture();
    let auth = auth(r#"{"api_key":"key-1","max_parallel_requests":2}"#);
    let hash = hashed_key(&auth);
    let mut data = request(r#"{"model":"gpt-test"}"#);
    admit(&mut data, &auth, &fixture.limiter)
        .await
        .expect("the call admits");
    flush_tasks(&fixture.tasks).await;
    let minute = fixture.limiter.handler.admission.handler.precise_minute();
    let metadata = entries(&[("user_api_key", Json::Text(hash.clone()))]);
    let call_details = details(r#"{"litellm_params":{"metadata":{"model_group":"gpt-test"}}}"#);
    let call = success_call(
        call_details,
        decision(r#"{"object":"chat.completion","usage":{"total_tokens":7}}"#),
    );
    fixture
        .limiter
        .success
        .async_log_success_call(
            Arc::new(delivered_event(
                payload(Some("end-1"), None),
                metadata,
                &plain_delivery(),
                &fixture,
            )),
            call,
        )
        .await
        .expect("the success logs");
    let key = format!("{hash}::{minute}::request_count");
    assert_eq!(
        read_counter(&fixture.limiter, &key).await,
        Some(minute_counter(0, 7, 1))
    );
    assert_eq!(
        read_entry(&fixture.limiter, &format!("end-1::{minute}::request_count")).await,
        None
    );
}

#[tokio::test]
async fn legacy_success_logger_ignores_an_event_without_user_api_key() {
    let fixture = fixture();
    let call = success_call(
        IndexMap::new(),
        decision(r#"{"object":"chat.completion","usage":{"total_tokens":5}}"#),
    );
    fixture
        .limiter
        .success
        .async_log_success_call(
            Arc::new(delivered_event(
                payload(None, None),
                IndexMap::new(),
                &plain_delivery(),
                &fixture,
            )),
            call,
        )
        .await
        .expect("the success logging never fails the caller");
    assert_eq!(
        read_entry(&fixture.limiter, "global_max_parallel_requests").await,
        None
    );
}

#[tokio::test]
async fn legacy_keyless_failures_retire_their_calls_and_release_nothing() {
    let fixture = fixture();
    let auth = auth(r#"{"api_key":"key-1","max_parallel_requests":2}"#);
    let mut first = request(r#"{"model":"gpt-test","litellm_call_id":"call-first"}"#);
    admit(&mut first, &auth, &fixture.limiter)
        .await
        .expect("the first call admits");
    let mut second = request(r#"{"model":"gpt-test","litellm_call_id":"call-second"}"#);
    admit(&mut second, &auth, &fixture.limiter)
        .await
        .expect("the second call admits");
    flush_tasks(&fixture.tasks).await;
    let hash = hashed_key(&auth);
    let key = key_for(&fixture.limiter, &hash);
    let first_failed = Arc::new(delivered_event(
        payload_for_call("call-first", Some("other")),
        failure_metadata_only(&first),
        &plain_delivery(),
        &fixture,
    ));
    fixture
        .limiter
        .failure
        .async_log_failure_event(first_failed)
        .await
        .expect("the first failure logs");
    let second_failed = Arc::new(delivered_event(
        payload_for_call("call-second", Some("other")),
        failure_metadata_only(&second),
        &plain_delivery(),
        &fixture,
    ));
    fixture
        .limiter
        .failure
        .async_log_failure_event(second_failed)
        .await
        .expect("the second failure logs");
    assert_eq!(requests_for(&fixture.limiter, &key).await, 2);
    assert_eq!(admitted_count(&fixture.limiter, "call-first"), 0_usize);
    assert_eq!(admitted_count(&fixture.limiter, "call-second"), 0_usize);
    assert_eq!(
        unnamed_admissions(&fixture.limiter, &hash),
        (0_usize, 0_usize)
    );
}

#[tokio::test]
async fn legacy_failure_logger_releases_key_and_global_slots() {
    let fixture = fixture();
    let auth = auth(r#"{"api_key":"key-1","max_parallel_requests":1}"#);
    let hash = hashed_key(&auth);
    let mut data = request(r#"{"model":"gpt-test","litellm_call_id":"call-admitted"}"#);
    admit(&mut data, &auth, &fixture.limiter)
        .await
        .expect("the call admits");
    flush_tasks(&fixture.tasks).await;
    let mut metadata = failure_metadata_for(&data, &hash);
    let _previous = metadata.insert(
        String::from("global_max_parallel_requests"),
        Json::Number(Number::from(5_i64)),
    );
    let global = Arc::new(delivered_event(
        payload_for_call("call-admitted", Some("other")),
        metadata,
        &plain_delivery(),
        &fixture,
    ));
    fixture
        .limiter
        .failure
        .async_log_failure_event(global)
        .await
        .expect("the failure logs");
    let key = key_for(&fixture.limiter, &hash);
    assert_eq!(requests_for(&fixture.limiter, &key).await, 0);
    assert_eq!(
        read_entry(&fixture.limiter, "global_max_parallel_requests").await,
        Some(LegacyCacheValue::Count(-1))
    );
    assert_eq!(admitted_count(&fixture.limiter, "call-admitted"), 0_usize);
}

#[tokio::test]
async fn legacy_dual_cache_round_trips_values_and_keeps_sixty_second_ttl() {
    let cache = memory_cache();
    let bridge = LegacyDualCache {
        cache: Arc::clone(&cache),
    };
    let counter = LegacyCacheValue::Counter(minute_counter(2, 30, 5));
    bridge
        .batch_set(&[(String::from("counter"), counter)], 60, None, false)
        .await
        .expect("the batch writes");
    let read = bridge
        .batch_get(
            &[
                None,
                Some(String::from("counter")),
                Some(String::from("missing")),
            ],
            None,
        )
        .await
        .expect("the batch reads")
        .expect("the batch answers");
    assert_eq!(read, vec![None, Some(counter), None]);
    assert_eq!(
        cache.async_get_ttl("counter").await.expect("the ttl reads"),
        Some(Ttl::Expiry(60.0_f64))
    );
    assert_eq!(
        bridge
            .batch_get(&[None], None)
            .await
            .expect("the empty batch reads"),
        Some(vec![None])
    );
}

#[tokio::test]
async fn legacy_dual_cache_increments_and_sets_scalars() {
    let cache = memory_cache();
    let bridge = LegacyDualCache { cache };
    bridge
        .increment("global", -1, None, true)
        .await
        .expect("the increment writes");
    assert_eq!(
        bridge
            .get("global", None, true)
            .await
            .expect("the counter reads"),
        Some(LegacyCacheValue::Count(-1))
    );
    bridge
        .set("bare", LegacyCacheValue::Count(7), 60, None)
        .await
        .expect("the counter writes");
    assert_eq!(
        bridge
            .get("bare", None, false)
            .await
            .expect("the counter reads"),
        Some(LegacyCacheValue::Count(7))
    );
}

#[test]
fn legacy_cache_parses_only_whole_numbers_and_complete_counters() {
    assert_eq!(value_from_json(&decision("1.5")), None);
    assert_eq!(value_from_json(&decision("{}")), None);
    assert_eq!(
        value_from_json(&decision(r#"{"current_requests":1,"current_tpm":2}"#)),
        None
    );
    assert_eq!(
        value_from_json(&decision(
            r#"{"current_requests":1,"current_tpm":2,"current_rpm":3}"#
        )),
        Some(LegacyCacheValue::Counter(minute_counter(1, 2, 3)))
    );
    assert_eq!(value_from_json(&decision("true")), None);
    assert_eq!(value_from_json(&decision("null")), None);
    assert_eq!(value_from_json(&decision(r#""text""#)), None);
    assert_eq!(value_from_json(&decision("[1]")), None);
    assert_eq!(
        value_from_json(&decision("7.0")),
        Some(LegacyCacheValue::Count(7))
    );
    assert_eq!(
        value_from_json(&decision(
            r#"{"current_requests":2.0,"current_tpm":3,"current_rpm":4,"extra":true}"#
        )),
        Some(LegacyCacheValue::Counter(minute_counter(2, 3, 4)))
    );
    assert_eq!(
        value_from_json(&decision(
            r#"{"current_requests":2.5,"current_tpm":3,"current_rpm":4}"#
        )),
        None
    );
}

#[test]
fn legacy_cache_encodes_counters_through_serde() {
    assert_eq!(value_to_json(&LegacyCacheValue::Count(-1)), decision("-1"));
    let encoded = value_to_json(&LegacyCacheValue::Counter(minute_counter(1, 2, 3)));
    let Json::Object(fields) = encoded else {
        panic!("the counter encodes as an object");
    };
    assert_eq!(fields.get("current_requests"), Some(&decision("1")));
    assert_eq!(fields.get("current_tpm"), Some(&decision("2")));
    assert_eq!(fields.get("current_rpm"), Some(&decision("3")));
}

#[test]
fn legacy_ports_need_the_router_and_read_its_catalog() {
    let handle = Arc::new(RouterHandle::new(None));
    let resolution = HandleProviderResolution {
        router: Arc::clone(&handle),
    };
    let snapshot = HandleDeploymentSnapshot {
        router: Arc::clone(&handle),
    };
    assert!(matches!(
        resolution.resolve("openai/gpt-4o-mini"),
        Err(ResolutionError::MissingProvider { .. })
    ));
    assert_eq!(snapshot.model_list().expect("the snapshot reads"), None);
    assert!(install_default_router(&handle));
    let rows = snapshot
        .model_list()
        .expect("the snapshot reads")
        .expect("the snapshot is installed");
    assert_eq!(rows.len(), 1_usize);
    let Json::Object(row) = &rows[0] else {
        panic!("the snapshot row is an object");
    };
    assert_eq!(
        row.get("model_name"),
        Some(&Json::Text(String::from("gpt-test")))
    );
    let resolved = resolution
        .resolve("openai/gpt-4o-mini")
        .expect("the provider resolves");
    assert_eq!(resolved.model, "gpt-4o-mini");
}

#[test]
fn legacy_events_parse_response_kinds() {
    assert_eq!(
        events::completion_response(&decision(
            r#"{"object":"chat.completion","usage":{"total_tokens":3}}"#
        )),
        CompletionResponse::Chat(Some(ResponseUsage { total_tokens: 3 }))
    );
    assert_eq!(
        events::completion_response(&decision(
            r#"{"object":"text_completion","usage":{"total_tokens":4}}"#
        )),
        CompletionResponse::TextCompletion(Some(ResponseUsage { total_tokens: 4 }))
    );
    assert_eq!(
        events::completion_response(&decision(r#"{"object":"list","usage":{"total_tokens":5}}"#)),
        CompletionResponse::Embedding(Some(ResponseUsage { total_tokens: 5 }))
    );
    assert_eq!(
        events::completion_response(&decision(
            r#"{"object":"response","usage":{"total_tokens":5}}"#
        )),
        CompletionResponse::Other
    );
    assert_eq!(
        events::completion_response(&decision("[]")),
        CompletionResponse::Other
    );
}

#[test]
fn legacy_events_parse_success_metadata_fields() {
    let metadata = entries(&[
        (
            "global_max_parallel_requests",
            Json::Number(Number::from(8_i64)),
        ),
        ("user_api_key", Json::Text(String::from("hashed"))),
        ("user_api_key_user_id", Json::Text(String::from("u"))),
        ("user_api_key_team_id", Json::Text(String::from("t"))),
    ]);
    let parsed = events::success_metadata(&metadata);
    assert_eq!(parsed.global_max_parallel_requests, Some(8_i64));
    assert_eq!(
        parsed.user_api_key,
        UserApiKeyField::Key(String::from("hashed"))
    );
    assert_eq!(parsed.user_api_key_user_id.as_deref(), Some("u"));
    assert_eq!(parsed.user_api_key_team_id.as_deref(), Some("t"));
}

#[test]
fn legacy_events_parse_success_metadata_maps() {
    let metadata = entries(&[
        (
            "user_api_key_model_max_budget",
            decision(r#"{"gpt-test":{"max_budget":1.5}}"#),
        ),
        ("user_api_key_metadata", decision(r#"{"a":true}"#)),
        ("user_api_key_team_metadata", decision(r#"{"t":null}"#)),
    ]);
    let parsed = events::success_metadata(&metadata);
    assert_eq!(
        parsed
            .user_api_key_model_max_budget
            .as_ref()
            .map(BTreeMap::len),
        Some(1_usize)
    );
    assert_eq!(
        parsed.user_api_key_metadata.get("a"),
        Some(&JsonData::Bool(true))
    );
    assert_eq!(
        parsed
            .user_api_key_team_metadata
            .as_ref()
            .and_then(|map| map.get("t")),
        Some(&JsonData::Null)
    );
}

#[test]
fn legacy_events_parse_missing_and_null_user_api_key() {
    let missing = events::success_metadata(&IndexMap::new());
    assert_eq!(missing.user_api_key, UserApiKeyField::Missing);
    assert!(missing.user_api_key_metadata.is_empty());
    let null_key = events::success_metadata(&entries(&[("user_api_key", Json::Null)]));
    assert_eq!(null_key.user_api_key, UserApiKeyField::Null);
}

#[test]
fn legacy_events_read_model_group_from_kwargs() {
    let meta = success_call(
        details(r#"{"litellm_params":{"metadata":{"model_group":"meta"}}}"#),
        Json::Null,
    );
    assert_eq!(events::model_group(&meta).as_deref(), Some("meta"));
    let nested = success_call(
        details(
            r#"{"litellm_metadata":null,"litellm_params":{"metadata":{"model_group":"meta"},"litellm_metadata":{"model_group":"nested"}}}"#,
        ),
        Json::Null,
    );
    assert_eq!(events::model_group(&nested).as_deref(), Some("nested"));
    let absent = success_call(IndexMap::new(), Json::Null);
    assert_eq!(events::model_group(&absent), None);
}
