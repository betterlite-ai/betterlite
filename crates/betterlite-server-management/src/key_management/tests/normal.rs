#![cfg_attr(
    test,
    expect(
        clippy::too_many_lines,
        reason = "each case walks a route's decisions in order and asserts what the request and the fake saw, so splitting it would hide the sequence"
    )
)]

use betterlite_config::sections::key_access::KeyGeneration;
use betterlite_config::sections::org_admin_keys::Settings as OrgAdminKeySettings;

use super::*;

#[tokio::test]
async fn no_database500_both_routes() {
    let fake = Fake::default().without_database();
    let mut data = request("{}");
    let error = normal(&fake, &mut data, &admin(), &principal(true), None)
        .await
        .err()
        .unwrap();
    assert_eq!(error.message, DATABASE_MESSAGE);
    let mapped = fake.mapped();
    assert_eq!(mapped.len(), 1);
    let (status, detail) = http(&mapped[0]);
    assert_eq!(status, 500);
    assert_eq!(detail, &DetailValue::Error(DATABASE_MESSAGE.to_owned()));
    assert!(fake.steps().is_empty());

    let service_fake = Fake::default().without_database();
    let mut service_data = request("{}");
    let failure = service_fake
        .service(
            Some(&Teams { exists: true }),
            &mut service_data,
            &route(&admin(), &principal(true), None),
        )
        .await
        .err()
        .unwrap();
    let (service_status, service_detail) = http(&failure);
    assert_eq!(service_status, 500);
    assert_eq!(
        service_detail,
        &DetailValue::Error(DATABASE_MESSAGE.to_owned())
    );
    assert!(service_fake.steps().is_empty());
}

#[tokio::test]
async fn org_scope_before_hook() {
    let workspace = hook_workspace();
    let hook = load(&workspace, "sync_hook").await;
    let settings = KeyManagementSettings {
        org_admin: OrgAdminKeySettings {
            key_generation_disabled: true,
        },
        key_generation: KeyGeneration::default(),
        hook: Some(&hook),
    };
    let fake = Fake::default().with_generation(generated("sk-1"));
    let org_admin = caller(Some(UserRole::OrgAdmin), Some("org-admin"));
    let mut data = request("{}");
    let error = generate_key(
        &fake,
        &mut data,
        &route_with(&org_admin, &principal(true), settings.clone(), None),
    )
    .await
    .err()
    .unwrap();
    assert_eq!(error.message, KEY_GENERATION_DISABLED);
    let mapped = fake.mapped();
    let (status, detail) = http(&mapped[0]);
    assert_eq!(status, 403);
    assert_eq!(
        detail,
        &DetailValue::Error(KEY_GENERATION_DISABLED.to_owned())
    );
    assert!(fake.steps().is_empty());

    let mut service_data = request("{}");
    let failure = generate_service_account_key(
        &fake,
        Some(&Teams { exists: true }),
        &mut service_data,
        &route_with(&org_admin, &principal(true), settings, None),
    )
    .await
    .err()
    .unwrap();
    let (service_status, service_detail) = http(&failure);
    assert_eq!(service_status, 403);
    assert_eq!(
        service_detail,
        &DetailValue::Error(KEY_GENERATION_DISABLED.to_owned())
    );
    workspace.service.shutdown().await;
}

#[tokio::test]
async fn normal_max_budget_null_zero_negative_nonfinite() {
    let fake = Fake::default().with_generation(generated("sk-null"));
    let mut data = request(r#"{"max_budget": null}"#);
    let response = normal(&fake, &mut data, &admin(), &principal(true), None)
        .await
        .unwrap();
    assert_eq!(
        response
            .response
            .key
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap()
            .expose_secret(),
        "sk-null"
    );

    let zero_fake = Fake::default().with_generation(generated("sk-zero"));
    let mut zero_data = request(r#"{"max_budget": 0}"#);
    normal(&zero_fake, &mut zero_data, &admin(), &principal(true), None)
        .await
        .unwrap();

    let negative_fake = Fake::default();
    let mut negative_data = request(r#"{"max_budget": -1}"#);
    let error = normal(
        &negative_fake,
        &mut negative_data,
        &admin(),
        &principal(true),
        None,
    )
    .await
    .err()
    .unwrap();
    assert_eq!(
        error.message,
        "max_budget must be a non-negative finite number. Received: -1"
    );
    let mapped = negative_fake.mapped();
    let (status, detail) = http(&mapped[0]);
    assert_eq!(status, 400);
    assert_eq!(
        detail,
        &DetailValue::Error(
            "max_budget must be a non-negative finite number. Received: -1".to_owned()
        )
    );
    assert!(negative_fake.steps().is_empty());

    let nan = validate_budget(MAX_BUDGET, Some(GuardAmount::Nan)).unwrap_err();
    assert_eq!(
        CaughtFailure::from(nan),
        CaughtFailure::Http {
            status: 400,
            detail: DetailValue::Error(
                "max_budget must be a non-negative finite number. Received: nan".to_owned()
            )
        }
    );
    let infinite = validate_budget(MAX_BUDGET, Some(GuardAmount::PositiveInfinity)).unwrap_err();
    assert_eq!(
        CaughtFailure::from(infinite),
        CaughtFailure::Http {
            status: 400,
            detail: DetailValue::Error(
                "max_budget must be a non-negative finite number. Received: inf".to_owned()
            )
        }
    );
    let absent = request("{}");
    assert_eq!(guard_amount(absent.base.base.max_budget.as_ref()), None);
}

#[tokio::test]
async fn soft_budget_before_custom_hook() {
    let workspace = hook_workspace();
    let hook = load(&workspace, "sync_hook").await;
    let fake = Fake::default();
    let mut data = request(r#"{"soft_budget": -5}"#);
    let error = normal(&fake, &mut data, &admin(), &principal(true), Some(&hook))
        .await
        .err()
        .unwrap();
    assert_eq!(
        error.message,
        "soft_budget must be a non-negative finite number. Received: -5"
    );
    let mapped = fake.mapped();
    let (status, detail) = http(&mapped[0]);
    assert_eq!(status, 400);
    assert_eq!(
        detail,
        &DetailValue::Error(
            "soft_budget must be a non-negative finite number. Received: -5".to_owned()
        )
    );
    assert!(fake.steps().is_empty());

    let soft_fake = Fake::default();
    let mut soft_data = request(r#"{"team_id":"team-1","soft_budget": -5}"#);
    let failure = soft_fake
        .service(
            Some(&Teams { exists: true }),
            &mut soft_data,
            &route(&admin(), &principal(true), Some(&hook)),
        )
        .await
        .err()
        .unwrap();
    assert_eq!(
        failure,
        CaughtFailure::Failure {
            class: "ValueError",
            message: GENERATE_NOT_COROUTINE.to_owned(),
        }
    );
    assert!(soft_fake.mapped().is_empty());
    workspace.service.shutdown().await;
}

#[tokio::test]
async fn hook_absent_async_sync_and_malformed_result() {
    let workspace = hook_workspace();

    let absent_fake = Fake::default().with_generation(generated("sk-absent"));
    let mut absent_data = request("{}");
    normal(
        &absent_fake,
        &mut absent_data,
        &admin(),
        &principal(true),
        None,
    )
    .await
    .unwrap();

    let sync = load(&workspace, "sync_hook").await;
    let sync_fake = Fake::default();
    let mut sync_data = request("{}");
    let sync_error = normal(
        &sync_fake,
        &mut sync_data,
        &admin(),
        &principal(true),
        Some(&sync),
    )
    .await
    .err()
    .unwrap();
    assert_eq!(sync_error.message, GENERATE_NOT_COROUTINE);
    assert_eq!(
        sync_fake.mapped()[0],
        CaughtFailure::Failure {
            class: "ValueError",
            message: GENERATE_NOT_COROUTINE.to_owned(),
        }
    );

    let allow = load(&workspace, "allow_hook").await;
    let allow_fake = Fake::default().with_generation(generated("sk-allow"));
    let mut allow_data = request("{}");
    normal(
        &allow_fake,
        &mut allow_data,
        &admin(),
        &principal(true),
        Some(&allow),
    )
    .await
    .unwrap();
    assert_eq!(allow_fake.calls().len(), 1);

    let malformed = load(&workspace, "not_mapping").await;
    let malformed_fake = Fake::default();
    let mut malformed_data = request("{}");
    let malformed_error = normal(
        &malformed_fake,
        &mut malformed_data,
        &admin(),
        &principal(true),
        Some(&malformed),
    )
    .await
    .err()
    .unwrap();
    assert_eq!(
        malformed_error.message,
        "the custom key hook returned a value that is not a mapping"
    );
    assert_eq!(
        malformed_fake.mapped()[0],
        CaughtFailure::Failure {
            class: "Exception",
            message: "the custom key hook returned a value that is not a mapping".to_owned(),
        }
    );

    let bad_message = load(&workspace, "bad_message").await;
    let bad_message_fake = Fake::default();
    let mut bad_message_data = request("{}");
    let bad_message_error = normal(
        &bad_message_fake,
        &mut bad_message_data,
        &admin(),
        &principal(true),
        Some(&bad_message),
    )
    .await
    .err()
    .unwrap();
    assert_eq!(bad_message_error.message, "message must be a string");
    workspace.service.shutdown().await;
}

#[tokio::test]
async fn hook_decision_falsey_and_default_message() {
    let workspace = hook_workspace();

    let deny = load(&workspace, "deny_hook").await;
    let deny_fake = Fake::default();
    let mut deny_data = request("{}");
    let deny_error = normal(
        &deny_fake,
        &mut deny_data,
        &admin(),
        &principal(true),
        Some(&deny),
    )
    .await
    .err()
    .unwrap();
    assert_eq!(deny_error.message, DEFAULT_DENIAL);
    let mapped = deny_fake.mapped();
    let (status, detail) = http(&mapped[0]);
    assert_eq!(status, 403);
    assert_eq!(detail, &DetailValue::Text(DEFAULT_DENIAL.to_owned()));

    let deny_custom = load(&workspace, "deny_custom").await;
    let custom_fake = Fake::default();
    let mut custom_data = request(r#"{"team_id":"team-1"}"#);
    let failure = custom_fake
        .service(
            Some(&Teams { exists: true }),
            &mut custom_data,
            &route(&admin(), &principal(true), Some(&deny_custom)),
        )
        .await
        .err()
        .unwrap();
    let (custom_status, custom_detail) = http(&failure);
    assert_eq!(custom_status, 403);
    assert_eq!(custom_detail, &DetailValue::Text("no keys".to_owned()));

    let bad = load(&workspace, "bad_decision").await;
    let bad_fake = Fake::default();
    let mut bad_data = request("{}");
    let bad_error = normal(
        &bad_fake,
        &mut bad_data,
        &admin(),
        &principal(true),
        Some(&bad),
    )
    .await
    .err()
    .unwrap();
    assert_eq!(bad_error.message, "decision must be a boolean");
    assert_eq!(
        bad_fake.mapped()[0],
        CaughtFailure::Failure {
            class: "Exception",
            message: "decision must be a boolean".to_owned(),
        }
    );
    workspace.service.shutdown().await;
}

#[tokio::test]
async fn allowed_routes_presence_before_passthrough() {
    let fake = Fake::default();
    let mut data = request(
        r#"{"allowed_routes":["/chat/completions"],"allowed_passthrough_routes":["/v1/messages"]}"#,
    );
    let error = normal(
        &fake,
        &mut data,
        &caller(None, Some("caller")),
        &principal(false),
        None,
    )
    .await
    .err()
    .unwrap();
    assert_eq!(error.message, ALLOWED_ROUTES);
    let mapped = fake.mapped();
    let (status, detail) = http(&mapped[0]);
    assert_eq!(status, 403);
    assert_eq!(detail, &DetailValue::Error(ALLOWED_ROUTES.to_owned()));

    let null_fake = Fake::default();
    let mut null_data = request(r#"{"allowed_routes": null}"#);
    let null_error = normal(
        &null_fake,
        &mut null_data,
        &caller(None, Some("caller")),
        &principal(false),
        None,
    )
    .await
    .err()
    .unwrap();
    assert_eq!(null_error.message, ALLOWED_ROUTES);

    let admin_fake = Fake::default().with_generation(generated("sk-admin"));
    let mut admin_data = request(r#"{"allowed_routes":["/chat/completions"]}"#);
    normal(
        &admin_fake,
        &mut admin_data,
        &admin(),
        &principal(true),
        None,
    )
    .await
    .unwrap();

    let metadata_fake = Fake::default();
    let mut metadata_data = request(r#"{"metadata":{"allowed_passthrough_routes":true}}"#);
    let metadata_error = normal(
        &metadata_fake,
        &mut metadata_data,
        &caller(None, Some("caller")),
        &principal(false),
        None,
    )
    .await
    .err()
    .unwrap();
    assert_eq!(
        metadata_error.message,
        "Only proxy admins can set `metadata.allowed_passthrough_routes` on a key."
    );
    let passthrough = metadata_fake.mapped();
    let (passthrough_status, passthrough_detail) = http(&passthrough[0]);
    assert_eq!(passthrough_status, 403);
    assert_eq!(
        passthrough_detail,
        &DetailValue::Error(
            "Only proxy admins can set `metadata.allowed_passthrough_routes` on a key.".to_owned()
        )
    );

    let top_fake = Fake::default();
    let mut top_data = request(r#"{"allowed_passthrough_routes":["/v1/messages"]}"#);
    let top_error = normal(
        &top_fake,
        &mut top_data,
        &caller(None, Some("caller")),
        &principal(false),
        None,
    )
    .await
    .err()
    .unwrap();
    assert_eq!(
        top_error.message,
        "Only proxy admins can set `allowed_passthrough_routes` on a key."
    );
    assert!(top_fake.steps().is_empty());
}

#[tokio::test]
async fn nonadmin_owner_autoassign_warning() {
    let (logs, _guard) = capture(Level::WARN);
    let fake = Fake::default().with_generation(generated("sk-owned"));
    let mut data = request(r#"{"models":["gpt-4"]}"#);
    normal(
        &fake,
        &mut data,
        &caller(None, Some("caller")),
        &principal(false),
        None,
    )
    .await
    .unwrap();
    assert_eq!(data.base.base.user_id, Some(Some("caller".to_owned())));
    assert!(logs.contents().contains("auto-assigning user_id"));

    let admin_logs = capture(Level::WARN);
    let admin_fake = Fake::default().with_generation(generated("sk-admin"));
    let mut admin_data = request(r#"{"models":["gpt-4"]}"#);
    normal(
        &admin_fake,
        &mut admin_data,
        &admin(),
        &principal(true),
        None,
    )
    .await
    .unwrap();
    assert_eq!(admin_data.base.base.user_id, None);
    assert!(!admin_logs.0.contents().contains("auto-assigning user_id"));

    let null_fake = Fake::default().with_generation(generated("sk-null"));
    let mut null_data = request("{}");
    normal(
        &null_fake,
        &mut null_data,
        &caller(None, None),
        &principal(false),
        None,
    )
    .await
    .unwrap();
    assert_eq!(null_data.base.base.user_id, Some(None));
}

#[tokio::test]
async fn writer_team_lookup_parent_span_and_debug_failure() {
    let (logs, _guard) = capture(Level::DEBUG);
    let mut lookup_caller = caller(Some(UserRole::InternalUser), Some("member-1"));
    lookup_caller.parent_otel_span =
        Some(ParentOtelSpan::Json(JsonData::String("span-1".to_owned())));
    let fake = Fake::default().failing_lookup();
    let mut data = request(r#"{"team_id":"team-1"}"#);
    let error = normal(&fake, &mut data, &lookup_caller, &principal(false), None)
        .await
        .err()
        .unwrap();
    assert_eq!(
        error.message,
        "Team not found for team_id=team-1. Non-admin users cannot create keys for non-existent teams."
    );
    let lookups = fake.lookups.lock().unwrap().clone();
    assert_eq!(lookups.len(), 1);
    assert_eq!(lookups[0].0, "team-1");
    assert!(matches!(
        &lookups[0].1,
        Some(ParentOtelSpan::Json(JsonData::String(text))) if text.as_str() == "span-1"
    ));
    assert!(
        logs.contents()
            .contains("Error getting team object in `/key/generate`")
    );
    assert!(logs.contents().contains("entered /key/generate"));

    let admin_fake = Fake::default()
        .failing_lookup()
        .with_generation(generated("sk-admin"));
    let mut admin_data = request(r#"{"team_id":"team-1"}"#);
    normal(
        &admin_fake,
        &mut admin_data,
        &admin(),
        &principal(true),
        None,
    )
    .await
    .unwrap();
    assert_eq!(admin_fake.steps(), vec!["team_lookup:team-1", "generate"]);
    let calls = admin_fake.calls();
    assert!(calls[0].team.is_none());
}

#[tokio::test]
async fn admin_missing_team_continues_nonadmin400() {
    let fake = Fake::default()
        .failing_lookup()
        .with_generation(generated("sk-admin"));
    let mut data = request(r#"{"team_id":"team-1"}"#);
    normal(&fake, &mut data, &admin(), &principal(true), None)
        .await
        .unwrap();
    assert_eq!(fake.steps(), vec!["team_lookup:team-1", "generate"]);

    let service_fake = Fake::default()
        .failing_lookup()
        .with_generation(generated("sk-service"));
    let mut service_data = request(r#"{"team_id":"team-1"}"#);
    let response = service_fake
        .service(
            Some(&Teams { exists: true }),
            &mut service_data,
            &route(&admin(), &principal(true), None),
        )
        .await
        .unwrap();
    assert_eq!(service_fake.steps(), vec!["team_lookup:team-1", "generate"]);
    assert!(response.response.key.is_some());

    let nonadmin_fake = Fake::default().failing_lookup();
    let mut nonadmin_data = request(r#"{"team_id":"team-1"}"#);
    let nonadmin_error = normal(
        &nonadmin_fake,
        &mut nonadmin_data,
        &caller(Some(UserRole::InternalUser), Some("member-1")),
        &principal(false),
        None,
    )
    .await
    .err()
    .unwrap();
    assert_eq!(
        nonadmin_error.message,
        "Team not found for team_id=team-1. Non-admin users cannot create keys for non-existent teams."
    );
}

#[tokio::test]
async fn normal_policy_then_team_then_project_limits() {
    let fake = Fake::default()
        .with_team(team(r#"{"team_id":"team-1"}"#))
        .with_generation(generated("sk-ordered"));
    let mut data = request(r#"{"team_id":"team-1","project_id":"proj-1"}"#);
    normal(&fake, &mut data, &admin(), &principal(true), None)
        .await
        .unwrap();
    assert_eq!(
        fake.steps(),
        vec![
            "team_lookup:team-1",
            "team_limits",
            "project_limits:proj-1",
            "generate"
        ]
    );
    assert!(fake.calls()[0].team.is_some());

    let member_fake = Fake::default().with_team(team(r#"{"team_id":"team-1"}"#));
    let mut member_data = request(r#"{"team_id":"team-1","project_id":"proj-1"}"#);
    let member_error = normal(
        &member_fake,
        &mut member_data,
        &caller(Some(UserRole::InternalUser), Some("member-1")),
        &principal(false),
        None,
    )
    .await
    .err()
    .unwrap();
    assert_eq!(
        member_error.message,
        "user member-1 is not a member of team team-1"
    );
    assert_eq!(member_fake.steps(), vec!["team_lookup:team-1"]);
}

#[tokio::test]
async fn changed_by_forwarded_to_common_generation() {
    let normal_fake = Fake::default().with_generation(generated("sk-normal"));
    let mut normal_data = request("{}");
    let normal_settings = management_settings(None);
    generate_key(
        &normal_fake,
        &mut normal_data,
        &route_with(&admin(), &principal(true), normal_settings, Some("actor-1")),
    )
    .await
    .unwrap();
    assert_eq!(
        normal_fake.calls()[0].changed_by.as_deref(),
        Some("actor-1")
    );

    let service_fake = Fake::default()
        .with_team(team(r#"{"team_id":"team-1"}"#))
        .with_generation(generated("sk-service"));
    let mut service_data = request(r#"{"team_id":"team-1"}"#);
    let service_settings = management_settings(None);
    generate_service_account_key(
        &service_fake,
        Some(&Teams { exists: true }),
        &mut service_data,
        &route_with(
            &admin(),
            &principal(true),
            service_settings,
            Some("actor-2"),
        ),
    )
    .await
    .unwrap();
    assert_eq!(
        service_fake.calls()[0].changed_by.as_deref(),
        Some("actor-2")
    );

    let none_fake = Fake::default().with_generation(generated("sk-none"));
    let mut none_data = request("{}");
    normal(&none_fake, &mut none_data, &admin(), &principal(true), None)
        .await
        .unwrap();
    assert_eq!(none_fake.calls()[0].changed_by, None);
}

#[tokio::test]
async fn normal_catch_error_fields_service_no_local_wrapper() {
    let failure = CaughtFailure::Failure {
        class: "RuntimeError",
        message: "boom".to_owned(),
    };
    let fake = Fake::default().failing_generation(failure.clone());
    let mut data = request("{}");
    let error = normal(&fake, &mut data, &admin(), &principal(true), None)
        .await
        .err()
        .unwrap();
    assert_eq!(error.message, "boom");
    assert_eq!(error.error_type, "internal_server_error");
    assert_eq!(fake.mapped(), vec![failure.clone()]);

    let service_fake = Fake::default()
        .with_team(team(r#"{"team_id":"team-1"}"#))
        .failing_generation(failure.clone());
    let mut service_data = request(r#"{"team_id":"team-1"}"#);
    let caught = service_fake
        .service(
            Some(&Teams { exists: true }),
            &mut service_data,
            &route(&admin(), &principal(true), None),
        )
        .await
        .err()
        .unwrap();
    assert_eq!(caught, failure);
    assert!(service_fake.mapped().is_empty());

    let http_failure = CaughtFailure::Http {
        status: 409,
        detail: DetailValue::Text("stored row conflict".to_owned()),
    };
    let http_fake = Fake::default().failing_generation(http_failure.clone());
    let mut http_data = request("{}");
    let http_error = normal(&http_fake, &mut http_data, &admin(), &principal(true), None)
        .await
        .err()
        .unwrap();
    assert_eq!(http_error.message, "stored row conflict");
    assert_eq!(http_fake.mapped(), vec![http_failure]);
}

#[tokio::test]
async fn generation_order_partial_writes() {
    let fake = Fake::default()
        .with_team(team(r#"{"team_id":"team-1"}"#))
        .failing_generation(CaughtFailure::Failure {
            class: "ValueError",
            message: "the key row was written, then the budget failed".to_owned(),
        });
    let mut data = request(r#"{"team_id":"team-1","project_id":"proj-1"}"#);
    let error = normal(&fake, &mut data, &admin(), &principal(true), None)
        .await
        .err()
        .unwrap();
    assert_eq!(
        error.message,
        "the key row was written, then the budget failed"
    );
    assert_eq!(
        fake.steps(),
        vec![
            "team_lookup:team-1",
            "team_limits",
            "project_limits:proj-1",
            "generate"
        ]
    );
    assert_eq!(fake.calls().len(), 1);
    assert_eq!(fake.mapped().len(), 1);
}

#[tokio::test]
async fn generated_raw_key_authenticates_stored_hash_only() {
    let fake = Fake::default().with_generation(generated("sk-raw-secret"));
    let mut data = request("{}");
    let response = normal(&fake, &mut data, &admin(), &principal(true), None)
        .await
        .unwrap();
    assert_eq!(
        response
            .response
            .key
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap()
            .expose_secret(),
        "sk-raw-secret"
    );

    let service_fake = Fake::default()
        .with_team(team(r#"{"team_id":"team-1"}"#))
        .with_generation(generated("sk-service-secret"));
    let mut service_data = request(r#"{"team_id":"team-1"}"#);
    let service_response = service_fake
        .service(
            Some(&Teams { exists: true }),
            &mut service_data,
            &route(&admin(), &principal(true), None),
        )
        .await
        .unwrap();
    assert_eq!(
        service_response
            .response
            .key
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap()
            .expose_secret(),
        "sk-service-secret"
    );
}

#[tokio::test]
async fn source_management_effects_once() {
    let fake = Fake::default().with_generation(generated("sk-once"));
    let mut data = request("{}");
    normal(&fake, &mut data, &admin(), &principal(true), None)
        .await
        .unwrap();
    assert_eq!(fake.calls().len(), 1);
    assert!(fake.mapped().is_empty());

    let failing_fake = Fake::default().failing_generation(CaughtFailure::Failure {
        class: "RuntimeError",
        message: "generation failed".to_owned(),
    });
    let mut failing_data = request("{}");
    normal(
        &failing_fake,
        &mut failing_data,
        &admin(),
        &principal(true),
        None,
    )
    .await
    .err()
    .unwrap();
    assert_eq!(failing_fake.calls().len(), 1);
    assert_eq!(failing_fake.mapped().len(), 1);
}
