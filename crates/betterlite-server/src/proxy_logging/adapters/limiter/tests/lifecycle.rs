#[tokio::test]
async fn limiter_post_call_success_merges_rate_limit_headers() {
    let fixture = support::limiter_fixture();
    let auth = support::limited_auth();
    let mut data =
        support::data(r#"{"model":"gpt-test","litellm_call_id":"call-1","max_tokens":10}"#);
    support::admit_with_endpoint(
        &fixture,
        &auth,
        &mut data,
        CallType::Acompletion,
        EndpointType::Generic,
    )
    .await
    .expect("the request admits");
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
    let mut data =
        support::data(r#"{"model":"gpt-test","litellm_call_id":"call-1","max_tokens":10}"#);
    support::admit_with_endpoint(
        &fixture,
        &auth,
        &mut data,
        CallType::Acompletion,
        EndpointType::Generic,
    )
    .await
    .expect("the request admits");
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
    let mut data =
        support::data(r#"{"model":"gpt-test","litellm_call_id":"call-1","max_tokens":10}"#);
    support::admit_with_endpoint(
        &fixture,
        &auth,
        &mut data,
        CallType::Acompletion,
        EndpointType::Generic,
    )
    .await
    .expect("the request admits");
    let response =
        support::json_value(r#"{"_hidden_params":{"additional_headers":{"x-existing":"keep"}}}"#);
    let updated = success_hook(&fixture, &mut data, &auth, response.clone()).await;
    assert_eq!(updated, response);
}

#[tokio::test]
async fn limiter_post_call_success_creates_hidden_params_for_non_object_field() {
    let fixture = support::limiter_fixture();
    let auth = support::limited_auth();
    let mut data =
        support::data(r#"{"model":"gpt-test","litellm_call_id":"call-1","max_tokens":10}"#);
    support::admit_with_endpoint(
        &fixture,
        &auth,
        &mut data,
        CallType::Acompletion,
        EndpointType::Generic,
    )
    .await
    .expect("the request admits");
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

#[tokio::test]
async fn limiter_pre_call_walk_hands_endpoint_type_to_installed_hook() {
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
    let decisions = support::data(
        r#"{"model":"gpt-test","litellm_call_id":"call-decisions","messages":[{"role":"user","content":"hi"}]}"#,
    );
    let answered = pre_call
        .run(
            Some(&auth),
            Some(decisions),
            &[Arc::clone(&callback)],
            PreCallRequest {
                call_type: CallType::Acompletion,
                mode: PreCallMode::Full,
                endpoint_type: EndpointType::Decisions,
                logging: None,
            },
        )
        .await
        .expect("the decisions pre-call passes")
        .expect("the pre-call returns the request data");
    assert!(answered.get("max_tokens").is_none());
    let generic = support::data(
        r#"{"model":"gpt-test","litellm_call_id":"call-generic","messages":[{"role":"user","content":"hi"}]}"#,
    );
    let answered = pre_call
        .run(
            Some(&auth),
            Some(generic),
            &[callback],
            PreCallRequest {
                call_type: CallType::Acompletion,
                mode: PreCallMode::Full,
                endpoint_type: EndpointType::Generic,
                logging: None,
            },
        )
        .await
        .expect("the generic pre-call passes")
        .expect("the pre-call returns the request data");
    assert_eq!(
        answered.get("max_tokens").and_then(JsonValue::as_i64),
        Some(25_i64)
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
    let mut harness = testing::proxy_logging().expect("the test logging builds");
    let logging = Arc::get_mut(&mut harness.logging).expect("the harness owns its logging");
    logging.builtin_proxy_hooks = support_guardrails::stub_builtins();
    let fixture = support::limiter_fixture();
    let installed = Arc::clone(&fixture.set.callbacks.proxy_hook);
    logging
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
    let mut harness = testing::proxy_logging().expect("the test logging builds");
    let logging = Arc::get_mut(&mut harness.logging).expect("the harness owns its logging");
    logging.builtin_proxy_hooks = support_guardrails::stub_builtins();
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
    assert_eq!(identities.len(), 3_usize);
    let names: Vec<&str> = identities
        .iter()
        .map(|identity| identity.class_name.as_str())
        .collect();
    assert_eq!(names, vec!["prometheus", CLASS_NAME, CLASS_NAME]);
    let first = identities
        .get(1_usize)
        .expect("the success logger is second");
    let second = identities
        .get(2_usize)
        .expect("the failure logger is third");
    let phases: Vec<String> = identities
        .iter()
        .skip(1_usize)
        .map(|identity| {
            identity
                .attributes
                .get("phase")
                .map(Attribute::text)
                .expect("the limiter logger carries a phase")
        })
        .collect();
    assert_eq!(
        phases,
        vec![String::from("success"), String::from("failure")]
    );
    assert_ne!(first.key(), second.key());
    let plain = testing::proxy_logging().expect("the test logging builds");
    let mut empty_registry = CallbackRegistry::new(100_usize);
    plain.logging.register_limiter_loggers(&mut empty_registry);
    assert!(
        empty_registry
            .list_identities(CallbackList::Callbacks)
            .is_empty()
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
    let mut data =
        support::data(r#"{"model":"gpt-test","litellm_call_id":"call-1","max_tokens":10}"#);
    support::admit_with_endpoint(
        &fixture,
        &auth,
        &mut data,
        CallType::Acompletion,
        EndpointType::Generic,
    )
    .await
    .expect("the request admits");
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

#[tokio::test]
async fn limiter_batch_post_call_saves_and_refunds_terminal_statuses() {
    let cases = [
        ("completed", true),
        ("complete", true),
        ("failed", true),
        ("expired", true),
        ("cancelled", true),
        ("cancelling", true),
        ("in_progress", false),
        ("validating", false),
        ("finalizing", false),
        ("paused", false),
    ];
    futures_util::future::join_all(
        cases
            .into_iter()
            .map(|(status, refunded)| assert_terminal_status(status, refunded)),
    )
    .await;
}

async fn assert_terminal_status(status: &str, refunded: bool) {
    let store = Arc::new(support::RecordingBatchStore::default());
    let batch_store: Arc<dyn BatchEnqueuedTokenStore> = store.clone();
    let fixture = support::limiter_fixture_with_batch(batch_store);
    let auth = support::limited_auth();
    let mut data =
        support::data(r#"{"model":"gpt-test","litellm_call_id":"call-1","max_tokens":10}"#);
    support::admit_with_endpoint(
        &fixture,
        &auth,
        &mut data,
        CallType::Acompletion,
        EndpointType::Generic,
    )
    .await
    .expect("the request admits");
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
    let state = stash.state.lock().unwrap_or_else(PoisonError::into_inner);
    assert!(state.batch_enqueued_reservation.is_none());
}

#[tokio::test]
async fn limiter_batch_post_call_ignores_non_batch_response() {
    let store = Arc::new(support::RecordingBatchStore::default());
    let batch_store: Arc<dyn BatchEnqueuedTokenStore> = store.clone();
    let fixture = support::limiter_fixture_with_batch(batch_store);
    let auth = support::limited_auth();
    let mut data =
        support::data(r#"{"model":"gpt-test","litellm_call_id":"call-1","max_tokens":10}"#);
    support::admit_with_endpoint(
        &fixture,
        &auth,
        &mut data,
        CallType::Acompletion,
        EndpointType::Generic,
    )
    .await
    .expect("the request admits");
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
    let state = stash.state.lock().unwrap_or_else(PoisonError::into_inner);
    assert!(state.batch_enqueued_reservation.is_some());
}
