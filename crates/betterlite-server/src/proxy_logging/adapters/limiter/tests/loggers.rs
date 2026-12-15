#[tokio::test]
async fn limiter_success_logger_uses_unmodelled_combined_usage() {
    let fixture = support::limiter_fixture();
    let auth = support::limited_auth();
    let mut first =
        support::data(r#"{"model":"gpt-test","litellm_call_id":"call-1","max_tokens":10}"#);
    let mut second =
        support::data(r#"{"model":"gpt-test","litellm_call_id":"call-2","max_tokens":10}"#);
    support::admit_with_endpoint(
        &fixture,
        &auth,
        &mut first,
        CallType::Acompletion,
        EndpointType::Generic,
    )
    .await
    .expect("the first request admits");
    support::admit_with_endpoint(
        &fixture,
        &auth,
        &mut second,
        CallType::Acompletion,
        EndpointType::Generic,
    )
    .await
    .expect("the second request admits");
    fixture.cache.clear_increments();
    log_event(
        &fixture,
        true,
        usage_event(
            Some("call-1"),
            Some(r#"{"id":"no-usage"}"#),
            Some(COMBINED_USAGE),
        ),
    )
    .await;
    log_event(
        &fixture,
        true,
        usage_event(
            Some("call-2"),
            Some(r#""plain-response""#),
            Some(COMBINED_USAGE),
        ),
    )
    .await;
    assert_eq!(fixture.cache.active_slots(), 0_usize);
    let ops = fixture.cache.increments();
    assert_eq!(ops.len(), 4_usize);
    ops.chunks_exact(2_usize)
        .for_each(|call| assert_key_and_model_usage(call, "key-1", -6.0_f64, 4.0_f64));
}

#[tokio::test]
async fn limiter_success_logger_prefers_response_usage() {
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
    fixture.cache.clear_increments();
    log_event(
        &fixture,
        true,
        usage_event(Some("call-1"), Some(RESPONSE_USAGE), Some(COMBINED_USAGE)),
    )
    .await;
    let ops = fixture.cache.increments();
    assert_eq!(ops.len(), 2_usize);
    assert_key_and_model_usage(&ops, "key-1", 10.0_f64, 20.0_f64);
}

#[tokio::test]
async fn limiter_success_logger_charges_agent_scopes() {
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
    fixture.cache.clear_increments();
    let metadata = IndexMap::from([(
        String::from("agent_id"),
        Json::Text(String::from("agent-1")),
    )]);
    log_event(
        &fixture,
        true,
        support::event(
            support::with_usage(support::payload(Some("call-1")), Some(RESPONSE_USAGE), None),
            metadata,
        ),
    )
    .await;
    let ops = fixture.cache.increments();
    assert_eq!(ops.len(), 4_usize);
    assert_key_and_model_usage(&ops, "key-1", 10.0_f64, 20.0_f64);
    assert_eq!(
        increment(&ops, "{agent:agent-1}:tokens"),
        (20.0_f64, Some(60))
    );
    assert_eq!(
        increment(&ops, "{agent_session:agent-1:session-1}:tokens"),
        (20.0_f64, Some(60))
    );
    let mut second =
        support::data(r#"{"model":"gpt-test","litellm_call_id":"call-2","max_tokens":10}"#);
    let auth_two = support::key_auth("key-2");
    support::admit_with_endpoint(
        &fixture,
        &auth_two,
        &mut second,
        CallType::Acompletion,
        EndpointType::Generic,
    )
    .await
    .expect("the second request admits");
    fixture.cache.clear_increments();
    let mut payload = support::payload(Some("call-2"));
    payload.session_id = String::new();
    payload.metadata.user_api_key_hash = Some(String::from("key-2"));
    let metadata = IndexMap::from([(
        String::from("agent_id"),
        Json::Text(String::from("agent-2")),
    )]);
    log_event(
        &fixture,
        true,
        support::event(
            support::with_usage(payload, Some(RESPONSE_USAGE), None),
            metadata,
        ),
    )
    .await;
    let ops = fixture.cache.increments();
    assert_eq!(ops.len(), 4_usize);
    assert_key_and_model_usage(&ops, "key-2", 10.0_f64, 20.0_f64);
    assert_eq!(
        increment(&ops, "{agent:agent-2}:tokens"),
        (20.0_f64, Some(60))
    );
    assert_eq!(
        increment(&ops, "{agent_session:agent-2:trace-1}:tokens"),
        (20.0_f64, Some(60))
    );
}

#[tokio::test]
async fn limiter_success_logger_ignores_blank_or_non_text_agent_id() {
    let values = [
        Json::Text(String::new()),
        support::decision_json("null"),
        support::decision_json("true"),
        support::decision_json("1"),
        support::decision_json("[]"),
        support::decision_json("{}"),
    ];
    futures_util::future::join_all(values.into_iter().map(assert_ignored_agent)).await;
}

async fn assert_ignored_agent(value: Json) {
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
    fixture.cache.clear_increments();
    let metadata = IndexMap::from([(String::from("agent_id"), value)]);
    log_event(
        &fixture,
        true,
        support::event(
            support::with_usage(support::payload(Some("call-1")), Some(RESPONSE_USAGE), None),
            metadata,
        ),
    )
    .await;
    let ops = fixture.cache.increments();
    assert_eq!(ops.len(), 2_usize);
    assert_key_and_model_usage(&ops, "key-1", 10.0_f64, 20.0_f64);
}

#[tokio::test]
async fn limiter_success_logger_charges_unowned_call_without_stash() {
    let fixture = support::limiter_fixture();
    fixture.cache.clear_increments();
    log_event(
        &fixture,
        true,
        usage_event(None, Some(RESPONSE_USAGE), None),
    )
    .await;
    let ops = fixture.cache.increments();
    assert_eq!(ops.len(), 1_usize);
    assert_eq!(
        increment(&ops, "{api_key:key-1}:tokens"),
        (20.0_f64, Some(60))
    );
}

#[tokio::test]
async fn limiter_child_usage_leaves_parent_reservation_and_slot_intact() {
    let fixture = support::limiter_fixture();
    let auth = support::limited_auth();
    let mut data =
        support::data(r#"{"model":"gpt-test","litellm_call_id":"parent","max_tokens":10}"#);
    support::admit_with_endpoint(
        &fixture,
        &auth,
        &mut data,
        CallType::Acompletion,
        EndpointType::Generic,
    )
    .await
    .expect("the parent request admits");
    fixture.cache.clear_increments();
    let mut child =
        support::with_usage(support::payload(Some("child")), Some(RESPONSE_USAGE), None);
    child.model_group = Some(String::from("child-group"));
    log_event(&fixture, true, support::event(child, IndexMap::new())).await;
    let ops = fixture.cache.increments();
    assert_eq!(ops.len(), 2_usize);
    assert_eq!(
        increment(&ops, "{api_key:key-1}:tokens"),
        (20.0_f64, Some(60))
    );
    assert_eq!(
        increment(&ops, "{model_per_key:key-1:child-group}:tokens"),
        (20.0_f64, Some(60))
    );
    assert_eq!(reserved(&fixture.set.stashes.slot(Some("parent"))), 10_i64);
    assert_eq!(fixture.cache.active_slots(), 1_usize);
    let _reply = failure_hook(&fixture, &mut data, &auth).await;
    assert_eq!(fixture.cache.active_slots(), 0_usize);
    assert!(fixture.set.stashes.is_empty());
}

#[tokio::test]
async fn limiter_success_logger_charges_identity_and_model_scopes() {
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
    fixture.cache.clear_increments();
    let mut payload =
        support::with_usage(support::payload(Some("call-1")), Some(RESPONSE_USAGE), None);
    payload.metadata.user_api_key_user_id = Some(String::from("user-1"));
    payload.metadata.user_api_key_team_id = Some(String::from("team-1"));
    payload.metadata.user_api_key_org_id = Some(String::from("org-1"));
    payload.metadata.user_api_key_project_id = Some(String::from("proj-1"));
    payload.metadata.user_api_key_end_user_id = Some(String::from("end-1"));
    payload.model_group = Some(String::from("group-1"));
    log_event(&fixture, true, support::event(payload, IndexMap::new())).await;
    let ops = fixture.cache.increments();
    assert_eq!(ops.len(), 10_usize);
    assert_eq!(
        increment(&ops, "{api_key:key-1}:tokens"),
        (10.0_f64, Some(60))
    );
    [
        "{user:user-1}:tokens",
        "{team:team-1}:tokens",
        "{team_member:team-1:user-1}:tokens",
        "{end_user:end-1}:tokens",
        "{organization:org-1}:tokens",
        "{model_per_key:key-1:gpt-test}:tokens",
        "{model_per_team:team-1:gpt-test}:tokens",
        "{model_per_organization:org-1:gpt-test}:tokens",
        "{model_per_project:proj-1:gpt-test}:tokens",
    ]
    .into_iter()
    .for_each(|key| assert_eq!(increment(&ops, key), (20.0_f64, Some(60))));
}

#[tokio::test]
async fn limiter_success_logger_skips_exempt_origin() {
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
    fixture.cache.clear_increments();
    let metadata = IndexMap::from([(
        String::from("internal_call_origin"),
        Json::Text(String::from("internal")),
    )]);
    log_event(
        &fixture,
        true,
        support::event(
            support::with_usage(support::payload(Some("call-1")), Some(RESPONSE_USAGE), None),
            metadata,
        ),
    )
    .await;
    assert!(fixture.cache.increments().is_empty());
}
