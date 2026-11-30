use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::OptionalPayload;
use betterlite_db::resource_rows::organization::OrganizationTable;
use rust_decimal::Decimal;

use crate::key_create::tests::support::{Harness, caller_with_role, created, failure, team};

fn organization(organization_id: &str) -> OrganizationTable {
    OrganizationTable {
        organization_id: Some(organization_id.to_owned()),
        organization_alias: None,
        budget_id: "organization-budget".to_owned(),
        spend: Decimal::ZERO,
        metadata: None,
        models: Vec::new(),
        model_spend: OptionalPayload::default(),
        created_by: "seed".to_owned(),
        updated_by: "seed".to_owned(),
        users: None,
        litellm_budget_table: None,
        object_permission: None,
        object_permission_id: None,
    }
}

#[tokio::test]
async fn soft_budget_first() {
    let mut harness = Harness::default();
    harness.effects.fail_at = Some("set_object_permission");
    drop(failure(harness.create(r#"{"soft_budget": 5}"#).await));
    assert_eq!(harness.effects.budgets.lock().expect("budgets").len(), 1);
    assert!(harness.effects.inputs.lock().expect("inputs").is_empty());
    assert_eq!(
        harness.effects.steps(),
        vec![
            "end_user_budget",
            "output_token_estimates",
            "batch_limits",
            "custom_policy",
            "create_soft_budget",
            "validate_resources",
            "set_object_permission",
        ]
    );
}

#[tokio::test]
async fn budget_tier_schedule() {
    let harness = Harness::default();
    let key = created(
        harness
            .create(
                r#"{"budget_id": "tier-1", "budget_duration": "1d", "soft_budget": 5, "model_max_budget": {"m": 2}}"#,
            )
            .await,
    );
    let input = harness.input();
    assert_eq!(input.budget_id.as_deref(), Some("budget-soft"));
    assert_eq!(input.key_budget_duration.as_deref(), Some("1d"));
    assert_eq!(input.soft_budget, Some(Decimal::new(5, 0)));
    assert_eq!(
        key.soft_budget.map(|amount| amount.0),
        Some(Decimal::new(5, 0))
    );
    {
        let budgets = harness.effects.budgets.lock().expect("budgets");
        assert_eq!(budgets[0].soft_budget, Decimal::new(5, 0));
        assert_eq!(
            budgets[0].model_max_budget.get("m"),
            Some(&JsonData::Number(serde_json::Number::from(2_i64)))
        );
        assert_eq!(budgets[0].created_by.as_deref(), Some("caller"));
    }

    let requested = Harness::default();
    created(requested.create(r#"{"budget_id": "tier-1"}"#).await);
    let requested_input = requested.input();
    assert_eq!(requested_input.budget_id.as_deref(), Some("tier-1"));
    assert_eq!(requested_input.key_budget_duration, None);
}

#[tokio::test]
async fn no_db_soft_budget() {
    let mut harness = Harness::default();
    harness.effects.database = false;
    let key = created(
        harness
            .create(r#"{"soft_budget": 5, "budget_id": "tier-9"}"#)
            .await,
    );
    assert!(!harness.effects.steps().contains(&"create_soft_budget"));
    assert_eq!(harness.input().budget_id.as_deref(), Some("tier-9"));
    assert_eq!(
        key.soft_budget.map(|amount| amount.0),
        Some(Decimal::new(5, 0))
    );
}

#[tokio::test]
async fn default_object_grants() {
    let mut harness = Harness::default();
    harness.defaults.object_permission = Some(BTreeMap::from([
        (
            "mcp_access_groups".to_owned(),
            JsonData::Array(vec![JsonData::String("group".to_owned())]),
        ),
        (
            "vector_stores".to_owned(),
            JsonData::Array(vec![JsonData::String("store".to_owned())]),
        ),
    ]));
    created(harness.create("{}").await);
    let saved = harness
        .effects
        .saved_permission
        .lock()
        .expect("saved")
        .clone()
        .expect("a permission object");
    assert_eq!(
        saved,
        JsonData::Object(BTreeMap::from([
            (
                "mcp_access_groups".to_owned(),
                JsonData::Array(vec![JsonData::String("group".to_owned())])
            ),
            (
                "vector_stores".to_owned(),
                JsonData::Array(vec![JsonData::String("store".to_owned())])
            ),
        ]))
    );
    assert_eq!(
        *harness
            .effects
            .resource_permission
            .lock()
            .expect("resource permission"),
        None
    );
}

#[tokio::test]
async fn caller_object_grants() {
    let caller_grants = Harness::default();
    created(
        caller_grants
            .create(r#"{"object_permission": {"mcp_access_groups": ["mine"]}}"#)
            .await,
    );
    let seen = caller_grants
        .effects
        .resource_permission
        .lock()
        .expect("resource permission")
        .clone()
        .expect("the caller permission");
    let expected = BTreeMap::from([(
        "mcp_access_groups".to_owned(),
        JsonData::Array(vec![JsonData::String("mine".to_owned())]),
    )]);
    assert_eq!(seen, JsonData::Object(expected.clone()));
    assert_eq!(caller_grants.input().object_permission, Some(expected));
}

#[tokio::test]
async fn organization_membership() {
    let harness = Harness {
        caller: caller_with_role(None),
        // ast-grep-ignore: no-default-struct-update - the test sets only the fields it reads
        ..Harness::default()
    };
    *harness.effects.organization.lock().expect("organization") = Some(organization("org-1"));
    created(harness.create(r#"{"organization_id": "org-1"}"#).await);
    let steps = harness.effects.steps();
    let assignment = steps
        .iter()
        .position(|step| *step == "validate_org_assignment")
        .expect("a membership check");
    let limits = steps
        .iter()
        .position(|step| *step == "org_limits")
        .expect("the organization limits");
    let persist = steps
        .iter()
        .position(|step| *step == "persist")
        .expect("the key write");
    assert!(assignment < limits);
    assert!(limits < persist);
}

#[tokio::test]
async fn organization_inheritance_and_admin_skip_membership() {
    let mut inherited_harness = Harness {
        caller: caller_with_role(None),
        // ast-grep-ignore: no-default-struct-update - the test sets only the fields it reads
        ..Harness::default()
    };
    inherited_harness.team = Some(team(r#"{"team_id": "team-y", "organization_id": "org-1"}"#));
    *inherited_harness
        .effects
        .organization
        .lock()
        .expect("organization") = Some(organization("org-1"));
    created(
        inherited_harness
            .create(r#"{"organization_id": "org-1"}"#)
            .await,
    );
    let inherited_steps = inherited_harness.effects.steps();
    assert!(!inherited_steps.contains(&"validate_org_assignment"));
    assert!(inherited_steps.contains(&"org_limits"));

    let admin_harness = Harness::default();
    *admin_harness
        .effects
        .organization
        .lock()
        .expect("organization") = Some(organization("org-1"));
    created(
        admin_harness
            .create(r#"{"organization_id": "org-1"}"#)
            .await,
    );
    let admin_steps = admin_harness.effects.steps();
    assert!(!admin_steps.contains(&"validate_org_assignment"));
    assert!(admin_steps.contains(&"org_limits"));
}

#[tokio::test]
async fn org_missing() {
    let harness = Harness::default();
    let error = failure(harness.create(r#"{"organization_id": "org-1"}"#).await);
    let (status, detail) = error.failure().expect("an HTTP failure");
    assert_eq!(status, 400);
    assert_eq!(
        detail,
        JsonData::String("Organization not found for organization_id=org-1".to_owned())
    );
}

#[tokio::test]
async fn response_key_and_hash() {
    let harness = Harness::default();
    let key = created(harness.create("{}").await);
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
    assert_eq!(
        key.response
            .response
            .token_id
            .as_ref()
            .and_then(Option::as_ref)
            .map(String::as_str),
        Some("hash-1")
    );
}

#[tokio::test]
async fn generated_hook_scheduled() {
    let harness = Harness {
        changed_by: Some("dashboard-user".to_owned()),
        // ast-grep-ignore: no-default-struct-update - the test sets only the fields it reads
        ..Harness::default()
    };
    created(harness.create(r#"{"key_alias": "hook-alias"}"#).await);
    assert_eq!(
        harness.events.scheduled(),
        vec![("hook-alias".to_owned(), Some("dashboard-user".to_owned()))]
    );
}
