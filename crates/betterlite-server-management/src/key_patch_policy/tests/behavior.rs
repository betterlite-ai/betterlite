use betterlite_auth::user_roles::UserRole;

use super::super::object_permission::with_validated_object_permission;
use super::support::{EndUserBehavior, Harness, McpBehavior, body, http_status, org, team, token};
use crate::key_management::error::{CaughtFailure, DetailValue};
use crate::team_fields::rows::GeneralSettingsMap;

fn member_budget_settings() -> GeneralSettingsMap {
    let value =
        serde_json::from_str(r#"{"team_admin_editable_team_fields":["member_key_budgets"]}"#)
            .expect("the setting fixture is JSON");
    GeneralSettingsMap::from_value(&value).expect("the setting fixture is a general settings map")
}

#[derive(Debug, PartialEq, Eq)]
enum Detail<'text> {
    Text(&'text str),
    Error(&'text str),
}

fn detail(failure: &CaughtFailure) -> Option<Detail<'_>> {
    match failure {
        CaughtFailure::Http {
            detail: DetailValue::Text(text),
            ..
        } => Some(Detail::Text(text)),
        CaughtFailure::Http {
            detail: DetailValue::Error(error),
            ..
        } => Some(Detail::Error(error)),
        CaughtFailure::Proxy(_) | CaughtFailure::Failure { .. } => None,
    }
}

#[tokio::test]
async fn validation_sequence_reads_in_source_order() {
    let harness = Harness::new(Some("caller"), None);
    let existing = token(r#"{"token":"hashed","user_id":"owner","created_by":"owner"}"#);
    let mut data = body(r#"{"key":"hashed"}"#);
    harness
        .validate(&mut data, &existing)
        .await
        .expect("the patch is allowed");
    assert_eq!(
        harness.script.events(),
        vec![
            String::from("common_access:owner"),
            String::from("team_route:"),
            String::from("end_user_budget::"),
            String::from("key_admin_access:/key/update:hashed"),
            String::from("access_groups::0"),
        ]
    );
}

#[tokio::test]
async fn mcp_grant_denied() {
    let mut harness = Harness::new(Some("owner"), None);
    harness.script.mcp = McpBehavior::Deny;
    let existing = token(r#"{"token":"hashed","user_id":"owner","created_by":"owner"}"#);
    let mut data = body(r#"{"key":"hashed","object_permission":{"mcp_servers":["srv"]}}"#);
    let failure = harness
        .validate(&mut data, &existing)
        .await
        .expect_err("the denied grant stops the update");
    assert_eq!(http_status(&failure), Some(403));
    assert_eq!(detail(&failure), Some(Detail::Error("MCP access denied")));
    assert_eq!(
        harness.script.events().last(),
        Some(&String::from("mcp_servers:0"))
    );
}

#[tokio::test]
async fn permission_normalization_replaces_the_stored_servers() {
    let mut harness = Harness::new(Some("owner"), None);
    harness.script.mcp = McpBehavior::Normalize;
    let existing = token(r#"{"token":"hashed","user_id":"owner","created_by":"owner"}"#);
    let mut data = body(r#"{"key":"hashed","object_permission":{"mcp_servers":["srv"]}}"#);
    harness
        .validate(&mut data, &existing)
        .await
        .expect("the patch is allowed");
    let permission = data
        .base
        .object_permission()
        .expect("the normalized permission stays on the request");
    let json = serde_json::to_value(permission).expect("the permission serializes");
    assert_eq!(
        json["mcp_servers"],
        serde_json::json!(["normalized-server"])
    );
}

#[tokio::test]
async fn unchanged_team_grandfathers_the_stored_permission() {
    let mut harness = Harness::new(Some("admin"), Some(UserRole::ProxyAdmin));
    harness
        .script
        .teams
        .insert(String::from("team-1"), team("team-1", None));
    let existing = token(
        r#"{"token":"hashed","user_id":"owner","team_id":"team-1",
        "object_permission":{"object_permission_id":"op-1","mcp_servers":["srv"]}}"#,
    );
    let mut data = body(r#"{"key":"hashed","object_permission":{"mcp_servers":["srv"]}}"#);
    harness
        .validate(&mut data, &existing)
        .await
        .expect("the unchanged team keeps the stored grant");
    assert!(
        harness
            .script
            .events()
            .contains(&String::from("mcp_servers:1"))
    );
}

#[tokio::test]
async fn changed_team_drops_grandfathering() {
    let mut harness = Harness::new(Some("admin"), Some(UserRole::ProxyAdmin));
    harness
        .script
        .teams
        .insert(String::from("team-2"), team("team-2", None));
    let existing = token(
        r#"{"token":"hashed","user_id":"owner","team_id":"team-1",
        "object_permission":{"object_permission_id":"op-1","mcp_servers":["srv"]}}"#,
    );
    let mut data =
        body(r#"{"key":"hashed","team_id":"team-2","object_permission":{"mcp_servers":["srv"]}}"#);
    harness
        .validate(&mut data, &existing)
        .await
        .expect("a team move drops the stored grant");
    assert!(
        harness
            .script
            .events()
            .contains(&String::from("mcp_servers:0"))
    );
}

#[tokio::test]
async fn with_validated_object_permission_returns_the_normalized_request() {
    let mut harness = Harness::new(Some("owner"), None);
    harness.script.mcp = McpBehavior::Normalize;
    let existing = token(r#"{"token":"hashed","user_id":"owner","created_by":"owner"}"#);
    let data = body(r#"{"key":"hashed","object_permission":{"mcp_servers":["srv"]}}"#);
    let deps = harness.deps();
    let updated = with_validated_object_permission(&data, None, &existing, &deps)
        .await
        .expect("the permission validates");
    assert_eq!(
        serde_json::to_value(
            updated
                .base
                .object_permission()
                .expect("the permission is set")
        )
        .expect("the permission serializes")["mcp_servers"],
        serde_json::json!(["normalized-server"])
    );
}

#[tokio::test]
async fn with_validated_object_permission_keeps_a_request_without_one() {
    let harness = Harness::new(Some("owner"), None);
    let existing = token(r#"{"token":"hashed","user_id":"owner","created_by":"owner"}"#);
    let data = body(r#"{"key":"hashed"}"#);
    let deps = harness.deps();
    let updated = with_validated_object_permission(&data, None, &existing, &deps)
        .await
        .expect("the request is passed through");
    assert!(updated.base.object_permission().is_none());
    assert!(harness.script.events().is_empty());
}

#[tokio::test]
async fn team_admin_requires_the_opt_in_setting() {
    let mut harness = Harness::new(Some("caller"), None);
    harness
        .script
        .teams
        .insert(String::from("team-1"), team("team-1", Some("caller")));
    let existing =
        token(r#"{"token":"hashed","user_id":"owner","team_id":"team-1","created_by":"owner"}"#);
    let mut data = body(r#"{"key":"hashed","max_budget":50}"#);
    let failure = harness
        .validate(&mut data, &existing)
        .await
        .expect_err("member budget editing is off");
    assert_eq!(http_status(&failure), Some(403));
    assert!(matches!(detail(&failure), Some(Detail::Text(_))));
    assert_eq!(harness.script.events(), vec![String::from("team:team-1")]);
}

#[tokio::test]
async fn team_admin_opt_in_reaches_the_member_budget_route() {
    let mut harness = Harness::new(Some("caller"), None);
    harness.settings = member_budget_settings();
    harness
        .script
        .teams
        .insert(String::from("team-1"), team("team-1", Some("caller")));
    let existing =
        token(r#"{"token":"hashed","user_id":"owner","team_id":"team-1","created_by":"owner"}"#);
    let mut data = body(r#"{"key":"hashed","max_budget":50}"#);
    harness
        .validate(&mut data, &existing)
        .await
        .expect("the team admin edits the budget");
    let events = harness.script.events();
    assert!(events.contains(&String::from("common_access:caller")));
    assert!(events.contains(&String::from(
        "key_admin_access:/key/update (max_budget/spend):hashed"
    )));
}

#[tokio::test]
async fn budget_change_gate_uses_the_budget_route() {
    let harness = Harness::new(Some("owner"), Some(UserRole::Customer));
    let existing =
        token(r#"{"token":"hashed","user_id":"owner","created_by":"owner","max_budget":10}"#);
    let mut data = body(r#"{"key":"hashed","max_budget":50}"#);
    harness
        .validate(&mut data, &existing)
        .await
        .expect("the owner changes the budget");
    assert!(harness.script.events().contains(&String::from(
        "key_admin_access:/key/update (max_budget/spend):hashed"
    )));
}

#[tokio::test]
async fn creator_after_reassignment_is_not_the_creator() {
    let harness = Harness::new(Some("creator"), None);
    let existing = token(r#"{"token":"hashed","user_id":"owner","created_by":"creator"}"#);
    let mut data = body(r#"{"key":"hashed"}"#);
    harness
        .validate(&mut data, &existing)
        .await
        .expect("the admin access allows the patch");
    assert!(
        harness
            .script
            .events()
            .contains(&String::from("key_admin_access:/key/update:hashed"))
    );
}

#[tokio::test]
async fn project_detach_requires_the_admin_route() {
    let harness = Harness::new(Some("owner"), None);
    let existing =
        token(r#"{"token":"hashed","user_id":"owner","created_by":"owner","project_id":"p1"}"#);
    let mut data = body(r#"{"key":"hashed","project_id":null}"#);
    harness
        .validate(&mut data, &existing)
        .await
        .expect("the detach is allowed");
    assert!(
        harness
            .script
            .events()
            .contains(&String::from("key_admin_access:/key/update:hashed"))
    );
    assert!(
        !harness
            .script
            .events()
            .iter()
            .any(|event| event.starts_with("project_key_limits"))
    );
}

#[tokio::test]
async fn omitted_models_still_check_project_limits() {
    let harness = Harness::new(Some("owner"), None);
    let existing =
        token(r#"{"token":"hashed","user_id":"owner","created_by":"owner","project_id":"p1"}"#);
    let mut data = body(r#"{"key":"hashed"}"#);
    harness
        .validate(&mut data, &existing)
        .await
        .expect("the patch is allowed");
    assert!(
        harness
            .script
            .events()
            .iter()
            .any(|event| event.starts_with("project_key_limits:p1"))
    );
}

#[tokio::test]
async fn explicit_null_models_skip_project_limits() {
    let harness = Harness::new(Some("owner"), None);
    let existing =
        token(r#"{"token":"hashed","user_id":"owner","created_by":"owner","project_id":"p1"}"#);
    let mut data = body(r#"{"key":"hashed","models":null}"#);
    harness
        .validate(&mut data, &existing)
        .await
        .expect("the patch is allowed");
    assert!(
        !harness
            .script
            .events()
            .iter()
            .any(|event| event.starts_with("project_key_limits"))
    );
}

#[tokio::test]
async fn project_reassignment_is_rejected() {
    let harness = Harness::new(Some("owner"), None);
    let existing =
        token(r#"{"token":"hashed","user_id":"owner","created_by":"owner","project_id":"p1"}"#);
    let mut data = body(r#"{"key":"hashed","project_id":"p2"}"#);
    let failure = harness
        .validate(&mut data, &existing)
        .await
        .expect_err("a project move is not supported");
    assert_eq!(http_status(&failure), Some(400));
    assert_eq!(
        detail(&failure),
        Some(Detail::Text(
            "Project reassignment is not supported. Use null to detach the key."
        ))
    );
}

#[tokio::test]
async fn org_throughput_triggers_org_limits() {
    let mut harness = Harness::new(Some("caller"), None);
    harness
        .script
        .orgs
        .insert(String::from("org-1"), org("org-1"));
    let existing = token(r#"{"token":"hashed","user_id":"owner","created_by":"owner"}"#);
    let mut data = body(r#"{"key":"hashed","organization_id":"org-1","tpm_limit":5}"#);
    harness
        .validate(&mut data, &existing)
        .await
        .expect("the org limits allow the patch");
    let events = harness.script.events();
    assert!(events.contains(&String::from("org_assignment:caller:org-1")));
    assert!(events.contains(&String::from("org:org-1")));
    assert!(events.contains(&String::from("org_key_limits:org-1")));
}

#[tokio::test]
async fn missing_org_is_a_text_400() {
    let harness = Harness::new(Some("caller"), None);
    let existing = token(r#"{"token":"hashed","user_id":"owner","created_by":"owner"}"#);
    let mut data = body(r#"{"key":"hashed","organization_id":"org-1","tpm_limit":5}"#);
    let failure = harness
        .validate(&mut data, &existing)
        .await
        .expect_err("the org does not exist");
    assert_eq!(http_status(&failure), Some(400));
    assert_eq!(
        detail(&failure),
        Some(Detail::Text(
            "Organization not found for organization_id=org-1"
        ))
    );
}

#[tokio::test]
async fn team_move_without_router_is_an_error_400() {
    let mut harness = Harness::new(Some("admin"), Some(UserRole::ProxyAdmin));
    harness.router = false;
    harness
        .script
        .teams
        .insert(String::from("team-2"), team("team-2", None));
    let existing = token(r#"{"token":"hashed","user_id":"owner","team_id":"team-1"}"#);
    let mut data = body(r#"{"key":"hashed","team_id":"team-2"}"#);
    let failure = harness
        .validate(&mut data, &existing)
        .await
        .expect_err("a team move needs the router");
    assert_eq!(http_status(&failure), Some(400));
    assert_eq!(
        detail(&failure),
        Some(Detail::Error(
            "LLM router not found. Please set it up by passing in a valid config.yaml or adding models via the UI."
        ))
    );
}

#[tokio::test]
async fn team_move_without_team_object_is_an_error_500() {
    let harness = Harness::new(Some("admin"), Some(UserRole::ProxyAdmin));
    let existing = token(r#"{"token":"hashed","user_id":"owner","team_id":"team-1"}"#);
    let mut data = body(r#"{"key":"hashed","team_id":"team-2"}"#);
    let failure = harness
        .validate(&mut data, &existing)
        .await
        .expect_err("a team move needs the team row");
    assert_eq!(http_status(&failure), Some(500));
    assert_eq!(
        detail(&failure),
        Some(Detail::Error(
            "Team object not found for team change validation"
        ))
    );
}

#[tokio::test]
async fn new_team_for_a_non_admin_is_a_text_400() {
    let harness = Harness::new(Some("caller"), None);
    let existing = token(r#"{"token":"hashed","user_id":"owner","created_by":"owner"}"#);
    let mut data = body(r#"{"key":"hashed","team_id":"team-9"}"#);
    let failure = harness
        .validate(&mut data, &existing)
        .await
        .expect_err("only an admin assigns a missing team");
    assert_eq!(http_status(&failure), Some(400));
    assert_eq!(
        detail(&failure),
        Some(Detail::Text(
            "Team not found for team_id=team-9. Non-admin users cannot set keys to non-existent teams."
        ))
    );
}

#[tokio::test]
async fn zero_database_writes() {
    let harness = Harness::new(Some("owner"), None);
    let existing = token(r#"{"token":"hashed","user_id":"owner","created_by":"owner"}"#);
    let mut data = body(r#"{"key":"hashed","max_budget":5}"#);
    harness
        .validate(&mut data, &existing)
        .await
        .expect("the patch is allowed");
    assert!(
        !harness
            .script
            .events()
            .iter()
            .any(|event| event.starts_with("write") || event.starts_with("create"))
    );
}

#[tokio::test]
async fn throttle_requires_a_proxy_admin() {
    let harness = Harness::new(Some("owner"), None);
    let existing = token(r#"{"token":"hashed","user_id":"owner","created_by":"owner"}"#);
    let mut data = body(r#"{"key":"hashed","throttle_on_budget_exceeded":true}"#);
    let failure = harness
        .validate(&mut data, &existing)
        .await
        .expect_err("the throttle flag is admin only");
    assert_eq!(http_status(&failure), Some(403));
    assert_eq!(
        detail(&failure),
        Some(Detail::Error(
            "Only proxy admins can enable throttle_on_budget_exceeded on a key."
        ))
    );
}

#[tokio::test]
async fn stored_throttle_enable_is_allowed() {
    let harness = Harness::new(Some("owner"), None);
    let existing = token(
        r#"{"token":"hashed","user_id":"owner","created_by":"owner",
        "metadata":{"throttle_on_budget_exceeded":true}}"#,
    );
    let mut data = body(r#"{"key":"hashed","throttle_on_budget_exceeded":true}"#);
    harness
        .validate(&mut data, &existing)
        .await
        .expect("the stored throttle flag allows the enable");
}

#[tokio::test]
async fn with_validated_object_permission_resolves_the_existing_key_team() {
    let mut harness = Harness::new(Some("owner"), None);
    harness
        .script
        .teams
        .insert(String::from("team-1"), team("team-1", None));
    let existing =
        token(r#"{"token":"hashed","user_id":"owner","created_by":"owner","team_id":"team-1"}"#);
    let data = body(r#"{"key":"hashed","object_permission":{"mcp_servers":["srv"]}}"#);
    let deps = harness.deps();
    with_validated_object_permission(&data, None, &existing, &deps)
        .await
        .expect("the key's team is resolved for the grant checks");
    assert!(
        harness
            .script
            .events()
            .contains(&String::from("team:team-1"))
    );
}

#[tokio::test]
async fn invalid_budget_duration_is_a_400() {
    let harness = Harness::new(Some("owner"), None);
    let existing = token(r#"{"token":"hashed","user_id":"owner","created_by":"owner"}"#);
    let mut data = body(r#"{"key":"hashed","budget_duration":"nonsense"}"#);
    let failure = harness
        .validate(&mut data, &existing)
        .await
        .expect_err("the duration is invalid");
    assert_eq!(http_status(&failure), Some(400));
}

#[tokio::test]
async fn metadata_estimate_change_requires_a_proxy_admin() {
    let harness = Harness::new(Some("owner"), None);
    let existing = token(r#"{"token":"hashed","user_id":"owner","created_by":"owner"}"#);
    let mut data = body(r#"{"key":"hashed","metadata":{"default_estimated_output_tokens":100}}"#);
    let failure = harness
        .validate(&mut data, &existing)
        .await
        .expect_err("only an admin sets the estimate");
    assert_eq!(http_status(&failure), Some(403));
}

#[tokio::test]
async fn metadata_batch_limit_change_requires_a_proxy_admin() {
    let harness = Harness::new(Some("owner"), None);
    let existing = token(r#"{"token":"hashed","user_id":"owner","created_by":"owner"}"#);
    let mut data = body(r#"{"key":"hashed","metadata":{"batch_enqueued_token_limit":100}}"#);
    let failure = harness
        .validate(&mut data, &existing)
        .await
        .expect_err("only an admin sets the batch limit");
    assert_eq!(http_status(&failure), Some(403));
}

#[tokio::test]
async fn end_user_budget_change_is_denied() {
    let mut harness = Harness::new(Some("owner"), None);
    harness.script.end_user = EndUserBehavior::Deny;
    let existing = token(r#"{"token":"hashed","user_id":"owner","created_by":"owner"}"#);
    let mut data = body(r#"{"key":"hashed","end_user_budget_id":"budget-1"}"#);
    let failure = harness
        .validate(&mut data, &existing)
        .await
        .expect_err("the budget change is denied");
    assert_eq!(http_status(&failure), Some(403));
}

#[tokio::test]
async fn ownership_change_without_admin_is_rejected() {
    let harness = Harness::new(Some("owner"), None);
    let existing = token(r#"{"token":"hashed","user_id":"owner","created_by":"owner"}"#);
    let mut data = body(r#"{"key":"hashed","user_id":"other"}"#);
    harness
        .validate(&mut data, &existing)
        .await
        .expect_err("the owner cannot reassign the key");
}

#[tokio::test]
async fn creator_and_owner_bypass_the_admin_route() {
    let harness = Harness::new(Some("owner"), None);
    let existing = token(r#"{"token":"hashed","user_id":"owner","created_by":"owner"}"#);
    let mut data = body(r#"{"key":"hashed"}"#);
    harness
        .validate(&mut data, &existing)
        .await
        .expect("the creator updates the key");
    assert!(
        !harness
            .script
            .events()
            .iter()
            .any(|event| event.starts_with("key_admin_access"))
    );
}

#[tokio::test]
async fn team_key_without_the_creator_skips_the_admin_route() {
    let mut harness = Harness::new(Some("member"), None);
    harness
        .script
        .teams
        .insert(String::from("team-1"), team("team-1", None));
    let existing =
        token(r#"{"token":"hashed","user_id":"owner","created_by":"owner","team_id":"team-1"}"#);
    let mut data = body(r#"{"key":"hashed"}"#);
    harness
        .validate(&mut data, &existing)
        .await
        .expect("the team key allows the member");
    assert!(
        !harness
            .script
            .events()
            .iter()
            .any(|event| event.starts_with("key_admin_access"))
    );
}

#[tokio::test]
async fn proxy_admin_budget_change_skips_the_admin_route() {
    let harness = Harness::new(Some("admin"), Some(UserRole::ProxyAdmin));
    let existing = token(r#"{"token":"hashed","user_id":"owner","created_by":"owner"}"#);
    let mut data = body(r#"{"key":"hashed","max_budget":50}"#);
    harness
        .validate(&mut data, &existing)
        .await
        .expect("the proxy admin updates the budget");
    assert!(
        !harness
            .script
            .events()
            .iter()
            .any(|event| event.starts_with("key_admin_access"))
    );
}

#[tokio::test]
async fn proxy_admin_org_assignment_skips_the_membership_check() {
    let mut harness = Harness::new(Some("admin"), Some(UserRole::ProxyAdmin));
    harness
        .script
        .orgs
        .insert(String::from("org-1"), org("org-1"));
    let existing = token(r#"{"token":"hashed","user_id":"owner","created_by":"owner"}"#);
    let mut data = body(r#"{"key":"hashed","organization_id":"org-1"}"#);
    harness
        .validate(&mut data, &existing)
        .await
        .expect("the proxy admin assigns the org");
    let events = harness.script.events();
    assert!(events.contains(&String::from("org_key_limits:org-1")));
    assert!(
        !events
            .iter()
            .any(|event| event.starts_with("org_assignment"))
    );
}

#[tokio::test]
async fn organization_assignment_alone_triggers_org_limits() {
    let mut harness = Harness::new(Some("caller"), None);
    harness
        .script
        .orgs
        .insert(String::from("org-1"), org("org-1"));
    let existing = token(r#"{"token":"hashed","user_id":"owner","created_by":"owner"}"#);
    let mut data = body(r#"{"key":"hashed","organization_id":"org-1"}"#);
    harness
        .validate(&mut data, &existing)
        .await
        .expect("the assignment runs the org limits");
    assert!(
        harness
            .script
            .events()
            .contains(&String::from("org_key_limits:org-1"))
    );
}

#[tokio::test]
async fn spend_only_change_uses_the_budget_route() {
    let harness = Harness::new(Some("caller"), None);
    let existing = token(r#"{"token":"hashed","user_id":"owner","created_by":"owner"}"#);
    let mut data = body(r#"{"key":"hashed","spend":0.5}"#);
    harness
        .validate(&mut data, &existing)
        .await
        .expect("a supplied spend is a budget change");
    assert!(harness.script.events().contains(&String::from(
        "key_admin_access:/key/update (max_budget/spend):hashed"
    )));
}

#[tokio::test]
async fn budget_limits_presence_uses_the_budget_route() {
    let harness = Harness::new(Some("caller"), None);
    let existing = token(r#"{"token":"hashed","user_id":"owner","created_by":"owner"}"#);
    let mut data =
        body(r#"{"key":"hashed","budget_limits":[{"budget_duration":"1d","max_budget":2.5}]}"#);
    harness
        .validate(&mut data, &existing)
        .await
        .expect("supplied budget limits are a budget change");
    assert!(harness.script.events().contains(&String::from(
        "key_admin_access:/key/update (max_budget/spend):hashed"
    )));
}

#[tokio::test]
async fn same_project_id_is_not_a_reassignment() {
    let harness = Harness::new(Some("owner"), None);
    let existing =
        token(r#"{"token":"hashed","user_id":"owner","created_by":"owner","project_id":"p1"}"#);
    let mut data = body(r#"{"key":"hashed","project_id":"p1"}"#);
    harness
        .validate(&mut data, &existing)
        .await
        .expect("re-sending the stored project keeps the key");
}

#[tokio::test]
async fn omitted_project_on_a_project_key_skips_the_admin_route() {
    let harness = Harness::new(Some("owner"), None);
    let existing =
        token(r#"{"token":"hashed","user_id":"owner","created_by":"owner","project_id":"p1"}"#);
    let mut data = body(r#"{"key":"hashed"}"#);
    harness
        .validate(&mut data, &existing)
        .await
        .expect("the creator patches without the admin route");
    assert!(
        !harness
            .script
            .events()
            .iter()
            .any(|event| event.starts_with("key_admin_access"))
    );
}

#[tokio::test]
async fn proxy_admin_with_a_team_key_does_not_act_as_team_admin() {
    let mut harness = Harness::new(Some("admin"), Some(UserRole::ProxyAdmin));
    harness
        .script
        .teams
        .insert(String::from("team-1"), team("team-1", Some("admin")));
    let existing = token(r#"{"token":"hashed","user_id":"owner","team_id":"team-1"}"#);
    let mut data = body(r#"{"key":"hashed","max_budget":50}"#);
    harness
        .validate(&mut data, &existing)
        .await
        .expect("a proxy admin needs no team grant");
    assert!(
        harness
            .script
            .events()
            .contains(&String::from("common_access:owner"))
    );
}

#[tokio::test]
async fn key_without_user_id_does_not_act_as_team_admin() {
    let mut harness = Harness::new(Some("caller"), None);
    harness
        .script
        .teams
        .insert(String::from("team-1"), team("team-1", Some("caller")));
    let existing = token(r#"{"token":"hashed","team_id":"team-1"}"#);
    let mut data = body(r#"{"key":"hashed"}"#);
    harness
        .validate(&mut data, &existing)
        .await
        .expect("a key without an owner has no team grant");
    assert!(
        harness
            .script
            .events()
            .contains(&String::from("common_access:"))
    );
}
