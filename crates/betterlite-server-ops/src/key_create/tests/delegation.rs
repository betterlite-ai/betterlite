use std::collections::BTreeMap;

use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use rust_decimal::Decimal;

use crate::key_create::tests::support::{Harness, caller_with_role, created, failure, team};

fn error_detail(message: &str) -> JsonData {
    JsonData::Object(BTreeMap::from([(
        "error".to_owned(),
        JsonData::String(message.to_owned()),
    )]))
}

#[tokio::test]
async fn cli_personal_explicit_budget() {
    let mut harness = Harness::default();
    let mut caller = caller_with_role(None);
    caller.is_session_token = true;
    harness.caller = caller;
    let error = failure(harness.create(r#"{"max_budget": 5}"#).await);
    let (status, detail) = error.failure().expect("an HTTP failure");
    assert_eq!(status, 400);
    assert_eq!(
        detail,
        error_detail(
            "max_budget (5.0) cannot be set without specifying team_id when using a CLI session token."
        )
    );
    assert_eq!(
        harness.effects.steps(),
        vec!["end_user_budget", "output_token_estimates", "batch_limits"]
    );
}

#[tokio::test]
async fn ui_explicit_team_exempt() {
    let mut harness = Harness::default();
    let mut caller = caller_with_role(None);
    caller.is_session_token = true;
    caller.team_id = Some("litellm-dashboard".to_owned());
    caller.user_max_budget = Some(Decimal::new(10, 0));
    harness.caller = caller;
    created(
        harness
            .create(r#"{"team_id": "team-x", "max_budget": 50}"#)
            .await,
    );
    let input = harness.input();
    assert_eq!(input.team_id.as_deref(), Some("team-x"));
    assert_eq!(input.key_max_budget, Some(Decimal::new(50, 0)));
}

#[tokio::test]
async fn delegation_ceiling_order() {
    let mut harness = Harness::default();
    let mut caller = caller_with_role(None);
    caller.team_id = Some("litellm-dashboard".to_owned());
    caller.user_max_budget = Some(Decimal::new(20, 0));
    caller.max_budget = Some(Decimal::new(5, 0));
    harness.caller = caller;
    created(harness.create(r#"{"max_budget": 10}"#).await);
    let error = failure(harness.create(r#"{"max_budget": 25}"#).await);
    let (status, detail) = error.failure().expect("an HTTP failure");
    assert_eq!(status, 400);
    assert_eq!(
        detail,
        error_detail("max_budget (25.0) cannot exceed the caller's own max_budget (20.0).")
    );

    let mut teamed = Harness::default();
    let mut teamed_caller = caller_with_role(None);
    teamed_caller.is_session_token = true;
    teamed.caller = teamed_caller;
    teamed.team = Some(team(r#"{"team_id": "team-y", "max_budget": 7}"#));
    let teamed_error = failure(teamed.create(r#"{"max_budget": 8}"#).await);
    let (teamed_status, teamed_detail) = teamed_error.failure().expect("an HTTP failure");
    assert_eq!(teamed_status, 400);
    assert_eq!(
        teamed_detail,
        error_detail("max_budget (8.0) cannot exceed the caller's own max_budget (7.0).")
    );
}

#[tokio::test]
async fn delegated_budget_over() {
    let mut harness = Harness::default();
    let mut caller = caller_with_role(None);
    caller.max_budget = Some(Decimal::new(5, 0));
    harness.caller = caller;
    let error = failure(harness.create(r#"{"max_budget": 6}"#).await);
    let (status, detail) = error.failure().expect("an HTTP failure");
    assert_eq!(status, 400);
    assert_eq!(
        detail,
        error_detail("max_budget (6.0) cannot exceed the caller's own max_budget (5.0).")
    );
    assert_eq!(harness.effects.steps().len(), 3);
    created(harness.create(r#"{"max_budget": 5}"#).await);
    assert_eq!(harness.input().key_max_budget, Some(Decimal::new(5, 0)));
}

#[tokio::test]
async fn budget_window_ceiling() {
    let mut harness = Harness::default();
    let mut caller = caller_with_role(None);
    caller.max_budget = Some(Decimal::new(5, 0));
    harness.caller = caller;
    let error = failure(
        harness
            .create(r#"{"budget_limits": [{"budget_duration": "1d", "max_budget": 6}]}"#)
            .await,
    );
    let (status, detail) = error.failure().expect("an HTTP failure");
    assert_eq!(status, 400);
    assert_eq!(
        detail,
        error_detail(
            "budget_limits entry max_budget (6) cannot exceed the caller's own max_budget (5)."
        )
    );

    let mut at_ceiling = Harness::default();
    let mut ceiling_caller = caller_with_role(None);
    ceiling_caller.max_budget = Some(Decimal::new(5, 0));
    at_ceiling.caller = ceiling_caller;
    created(
        at_ceiling
            .create(r#"{"budget_limits": [{"budget_duration": "1d", "max_budget": 5}]}"#)
            .await,
    );
}

#[tokio::test]
async fn permission_delegation() {
    let harness = Harness {
        caller: caller_with_role(None),
        // ast-grep-ignore: no-default-struct-update - the test sets only the fields it reads
        ..Harness::default()
    };
    let error = failure(
        harness
            .create(r#"{"permissions": {"mcp_servers": ["m"]}}"#)
            .await,
    );
    let (status, detail) = error.failure().expect("an HTTP failure");
    assert_eq!(status, 403);
    assert_eq!(
        detail,
        error_detail("Only proxy admins can set `permissions`.")
    );

    let admin = Harness::default();
    created(
        admin
            .create(r#"{"permissions": {"mcp_servers": ["m"]}}"#)
            .await,
    );
}

#[tokio::test]
async fn proxy_admin_ignores_ceilings() {
    let mut harness = Harness::default();
    harness.caller.user_max_budget = Some(Decimal::new(5, 0));
    harness.caller.max_budget = Some(Decimal::new(5, 0));
    harness.caller.user_role = Some(UserRole::ProxyAdmin);
    created(harness.create(r#"{"max_budget": 6}"#).await);
    assert_eq!(harness.input().key_max_budget, Some(Decimal::new(6, 0)));
}
