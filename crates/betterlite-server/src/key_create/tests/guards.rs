use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;

use crate::key_create::error::KeyCreateError;
use crate::key_create::tests::support::{Harness, caller_with_role, created, failure};
use crate::management_guards::error::ManagementGuardError;

fn error_detail(message: &str) -> JsonData {
    JsonData::Object(BTreeMap::from([(
        "error".to_owned(),
        JsonData::String(message.to_owned()),
    )]))
}

#[tokio::test]
async fn validation_order() {
    let harness = Harness {
        caller: caller_with_role(None),
        // ast-grep-ignore: no-default-struct-update - the test sets only the fields it reads
        ..Harness::default()
    };
    let error = failure(
        harness
            .create(r#"{"budget_duration": "not-a-duration", "throttle_on_budget_exceeded": true}"#)
            .await,
    );
    match &error {
        KeyCreateError::Guard(ManagementGuardError::BudgetDuration { .. }) => {}
        other @ KeyCreateError::Access(_)
        | other @ KeyCreateError::Guard(_)
        | other @ KeyCreateError::Limits(_)
        | other @ KeyCreateError::Delegation(_)
        | other @ KeyCreateError::Estimate(_)
        | other @ KeyCreateError::Budget(_)
        | other @ KeyCreateError::Policy(_)
        | other @ KeyCreateError::Permission(_)
        | other @ KeyCreateError::Alias(_)
        | other @ KeyCreateError::AliasUniqueness(_)
        | other @ KeyCreateError::Persistence(_)
        | other @ KeyCreateError::Decode(_)
        | other @ KeyCreateError::Http { .. }
        | other @ KeyCreateError::Internal { .. }
        | other @ KeyCreateError::WrongType { .. }
        | other @ KeyCreateError::MissingBudgetId => {
            panic!("expected the duration guard first, got {other:?}")
        }
    }
    harness.effects.log.lock().expect("log").clear();
    let throttle_error = failure(
        harness
            .create(r#"{"throttle_on_budget_exceeded": true}"#)
            .await,
    );
    let (throttle_status, throttle_detail) = throttle_error.failure().expect("an HTTP failure");
    assert_eq!(throttle_status, 403);
    assert_eq!(
        throttle_detail,
        error_detail("Only proxy admins can enable throttle_on_budget_exceeded on a key.")
    );
}

#[tokio::test]
async fn custom_prefix() {
    let harness = Harness::default();
    let error = failure(harness.create(r#"{"key": "not-sk-12345"}"#).await);
    let (status, detail) = error.failure().expect("an HTTP failure");
    assert_eq!(status, 400);
    assert_eq!(
        detail,
        error_detail("Invalid key format. LiteLLM Virtual Key must start with 'sk-'.")
    );
    assert!(!format!("{detail:?}").contains("not-"));
}

#[tokio::test]
async fn custom_min_length() {
    let harness = Harness::default();
    let error = failure(harness.create(r#"{"key": "sk-abc"}"#).await);
    let (status, detail) = error.failure().expect("an HTTP failure");
    assert_eq!(status, 400);
    assert_eq!(
        detail,
        error_detail("Invalid key format. LiteLLM Virtual Key must be at least 8 characters long.")
    );
    created(harness.create(r#"{"key": "sk-abcde"}"#).await);
    assert_eq!(harness.input().key.as_deref(), Some("sk-abcde"));
}

#[tokio::test]
async fn custom_key_not_echoed() {
    let harness = Harness::default();
    let key = created(harness.create(r#"{"key": "sk-abcdefgh"}"#).await);
    assert_eq!(harness.input().key.as_deref(), Some("sk-abcdefgh"));
    assert_eq!(
        key.response
            .response
            .key
            .as_ref()
            .and_then(Option::as_ref)
            .map(secrecy::ExposeSecret::expose_secret),
        Some("sk-plain")
    );
    assert_eq!(
        key.response
            .response
            .token
            .as_ref()
            .and_then(Option::as_ref)
            .map(secrecy::ExposeSecret::expose_secret),
        Some("hash-1")
    );
}

#[tokio::test]
async fn metadata_without_license() {
    let harness = Harness::default();
    created(
        harness
            .create(r#"{"metadata": {"tags": ["a"], "model_rpm_limit": {"m": 5}}}"#)
            .await,
    );
    let input = harness.input();
    let metadata = input.metadata.0.as_ref().expect("metadata");
    assert_eq!(
        metadata.get("tags"),
        Some(&JsonData::Array(vec![JsonData::String("a".to_owned())]))
    );
    assert!(metadata.contains_key("model_rpm_limit"));
}

#[tokio::test]
async fn tags_moved_once() {
    let harness = Harness::default();
    created(harness.create(r#"{"tags": ["a"]}"#).await);
    let input = harness.input();
    let metadata = input.metadata.0.as_ref().expect("metadata");
    assert_eq!(
        metadata.get("tags"),
        Some(&JsonData::Array(vec![JsonData::String("a".to_owned())]))
    );
}

#[tokio::test]
async fn preset_rechecked() {
    let harness = Harness {
        caller: caller_with_role(None),
        // ast-grep-ignore: no-default-struct-update - the test sets only the fields it reads
        ..Harness::default()
    };
    created(harness.create(r#"{"key_type": "llm_api"}"#).await);
    let input = harness.input();
    assert_eq!(input.key_type.as_deref(), Some("llm_api"));
    assert_eq!(input.allowed_routes, vec!["llm_api_routes".to_owned()]);
    let error = failure(harness.create(r#"{"key_type": "management"}"#).await);
    let (status, _detail) = error.failure().expect("an HTTP failure");
    assert_eq!(status, 403);
    created(harness.create(r#"{"allowed_routes": []}"#).await);
}

#[tokio::test]
async fn custom_policy_before_writes() {
    let mut harness = Harness::default();
    harness.effects.fail_at = Some("custom_policy");
    drop(failure(
        harness
            .create(r#"{"soft_budget": 5, "key_alias": "before-writes"}"#)
            .await,
    ));
    assert_eq!(
        harness.effects.steps(),
        vec![
            "end_user_budget",
            "output_token_estimates",
            "batch_limits",
            "custom_policy",
        ]
    );
    assert!(harness.effects.budgets.lock().expect("budgets").is_empty());
    assert!(harness.effects.inputs.lock().expect("inputs").is_empty());
}

#[tokio::test]
async fn guardrail_opt_out() {
    let harness = Harness::default();
    let error = failure(
        harness
            .create(r#"{"disable_global_guardrails": true}"#)
            .await,
    );
    let (status, detail) = error.failure().expect("an HTTP failure");
    assert_eq!(status, 403);
    assert_eq!(
        detail,
        error_detail("Only proxy admins can set `disable_global_guardrails` on a key.")
    );

    let flagged = Harness::default();
    let flagged_error = failure(
        flagged
            .create(r#"{"metadata": {"disable_global_guardrails": true}}"#)
            .await,
    );
    let (flagged_status, flagged_detail) = flagged_error.failure().expect("an HTTP failure");
    assert_eq!(flagged_status, 403);
    assert_eq!(
        flagged_detail,
        error_detail("Only proxy admins can set `disable_global_guardrails` on a key.")
    );

    let admin = Harness {
        principal: serde_json::from_str(
            r#"{"principal_type":"human","subject":"caller","auth_method":"api_key","roles":["platform_admin"]}"#,
        )
        .expect("an admin principal"),
        // ast-grep-ignore: no-default-struct-update - the test sets only the fields it reads
        ..Harness::default()
    };
    created(admin.create(r#"{"disable_global_guardrails": true}"#).await);
}

#[tokio::test]
async fn service_account_requires_a_team() {
    let no_team = Harness::default();
    created(
        no_team
            .create(r#"{"metadata": {"service_account_id": "sa-1"}}"#)
            .await,
    );
    assert!(no_team.effects.steps().contains(&"service_account_team"));

    let with_team = Harness::default();
    created(
        with_team
            .create(r#"{"team_id": "team-x", "metadata": {"service_account_id": "sa-1"}}"#)
            .await,
    );
    assert!(!with_team.effects.steps().contains(&"service_account_team"));

    let null_account = Harness::default();
    created(
        null_account
            .create(r#"{"metadata": {"service_account_id": null}}"#)
            .await,
    );
    assert!(
        !null_account
            .effects
            .steps()
            .contains(&"service_account_team")
    );
}
