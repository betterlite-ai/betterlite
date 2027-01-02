use super::{LimiterLoggers, register_phased_loggers};
use crate::guardrails::callback_caps::caps::IteratorKind;
use crate::guardrails::proxy_stream_wrapper::env::IteratorCall;
use crate::guardrails::proxy_stream_wrapper::error::{StreamWrapError, UpstreamError};
use crate::guardrails::unified_stream::StreamOutput;
use betterlite_core::guardrails::streaming_rewrite::shapes::{RequestData, StreamItem};
use futures_util::{StreamExt as _, stream};

#[tokio::test]
async fn limiter_post_call_success_merges_rate_limit_headers() {
    let fixture = support::limiter_fixture();
    let auth = support::limited_auth();
    let mut data = admit(&fixture, &auth, "call-1", 10).await;
    let slot = fixture.set.stashes.slot(Some("call-1"));
    support::set_rate_limit_response(&slot, 100_i64, 75_i64);
    let updated = success_hook(
        &fixture,
        &mut data,
        &auth,
        support::json_value(r#"{"_hidden_params":{"additional_headers":{"x-existing":"keep"}}}"#),
    )
    .await;
    assert_eq!(
        header_value(&updated, "x-existing").and_then(JsonValue::as_str),
        Some("keep")
    );
    assert_eq!(
        header_value(&updated, "x-ratelimit-api_key-remaining-tokens").and_then(JsonValue::as_i64),
        Some(75_i64)
    );
    assert_eq!(
        header_value(&updated, "x-ratelimit-api_key-limit-tokens").and_then(JsonValue::as_i64),
        Some(100_i64)
    );
}

#[tokio::test]
async fn limiter_post_call_success_leaves_response_without_hidden_params() {
    let fixture = support::limiter_fixture();
    let auth = support::limited_auth();
    let mut data = admit(&fixture, &auth, "call-1", 10).await;
    let slot = fixture.set.stashes.slot(Some("call-1"));
    support::set_rate_limit_response(&slot, 100_i64, 75_i64);
    let response = support::json_value(r#"{"id":"response-1"}"#);
    let updated = success_hook(&fixture, &mut data, &auth, response.clone()).await;
    assert_eq!(updated, response);
}

#[tokio::test]
async fn limiter_post_call_success_leaves_hidden_params_without_response_status() {
    let fixture = support::limiter_fixture();
    let auth = support::limited_auth();
    let mut data = support::data(r#"{"litellm_call_id":"call-1"}"#);
    let _slot = fixture.set.stashes.claim(Some("call-1"));
    let response = support::json_value(r#"{"_hidden_params":{"other":"keep"}}"#);
    let updated = success_hook(&fixture, &mut data, &auth, response.clone()).await;
    assert_eq!(updated, response);
}

#[tokio::test]
async fn limiter_post_call_success_creates_hidden_params_for_non_object_field() {
    let fixture = support::limiter_fixture();
    let auth = support::limited_auth();
    let mut data = admit(&fixture, &auth, "call-1", 10).await;
    let slot = fixture.set.stashes.slot(Some("call-1"));
    support::set_rate_limit_response(&slot, 100_i64, 75_i64);
    let updated = success_hook(
        &fixture,
        &mut data,
        &auth,
        support::json_value(r#"{"_hidden_params":"bad"}"#),
    )
    .await;
    assert_eq!(
        header_value(&updated, "x-ratelimit-api_key-remaining-tokens").and_then(JsonValue::as_i64),
        Some(75_i64)
    );
}

#[tokio::test]
async fn limiter_post_call_success_without_stash_leaves_response() {
    let fixture = support::limiter_fixture();
    let auth = support::limited_auth();
    let mut data = support::data(r#"{"model":"gpt-test","litellm_call_id":"missing"}"#);
    let response =
        support::json_value(r#"{"_hidden_params":{"additional_headers":{"x-existing":"keep"}}}"#);
    let updated = success_hook(&fixture, &mut data, &auth, response.clone()).await;
    assert_eq!(updated, response);
    assert!(fixture.set.stashes.is_empty());
}

#[rstest]
#[case::decisions(EndpointType::Decisions, None)]
#[case::generic(EndpointType::Generic, Some(25_i64))]
#[tokio::test]
async fn limiter_pre_call_walk_hands_endpoint_type_to_installed_hook(
    #[case] endpoint_type: EndpointType,
    #[case] expected: Option<i64>,
) {
    let harness = testing::proxy_logging().expect("the test logging builds");
    let pre_call = support_guardrails::guardrail_pre_call();
    let _previous = harness
        .logging
        .pre_call
        .write()
        .unwrap_or_else(PoisonError::into_inner)
        .replace(Arc::clone(&pre_call));
    let fixture = support::limiter_fixture();
    let callback = Arc::clone(&fixture.set.callbacks.proxy_hook);
    harness
        .logging
        .install_limiter(fixture.set)
        .expect("the limiter installs");
    let auth = support::key_auth("key-1");
    let data = support::data(
        r#"{"model":"gpt-test","litellm_call_id":"walk","messages":[{"role":"user","content":"hi"}]}"#,
    );
    let answered = pre_call
        .run(
            Some(&auth),
            Some(data),
            &[callback],
            PreCallRequest {
                call_type: HookCallType::Known(CallType::Acompletion),
                mode: PreCallMode::Full,
                endpoint_type,
                logging: None,
            },
        )
        .await
        .expect("the pre-call passes")
        .expect("the pre-call returns the request data");
    assert_eq!(
        answered.get("max_tokens"),
        expected.map(JsonValue::from).as_ref()
    );
}

#[tokio::test]
async fn limiter_second_install_limiter_fails() {
    let harness = testing::proxy_logging().expect("the test logging builds");
    let first = support::limiter_fixture();
    let installed = Arc::clone(&first.set.callbacks.proxy_hook);
    harness
        .logging
        .install_limiter(first.set)
        .expect("the first install succeeds");
    let second = support::limiter_fixture();
    let result = harness.logging.install_limiter(second.set);
    assert!(matches!(
        result,
        Err(ProxyLoggingError::LimiterAlreadyInstalled)
    ));
    let stored = harness
        .logging
        .limiter
        .get()
        .expect("the first limiter stays installed");
    assert!(Arc::ptr_eq(&stored.callbacks.proxy_hook, &installed));
}

#[tokio::test]
async fn limiter_register_builtin_hooks_answers_installed_limiter() {
    let harness = testing::proxy_logging().expect("the test logging builds");
    harness
        .logging
        .install_builtin_hooks(support_guardrails::stub_builtins())
        .expect("the stub builtins install");
    let fixture = support::limiter_fixture();
    let installed = Arc::clone(&fixture.set.callbacks.proxy_hook);
    harness
        .logging
        .install_limiter(fixture.set)
        .expect("the limiter installs");
    startup::init_callbacks(&harness.logging, Vec::new()).expect("the built-in hooks register");
    let mapped = callbacks::get_proxy_hook(&harness.logging, "parallel_request_limiter")
        .expect("the installed limiter is mapped");
    assert!(Arc::ptr_eq(&mapped, &installed));
    assert_eq!(mapped.class_name(), CLASS_NAME);
    let builtin = callbacks::get_proxy_hook(&harness.logging, "cache_control_check")
        .expect("the other built-in hooks are mapped");
    assert_eq!(builtin.class_name(), "cache_control_check");
    let listed = callbacks::callbacks(&harness.logging).await;
    assert_eq!(listed.len(), 8_usize);
    assert!(
        listed
            .iter()
            .any(|callback| Arc::ptr_eq(callback, &installed))
    );
}

#[tokio::test]
async fn limiter_register_builtin_hooks_falls_back_to_builtin_factory() {
    let harness = testing::proxy_logging().expect("the test logging builds");
    harness
        .logging
        .install_builtin_hooks(support_guardrails::stub_builtins())
        .expect("the stub builtins install");
    startup::init_callbacks(&harness.logging, Vec::new()).expect("the built-in hooks register");
    let mapped = callbacks::get_proxy_hook(&harness.logging, "parallel_request_limiter")
        .expect("the builtin limiter is mapped");
    assert_eq!(mapped.class_name(), "parallel_request_limiter");
    let listed = callbacks::callbacks(&harness.logging).await;
    assert_eq!(listed.len(), 8_usize);
}

#[test]
fn limiter_register_builtin_hooks_reports_missing_adapter() {
    let harness = testing::proxy_logging().expect("the test logging builds");
    let error = startup::init_callbacks(&harness.logging, Vec::new())
        .expect_err("a missing builtin limiter fails registration");
    assert!(matches!(
        error,
        RegistryError::UnavailableAdapter { name } if name == "parallel_request_limiter"
    ));
}

#[test]
fn limiter_register_limiter_loggers_registers_each_identity_once() {
    let harness = testing::proxy_logging_with_limiter().expect("the limiter harness builds");
    let mut registry = CallbackRegistry::new(100_usize);
    let _registered = registry.register(
        CallbackIdentity {
            class_name: String::from("prometheus"),
            attributes: IndexMap::new(),
        },
        CallbackSink::Tracing,
        CallbackList::Callbacks,
    );
    harness.logging.register_limiter_loggers(&mut registry);
    harness.logging.register_limiter_loggers(&mut registry);
    let identities = registry.list_identities(CallbackList::Callbacks);
    let [existing, success, failure] = identities else {
        panic!("the two limiter loggers should follow the existing callback");
    };
    assert_eq!(existing.class_name, "prometheus");
    assert_eq!(success, &logger_identity("success"));
    assert_eq!(failure, &logger_identity("failure"));
    assert_ne!(success.key(), failure.key());
    let plain = testing::proxy_logging().expect("the test logging builds");
    let mut empty_registry = CallbackRegistry::new(100_usize);
    plain.logging.register_limiter_loggers(&mut empty_registry);
    assert!(
        empty_registry
            .list_identities(CallbackList::Callbacks)
            .is_empty()
    );
}

#[rstest]
#[case::full(0, true)]
#[case::only_success(1, false)]
#[case::both(2, false)]
#[tokio::test]
async fn limiter_settles_success_once_at_callback_capacity(
    #[case] capacity: usize,
    #[case] inline: bool,
) {
    let fixture = support::limiter_fixture();
    let mut registry = CallbackRegistry::new(capacity);
    let loggers = LimiterLoggers::V3(&fixture.set.callbacks);
    register_phased_loggers(&mut registry, loggers);
    register_phased_loggers(&mut registry, loggers);
    let auth = support::limited_auth();
    let mut data = admit(&fixture, &auth, "charged", 10).await;
    assert_eq!(fixture.cache.active_slots(), 1);
    fixture.cache.clear_increments();
    let response = support::json_value(RESPONSE_USAGE);
    let _updated = success_hook(&fixture, &mut data, &auth, response).await;
    assert_eq!(fixture.set.stashes.is_empty(), inline);
    if !inline {
        assert!(fixture.cache.increments().is_empty());
        log_event(
            &fixture,
            true,
            usage_event(Some("charged"), Some(RESPONSE_USAGE), None),
        )
        .await;
    }
    assert!(fixture.set.stashes.is_empty());
    assert_eq!(fixture.cache.active_slots(), 0);
    let ops = fixture.cache.increments();
    assert_eq!(ops.len(), 2);
    assert_key_and_model_usage(&ops, "key-1", 10.0_f64, 20.0_f64);
}

#[rstest]
#[case::plain(COMBINED_USAGE)]
#[case::null_cache_count(r#"{"prompt_tokens":1,"completion_tokens":3,"total_tokens":4,"prompt_tokens_details":{"audio_tokens":1,"cached_tokens":null}}"#)]
#[tokio::test]
async fn limiter_uses_combined_usage_and_session_when_the_logger_is_full(#[case] usage: &str) {
    let fixture = support::limiter_fixture();
    let mut registry = CallbackRegistry::new(0);
    register_phased_loggers(&mut registry, LimiterLoggers::V3(&fixture.set.callbacks));
    let auth = support::limited_auth();
    let mut data = admit(&fixture, &auth, "session", 10).await;
    data.insert(
        "combined_usage_object".to_owned(),
        support::json_value(usage),
    );
    data.insert(
        "litellm_metadata".to_owned(),
        support::json_value(r#"{"agent_id":"editor","session_id":"draft"}"#),
    );
    fixture.cache.clear_increments();
    let _updated = success_hook(&fixture, &mut data, &auth, support::json_value("{}")).await;
    assert!(fixture.set.stashes.is_empty());
    let ops = fixture.cache.increments();
    assert_key_and_model_usage(&ops, "key-1", -6.0_f64, 4.0_f64);
    assert_eq!(
        increment(&ops, "{agent_session:editor:draft}:tokens"),
        (4.0_f64, Some(60))
    );
}

#[tokio::test]
async fn limiter_parallel_limiter_port_releases_installed_stash() {
    let harness = testing::proxy_logging().expect("the test logging builds");
    let before = harness.logging.parallel_limiter();
    assert!(before.parallel_request_limiter().is_none());
    let fixture = support::limiter_fixture();
    let cache = Arc::clone(&fixture.cache);
    let auth = support::limited_auth();
    let _data = admit(&fixture, &auth, "call-1", 10).await;
    assert_eq!(cache.active_slots(), 1_usize);
    harness
        .logging
        .install_limiter(fixture.set)
        .expect("the limiter installs");
    let port = harness.logging.parallel_limiter();
    let Some(ParallelLimiterHook::V3(handler)) = port.parallel_request_limiter() else {
        panic!("the v3 handler is installed");
    };
    handler
        .release_on_disconnect(&auth, Some("call-1"))
        .await
        .expect("the port releases the slot");
    assert_eq!(cache.active_slots(), 0_usize);
    let stored = harness
        .logging
        .limiter
        .get()
        .expect("the limiter stays installed");
    assert!(stored.stashes.is_empty());
}

#[rstest]
#[case::completed("completed", true)]
#[case::complete("complete", true)]
#[case::failed("failed", true)]
#[case::expired("expired", true)]
#[case::cancelled("cancelled", true)]
#[case::cancelling("cancelling", true)]
#[case::in_progress("in_progress", false)]
#[case::validating("validating", false)]
#[case::finalizing("finalizing", false)]
#[case::paused("paused", false)]
#[tokio::test]
async fn limiter_batch_post_call_saves_and_refunds_terminal_statuses(
    #[case] status: &str,
    #[case] refunded: bool,
) {
    let store = Arc::new(support::RecordingBatchStore::default());
    let batch_store: Arc<dyn BatchEnqueuedTokenStore> =
        Arc::<support::RecordingBatchStore>::clone(&store);
    let fixture = support::limiter_fixture_with_batch(batch_store);
    let auth = support::limited_auth();
    let mut data = admit(&fixture, &auth, "call-1", 10).await;
    let slot = fixture.set.stashes.slot(Some("call-1"));
    let stash = slot.get().expect("the slot holds a stash");
    stash
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .batch_enqueued_reservation = Some(support::batch_reservation(500_i64));
    let wire = format!(r#"{{"object":"batch","id":"batch-1","status":"{status}"}}"#);
    let _updated = success_hook(&fixture, &mut data, &auth, support::json_value(&wire)).await;
    assert_eq!(store.saved(), vec![String::from("batch-1")]);
    let refunded_records = store.refunded();
    assert_eq!(refunded_records.len(), usize::from(refunded));
    if refunded {
        let record = refunded_records
            .first()
            .expect("the terminal status refunds");
        assert_eq!(record.tokens, 500_i64);
    }
    let has_reservation = stash
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .batch_enqueued_reservation
        .is_some();
    assert!(!has_reservation);
}

#[tokio::test]
async fn limiter_batch_post_call_ignores_non_batch_response() {
    let store = Arc::new(support::RecordingBatchStore::default());
    let batch_store: Arc<dyn BatchEnqueuedTokenStore> =
        Arc::<support::RecordingBatchStore>::clone(&store);
    let fixture = support::limiter_fixture_with_batch(batch_store);
    let auth = support::limited_auth();
    let mut data = admit(&fixture, &auth, "call-1", 10).await;
    let slot = fixture.set.stashes.slot(Some("call-1"));
    let stash = slot.get().expect("the slot holds a stash");
    stash
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .batch_enqueued_reservation = Some(support::batch_reservation(500_i64));
    let _updated = success_hook(
        &fixture,
        &mut data,
        &auth,
        support::json_value(r#"{"id":"chat-1","object":"chat.completion"}"#),
    )
    .await;
    assert!(store.saved().is_empty());
    assert!(store.refunded().is_empty());
    let has_reservation = stash
        .state
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .batch_enqueued_reservation
        .is_some();
    assert!(has_reservation);
}

async fn admit_capped_stream() -> (support::LimiterFixture, JsonMap, UserAPIKeyAuth) {
    let fixture = support::limiter_fixture();
    let mut registry = CallbackRegistry::new(0);
    register_phased_loggers(&mut registry, LimiterLoggers::V3(&fixture.set.callbacks));
    let proxy = &fixture.set.callbacks.proxy_hook;
    assert!(!proxy.overrides().streaming.iterator);
    let auth = support::limited_auth();
    let mut data = support::data(
        r#"{"model":"gpt-test","max_tokens":10,"stream":true,"litellm_call_id":"stream"}"#,
    );
    let _admitted = proxy
        .pre_call(&auth, &mut data, HookCallType::Known(CallType::Acompletion))
        .await
        .unwrap();
    fixture.cache.clear_increments();
    (fixture, data, auth)
}

#[rstest]
#[case::complete(false)]
#[case::interrupted(true)]
#[tokio::test]
async fn limiter_waits_for_stream_success_at_capacity(#[case] interrupted: bool) {
    let (fixture, mut data, auth) = admit_capped_stream().await;
    let proxy = &fixture.set.callbacks.proxy_hook;
    let mut request: RequestData = serde_json::from_str(r#"{"litellm_call_id":"stream"}"#).unwrap();
    let key = BTreeMap::new();
    let call = IteratorCall {
        user_api_key_dict: &key,
        request_data: &mut request,
        kind: IteratorKind::Override,
        buffer_until_moderated_default: false,
    };
    let chunk = StreamItem::Json(serde_json::from_str(RESPONSE_USAGE).unwrap());
    let mut items = vec![Ok(chunk.clone())];
    if interrupted {
        items.push(Err(StreamWrapError::from(UpstreamError {
            message: "provider failed".to_owned(),
        })));
    }
    let mut output = proxy.iterator_hook(stream::iter(items).boxed(), call);
    assert_eq!(
        output.next().await.unwrap().unwrap(),
        StreamOutput::Item(chunk)
    );
    assert_eq!(fixture.cache.active_slots(), 1);
    if interrupted {
        let _failure = output.next().await.unwrap().unwrap_err();
        assert!(output.next().await.is_none());
        assert!(fixture.cache.increments().is_empty());
        let reply = failure_hook(&fixture, &mut data, &auth).await;
        assert!(matches!(reply, FailureReply::Original));
    } else {
        assert!(output.next().await.is_none());
        assert!(fixture.cache.increments().is_empty());
        settle_repeated_success(&fixture).await;
    }
    assert!(fixture.set.stashes.is_empty());
    assert_eq!(fixture.cache.active_slots(), 0);
}

async fn settle_repeated_success(fixture: &support::LimiterFixture) {
    let mut event = usage_event(Some("stream"), Some(RESPONSE_USAGE), None);
    event.stream = true;
    let logger = &fixture.set.callbacks.success;
    let completed = Arc::new(event);
    logger
        .async_log_success_event(Arc::clone(&completed))
        .await
        .unwrap();
    logger.async_log_success_event(completed).await.unwrap();
    let ops = fixture.cache.increments();
    assert_eq!(ops.len(), 2);
    assert_key_and_model_usage(&ops, "key-1", 10.0_f64, 20.0_f64);
}

#[tokio::test]
async fn limiter_stream_logger_alone_retires_the_completed_stash() {
    let fixture = support::limiter_fixture();
    let _data = admit(&fixture, &support::limited_auth(), "stream", 10).await;
    let mut event = usage_event(Some("stream"), Some(RESPONSE_USAGE), None);
    event.stream = true;
    log_event(&fixture, true, event).await;
    assert!(fixture.set.stashes.is_empty());
    assert_eq!(fixture.cache.active_slots(), 0);
}
