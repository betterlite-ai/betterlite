#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::sections::auth_pricing::MaxBudget;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::Payload;
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::resource_rows::access_group::AccessGroupTable;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use rust_decimal::Decimal;

use crate::agent_access_groups::error::AccessGroupsError;
use crate::agent_caller::error::AgentCallerError;
use crate::agent_policy::AgentResponse;
use crate::agent_registry::AgentRegistryApi as _;
use crate::auth_common_checks::context::{
    DeploymentRouteGate, RouteGate as _, RouteRequest, USER_EVENT_GROUP, UserBudget, key_aliases,
    names_model, team_aliases,
};
use crate::auth_common_checks::error::CommonChecksError;
use crate::auth_errors::conversion::as_proxy_exception;
use crate::auth_key_budgets::money::Money;
use crate::auth_model_grants::error::AgentModelGrantsError;
use crate::auth_model_patterns::denial::model_denied_client_message;
use crate::auth_pricing::unpriced::unpriced_models_block_message;
use crate::auth_request_models::RequestedModels;
use crate::auth_team_lookup::error::{TeamFailure, TeamLookupError};
use crate::auth_user_lookup::error::UserLookupError;
use crate::resolved_key::auth::UserAPIKeyAuth;

mod doubles;
mod support;

use doubles::{EmptyCeiling, org_lookup};
use support::{
    EMPTY_ROUTES, Harness, NoGrantObjects, Pricing, key, membership, team, team_lookup, user,
};

const TEAM_ONE: &str = r#"{"team_id":"team-1","models":["gpt-4"]}"#;
const BUDGET_TEAM: &str = r#"{"team_id":"team-1","models":["gpt-4"],"max_budget":5.0}"#;
const BLOCKED_TEAM: &str = r#"{"team_id":"team-1","blocked":true}"#;
const USER_KEY: &str = r#"{"token":"sk-user","user_id":"user-1"}"#;
const TEAM_KEY: &str = r#"{"token":"sk-user","user_id":"user-1","team_id":"team-1"}"#;
const PERSONAL_KEY: &str = r#"{"token":"sk-user","user_id":"user-1"}"#;
const USER_ROW: &str = r#"{"user_id":"user-1","user_email":"user@example.com","models":["gpt-4"]}"#;
const CLAUDE_USER_ROW: &str =
    r#"{"user_id":"user-1","user_email":"user@example.com","models":["claude"]}"#;
const GROUP: &str = r#"{"access_group_id":"ag-key","access_group_name":"key group","access_model_names":["claude"],"assigned_key_ids":["sk-group"]}"#;
const GUARDRAIL_TEAM: &str =
    r#"{"team_id":"team-1","metadata":{"guardrails":{"modify_guardrails":false}}}"#;

fn agent_harness(token: &str) -> Harness {
    Harness::new().with_model("gpt-4").with_token(token)
}

fn team_update_harness() -> Harness {
    let mut harness = Harness::new();
    harness.route = "/team/update".to_owned();
    harness
        .body
        .insert("team_id".to_owned(), Json::Text("team-1".to_owned()));
    harness
}

fn position(seen: &[String], prefix: &str) -> usize {
    seen.iter()
        .position(|event| event.starts_with(prefix))
        .expect("the check ran")
}

fn saw(seen: &[String], prefix: &str) -> bool {
    seen.iter().any(|event| event.starts_with(prefix))
}

fn set_flag(flag: &Mutex<bool>, value: bool) {
    *flag.lock().unwrap_or_else(PoisonError::into_inner) = value;
}

fn set_text(flag: &Mutex<Option<String>>, value: &str) {
    *flag.lock().unwrap_or_else(PoisonError::into_inner) = Some(value.to_owned());
}

fn exception(error: &CommonChecksError) -> ProxyException {
    match error {
        CommonChecksError::Failure(failure) => as_proxy_exception(failure).exception().clone(),
        CommonChecksError::Proxy(proxy) => (**proxy).clone(),
        CommonChecksError::Spend(_) => panic!("the failure is a spend read"),
    }
}

fn harness_with_user(team_row: Option<&str>) -> Harness {
    let mut harness = Harness::new().with_token(TEAM_KEY).with_model("gpt-4");
    if let Some(text) = team_row {
        harness.team = Some(team(text));
        harness.team_id = Some("team-1".to_owned());
    }
    harness.user = Some(user(USER_ROW));
    harness
}

#[tokio::test]
async fn model_and_membership_before_pricing_and_blocked_team() {
    let mut harness = harness_with_user(Some(BLOCKED_TEAM));
    harness.pricing = Some(Arc::new(Pricing { priced: false }));
    harness.settings.block_unpriced = true;
    let error = harness
        .run()
        .await
        .expect_err("the unpriced model blocks first");
    assert_eq!(exception(&error).error_type, "model_cost_map_missing");
    assert_eq!(harness.recorder.membership_calls().len(), 1);

    let mut blocked = harness_with_user(Some(BLOCKED_TEAM));
    blocked.pricing = Some(Arc::new(Pricing { priced: true }));
    blocked.settings.block_unpriced = true;
    let failure = blocked
        .run()
        .await
        .expect_err("the blocked team blocks next");
    assert!(failure.to_string().contains("Team=team-1 is blocked"));
    assert_eq!(blocked.recorder.membership_calls().len(), 1);
}

#[tokio::test]
async fn missing_membership_is_not_reloaded() {
    let mut harness = harness_with_user(Some(TEAM_ONE));
    harness
        .run()
        .await
        .expect("the request passes without a membership row");
    assert_eq!(harness.recorder.membership_calls().len(), 1);
}

#[tokio::test]
async fn membership_loads_without_a_model_when_budgets_are_on() {
    let mut harness = Harness::new().with_token(TEAM_KEY);
    harness.team = Some(team(TEAM_ONE));
    harness
        .run()
        .await
        .expect("the budget checks need the membership even without a model");
    assert_eq!(
        harness.recorder.membership_calls(),
        vec![("user-1".to_owned(), "team-1".to_owned())]
    );

    // the block check ends the stage before the budget pass can resolve the membership itself
    let mut blocked = Harness::new().with_token(TEAM_KEY);
    blocked.team = Some(team(BLOCKED_TEAM));
    let error = blocked
        .run()
        .await
        .expect_err("the blocked team refuses after the membership load");
    assert!(error.to_string().contains("Team=team-1 is blocked"));
    assert_eq!(
        blocked.recorder.membership_calls(),
        vec![("user-1".to_owned(), "team-1".to_owned())]
    );
}

#[tokio::test]
async fn pricing_error_all_fields() {
    let mut harness = Harness::new().with_model("gpt-4");
    harness.pricing = Some(Arc::new(Pricing { priced: false }));
    harness.settings.block_unpriced = true;
    let error = harness.run().await.expect_err("the unpriced model blocks");
    let exception = exception(&error);
    assert_eq!(exception.error_type, "model_cost_map_missing");
    assert_eq!(exception.param.as_deref(), Some("model"));
    assert_eq!(exception.code, "403");
    assert_eq!(
        exception.message,
        unpriced_models_block_message(&["gpt-4".to_owned()])
    );

    let mut other = Harness::new().with_model("gpt-4");
    other.route = "/team/list".to_owned();
    other.pricing = Some(Arc::new(Pricing { priced: false }));
    other.settings.block_unpriced = true;
    other
        .run()
        .await
        .expect("only an LLM route consults the pricing");
}

#[tokio::test]
async fn blocked_team_message() {
    let mut harness = Harness::new();
    harness.team = Some(team(BLOCKED_TEAM));
    let error = harness.run().await.expect_err("the blocked team blocks");
    let exception = exception(&error);
    assert_eq!(exception.code, "401");
    assert_eq!(exception.error_type, "auth_error");
    assert_eq!(exception.param.as_deref(), Some("None"));
    assert_eq!(
        exception.message,
        "Authentication Error, Team=team-1 is blocked. Update via `/team/unblock` if you're an admin."
    );
}

fn access_group() -> AccessGroupTable {
    serde_json::from_str(GROUP).expect("the group fixture decodes")
}

#[tokio::test]
async fn only_team_model_denial_gets_key_group_override() {
    let mut rescued = Harness::new()
        .with_model("claude")
        .with_token(r#"{"token":"sk-group","team_id":"team-1","access_group_ids":["ag-key"]}"#);
    rescued.team = Some(team(TEAM_ONE));
    rescued.team_lookup = Some(team_lookup(&[access_group()]));
    rescued
        .run()
        .await
        .expect("the key groups grant the model the team denies");

    let mut denied = Harness::new()
        .with_model("claude")
        .with_token(r#"{"token":"sk-group","team_id":"team-1"}"#);
    denied.team = Some(team(TEAM_ONE));
    let error = denied
        .run()
        .await
        .expect_err("the team denial stands without key groups");
    assert_eq!(exception(&error).error_type, "team_model_access_denied");

    let mut personal = Harness::new()
        .with_model("claude")
        .with_token(r#"{"token":"sk-group","user_id":"user-1","access_group_ids":["ag-key"]}"#);
    personal.team_lookup = Some(team_lookup(&[access_group()]));
    personal.user = Some(user(USER_ROW));
    let personal_error = personal
        .run()
        .await
        .expect_err("the user denial is not a team denial");
    assert_eq!(
        exception(&personal_error).error_type,
        "user_model_access_denied"
    );
}

#[tokio::test]
async fn member_scope_after_team_override() {
    let mut harness = Harness::new().with_model("claude").with_token(
        r#"{"token":"sk-group","user_id":"user-1","team_id":"team-1","access_group_ids":["ag-key"]}"#,
    );
    harness.team = Some(team(TEAM_ONE));
    harness.team_id = Some("team-1".to_owned());
    harness.team_lookup = Some(team_lookup(&[access_group()]));
    harness.user = Some(user(USER_ROW));
    *harness
        .recorder
        .membership
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(membership(
        r#"{"user_id":"user-1","team_id":"team-1","budget_id":"b1","litellm_budget_table":{"allowed_models":["gpt-4"]}}"#,
    ));
    let error = harness
        .run()
        .await
        .expect_err("the member scope still denies the model");
    let denial = exception(&error);
    assert_eq!(denial.error_type, "team_model_access_denied");
    assert_eq!(denial.param.as_deref(), Some("model"));
    assert_eq!(denial.code, "403");
    assert_eq!(denial.message, model_denied_client_message("claude"));
    assert_eq!(harness.recorder.membership_calls().len(), 1);
}

#[tokio::test]
async fn member_scope_needs_model_team_and_user() {
    let mut no_model = Harness::new().with_token(TEAM_KEY);
    no_model.team = Some(team(TEAM_ONE));
    no_model.skip_budget_checks = true;
    no_model
        .run()
        .await
        .expect("without a model the member scope is skipped");
    assert!(no_model.recorder.membership_calls().is_empty());

    let mut empty_user = Harness::new()
        .with_model("gpt-4")
        .with_token(r#"{"token":"sk-empty","user_id":"","team_id":"team-1"}"#);
    empty_user.team = Some(team(TEAM_ONE));
    *empty_user
        .recorder
        .membership
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(membership(
        r#"{"user_id":"","team_id":"team-1","budget_id":"b1","litellm_budget_table":{"allowed_models":["claude"]}}"#,
    ));
    empty_user
        .run()
        .await
        .expect("an empty user id is no member user");
}

fn agent(models: &str, require_trace: bool) -> AgentResponse {
    serde_json::from_str(&format!(
        r#"{{"agent_id":"agent-1","agent_name":"agent","agent_card_params":{{}},"litellm_params":{{"require_trace_id_on_calls_by_agent":{require_trace}}},"object_permission":{models}}}"#
    ))
    .expect("the agent fixture decodes")
}

fn managed_agent(models: &str) -> AgentResponse {
    serde_json::from_str(&format!(
        r#"{{"agent_id":"agent-1","agent_name":"agent","agent_card_params":{{}},"object_permission":{{"models":{models}}}}}"#
    ))
    .expect("the managed agent fixture decodes")
}

fn managed_token() -> UserAPIKeyAuth {
    let mut token = key(r#"{"token":"sk-managed","agent_id":"agent-1"}"#);
    token.extra.managed_agent_policy = Some(managed_agent("[\"gpt-4\"]"));
    token
}

#[tokio::test]
async fn agent_absent_optional_and_required_trace() {
    let mut absent = agent_harness(r#"{"token":"sk-agent"}"#);
    absent
        .run()
        .await
        .expect("a key without an agent does not fail");

    let mut optional = agent_harness(r#"{"token":"sk-agent","agent_id":"agent-1"}"#);
    optional.registry.register_agent(agent("{}", false));
    optional
        .run()
        .await
        .expect("an agent that does not require a trace passes");

    let mut required = agent_harness(r#"{"token":"sk-agent","agent_id":"agent-1"}"#);
    required.registry.register_agent(agent("{}", true));
    let error = required
        .run()
        .await
        .expect_err("the agent requires a trace id");
    let exception = exception(&error);
    assert_eq!(exception.code, "400");
    assert_eq!(exception.error_type, "bad_request_error");
    assert_eq!(exception.param, None);
    assert_eq!(
        exception.message,
        "Requests made with this agent's key must include the x-litellm-trace-id header."
    );

    let mut traced = agent_harness(r#"{"token":"sk-agent","agent_id":"agent-1"}"#);
    traced.registry.register_agent(agent("{}", true));
    set_text(&traced.recorder.chain_id, "trace-1");
    traced
        .run()
        .await
        .expect("the trace id satisfies the agent");
}

#[tokio::test]
async fn empty_agent_ceiling_denies_the_model() {
    let mut harness = agent_harness(r#"{"token":"sk-agent","agent_id":"agent-1"}"#);
    harness.agent_access = Some(Arc::new(EmptyCeiling));
    let error = harness
        .run()
        .await
        .expect_err("the agent's access group grants no model");
    let exception = exception(&error);
    assert_eq!(exception.error_type, "agent_model_access_denied");
    assert_eq!(exception.code, "403");
}

async fn managed_grant_error(written: &str) -> ProxyException {
    let mut harness = Harness::new().with_model("gpt-4");
    let mut token = managed_token();
    token.extra.managed_agent_policy = Some(managed_agent(written));
    harness.token = Some(token);
    exception(
        &harness
            .run()
            .await
            .expect_err("the grant does not admit the model"),
    )
}

#[tokio::test]
async fn managed_agent_missing_empty_invalid_and_alias_grants() {
    let missing = Box::pin(managed_grant_error("null")).await;
    assert_eq!(missing.code, "403");
    assert_eq!(missing.message, "This agent has no model grants");
    let empty = Box::pin(managed_grant_error("[]")).await;
    assert_eq!(empty.code, "403");
    let other_model = Box::pin(managed_grant_error("[\"gpt-5\"]")).await;
    assert_eq!(other_model.error_type, "agent_model_access_denied");

    let mut alias = Harness::new().with_model("claude");
    let mut token = managed_token();
    token.view.team_model_aliases = Some(Payload(BTreeMap::from([(
        "claude".to_owned(),
        JsonData::String("gpt-4".to_owned()),
    )])));
    alias.token = Some(token);
    alias
        .run()
        .await
        .expect("the alias resolves onto the granted model");
}

// the HTTPException of get_access_object escapes with its own status as auth_error
#[test]
fn agent_ceiling_failure_keeps_its_http_status() {
    let missing_group = AgentModelGrantsError::Ceiling(Box::new(AccessGroupsError::Read {
        access_group_id: "ag-1".to_owned(),
        source: Box::new(TeamLookupError::AccessGroupNotFound {
            access_group_id: "ag-1".to_owned(),
        }),
    }));
    let group_failure = exception(&CommonChecksError::agent_grants(missing_group));
    assert_eq!(group_failure.code, "404");
    assert_eq!(group_failure.error_type, "auth_error");
    assert_eq!(group_failure.param.as_deref(), Some("None"));
    assert_eq!(
        group_failure.message,
        "Access group doesn't exist in db. Access group=ag-1."
    );

    let unavailable_policy = AgentModelGrantsError::Ceiling(Box::new(AccessGroupsError::Read {
        access_group_id: "ag-1".to_owned(),
        source: Box::new(TeamLookupError::AccessPolicyUnavailable {
            access_group_id: "ag-1".to_owned(),
            cause: Box::new(TeamFailure::Throttled),
        }),
    }));
    assert_eq!(
        exception(&CommonChecksError::agent_grants(unavailable_policy)).code,
        "503"
    );
}

// the HTTPException of get_team_object escapes, while a plain exception stays the auth_error
#[test]
fn agent_caller_failure_keeps_its_http_status() {
    let missing_team = AgentModelGrantsError::Caller(Box::new(AgentCallerError::Team {
        team_id: "team-1".to_owned(),
        source: Box::new(TeamLookupError::TeamNotFound {
            team_id: "team-1".to_owned(),
        }),
    }));
    let team_failure = exception(&CommonChecksError::agent_grants(missing_team));
    assert_eq!(team_failure.code, "404");
    assert_eq!(team_failure.error_type, "auth_error");

    let no_database = AgentModelGrantsError::Caller(Box::new(AgentCallerError::Team {
        team_id: "team-1".to_owned(),
        source: Box::new(TeamLookupError::NoDatabase),
    }));
    let plain_failure = exception(&CommonChecksError::agent_grants(no_database));
    assert_eq!(plain_failure.code, "401");
    assert_eq!(plain_failure.error_type, "auth_error");

    let missing_user = AgentModelGrantsError::Caller(Box::new(AgentCallerError::User {
        user_id: "user-1".to_owned(),
        source: Box::new(UserLookupError::NoDatabase),
    }));
    let user_failure = exception(&CommonChecksError::agent_grants(missing_user));
    assert_eq!(user_failure.code, "401");
    let unavailable = exception(&CommonChecksError::agent_grants(
        AgentModelGrantsError::Unavailable,
    ));
    assert_eq!(unavailable.code, "401");
}

#[tokio::test]
async fn agent_caller_then_personal_user_then_project_order() {
    let mut harness = Harness::new().with_model("gpt-4").with_token(PERSONAL_KEY);
    harness.user = Some(user(CLAUDE_USER_ROW));
    harness.project = Some(
        serde_json::from_str(r#"{"project_id":"project-1","blocked":true}"#)
            .expect("the project fixture decodes"),
    );
    let error = harness
        .run()
        .await
        .expect_err("the user check runs before the project");
    assert_eq!(exception(&error).error_type, "user_model_access_denied");

    let mut blocked = Harness::new().with_model("gpt-4");
    blocked.project = Some(
        serde_json::from_str(r#"{"project_id":"project-1","blocked":true}"#)
            .expect("the project fixture decodes"),
    );
    let blocked_error = blocked.run().await.expect_err("the blocked project fails");
    assert!(blocked_error.to_string().contains("project-1"));
}

#[tokio::test]
async fn project_failure_prevents_group_stamping() {
    let mut stamped = Harness::new().with_model("gpt-4").with_token(PERSONAL_KEY);
    stamped.grants = Some(Arc::new(NoGrantObjects));
    stamped.run().await.expect("the stamp looks up the groups");
    assert_eq!(
        *stamped
            .recorder
            .groups
            .lock()
            .unwrap_or_else(PoisonError::into_inner),
        1
    );

    let mut harness = Harness::new().with_model("gpt-4").with_token(PERSONAL_KEY);
    harness.project = Some(
        serde_json::from_str(r#"{"project_id":"project-1","blocked":true}"#)
            .expect("the project fixture decodes"),
    );
    harness.grants = Some(Arc::new(NoGrantObjects));
    harness.run().await.expect_err("the blocked project fails");
    assert_eq!(
        *harness
            .recorder
            .groups
            .lock()
            .unwrap_or_else(PoisonError::into_inner),
        0
    );
}

#[tokio::test]
async fn client_tags_rejected_before_key_tag_injection() {
    let mut harness = Harness::new().with_model("gpt-4").with_token(PERSONAL_KEY);
    harness.pricing_settings.reject_clientside_tags = true;
    harness.body.insert(
        "metadata".to_owned(),
        Json::Object(indexmap::IndexMap::from([(
            "tags".to_owned(),
            Json::List(vec![Json::Text("client".to_owned())]),
        )])),
    );
    harness
        .run()
        .await
        .expect_err("the client tags are refused");
    assert!(!harness.recorder.seen().contains(&"key_tags".to_owned()));
    assert!(!harness.recorder.seen().contains(&"pre_seed".to_owned()));
}

#[tokio::test]
async fn skip_budget_retains_nonbudget_policy() {
    let mut harness = Harness::new()
        .with_model("gpt-4")
        .with_token(r#"{"token":"sk-agent","agent_id":"agent-1"}"#);
    harness.skip_budget_checks = true;
    harness.registry.register_agent(agent("{}", true));
    let error = harness
        .run()
        .await
        .expect_err("the trace policy still applies");
    assert_eq!(exception(&error).code, "400");
    assert!(harness.recorder.spend_calls().is_empty());

    let mut routed = Harness::new().with_model("gpt-4").with_token(USER_KEY);
    routed.route = "/team/list".to_owned();
    routed.user_budget = Some(UserBudget {
        user_id: "user-1".to_owned(),
        user_email: None,
        max_budget: Money::Finite(Decimal::ONE),
        spend: Decimal::ZERO,
    });
    routed
        .run()
        .await
        .expect("the non-LLM route skips the budgets");
    assert!(routed.recorder.spend_calls().is_empty());
}

#[tokio::test]
async fn gather_waits_for_all_then_scope_priority_error() {
    let mut harness = harness_with_user(Some(BUDGET_TEAM));
    // a team key runs the user scope only under the setting's exact true
    harness.settings.apply_user_budget_to_team_keys = true;
    harness.user = Some(user(
        r#"{"user_id":"user-1","max_budget":1.0,"spend":100.0}"#,
    ));
    *harness
        .recorder
        .spend
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Decimal::new(1000, 2);
    let error = harness.run().await.expect_err("both scopes fail");
    let exception = exception(&error);
    assert_eq!(exception.error_type, "budget_exceeded");
    // the team scope's error escapes first even though the user scope also failed
    assert!(
        exception.message.contains("Team=team-1"),
        "{}",
        exception.message
    );
    let calls = harness.recorder.spend_calls();
    assert!(calls.iter().any(|counter| counter.contains("team")));
    assert!(calls.iter().any(|counter| counter == "spend:user:user-1"));
}

#[tokio::test]
async fn gather_alerts_survive_sibling_failure() {
    let mut harness = harness_with_user(Some(BUDGET_TEAM));
    harness.settings.apply_user_budget_to_team_keys = true;
    harness.user = Some(user(r#"{"user_id":"user-1","max_budget":20.0}"#));
    *harness
        .recorder
        .spend
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Decimal::new(1000, 2);
    harness.run().await.expect_err("the team budget fails");
    let alerts = harness.recorder.alerts();
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].user_id, "user-1");
}

const ORG_OVER_BUDGET: &str = r#"{"organization_id":"org-1","budget_id":"b1","created_by":"admin","updated_by":"admin","spend":5.0,"litellm_budget_table":{"max_budget":5.0}}"#;

#[tokio::test]
async fn key_window_denial_after_team_scopes() {
    let mut harness = Harness::new().with_model("gpt-4").with_token(
        r#"{"token":"sk-window","budget_limits":[{"budget_duration":"1d","max_budget":5.0}]}"#,
    );
    *harness
        .recorder
        .spend
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Decimal::new(5, 0);
    let error = harness
        .run()
        .await
        .expect_err("the key window is over its budget");
    let exception = exception(&error);
    assert_eq!(exception.error_type, "budget_exceeded");
    assert!(
        exception.message.contains("Key over 1d budget"),
        "{}",
        exception.message
    );
    assert_eq!(
        harness.recorder.spend_calls(),
        vec!["spend:key:sk-window:window:1d".to_owned()]
    );
}

#[tokio::test]
async fn organization_budget_denial_escapes_first() {
    let mut harness = Harness::new()
        .with_model("gpt-4")
        .with_token(r#"{"token":"sk-org","org_id":"org-1"}"#);
    harness.organizations = Some(org_lookup(ORG_OVER_BUDGET));
    *harness
        .recorder
        .spend
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Decimal::new(5, 0);
    let error = harness
        .run()
        .await
        .expect_err("the organization is over its budget");
    let exception = exception(&error);
    assert_eq!(exception.error_type, "budget_exceeded");
    assert!(
        exception.message.contains("Organization=org-1"),
        "{}",
        exception.message
    );
    assert_eq!(
        harness.recorder.spend_calls(),
        vec!["spend:org:org-1".to_owned()]
    );
}

#[tokio::test]
async fn absent_token_groups_and_end_user_omit_only_their_checks() {
    let mut harness = Harness::new().with_model("gpt-4");
    harness.team = Some(team(TEAM_ONE));
    let end_user: LiteLLMEndUserTable = serde_json::from_str(
        r#"{"user_id":"end-1","blocked":false,"litellm_budget_table":{"max_budget":1.0}}"#,
    )
    .expect("the end user fixture decodes");
    harness.end_user = Some(end_user);
    harness
        .run()
        .await
        .expect("the request passes without a token");
    assert!(harness.recorder.spend_calls().is_empty());
    assert_eq!(
        *harness
            .recorder
            .groups
            .lock()
            .unwrap_or_else(PoisonError::into_inner),
        0
    );
    assert_eq!(
        *harness
            .recorder
            .end_users
            .lock()
            .unwrap_or_else(PoisonError::into_inner),
        1
    );
}

#[tokio::test]
async fn user_team_key_exact_true_setting() {
    let mut denied = harness_with_user(Some(TEAM_ONE));
    denied.user_budget = Some(UserBudget {
        user_id: "user-1".to_owned(),
        user_email: Some("user@example.com".to_owned()),
        max_budget: Money::Finite(Decimal::ONE),
        spend: Decimal::ZERO,
    });
    denied
        .run()
        .await
        .expect("a team key skips the personal budget");
    assert!(denied.recorder.spend_calls().is_empty());

    let mut allowed = harness_with_user(Some(TEAM_ONE));
    allowed.settings.apply_user_budget_to_team_keys = true;
    allowed.user_budget = Some(UserBudget {
        user_id: "user-1".to_owned(),
        user_email: Some("user@example.com".to_owned()),
        max_budget: Money::Finite(Decimal::ONE),
        spend: Decimal::ZERO,
    });
    allowed
        .run()
        .await
        .expect("the setting runs the personal budget");
    assert_eq!(allowed.recorder.spend_calls(), vec!["spend:user:user-1"]);
}

#[tokio::test]
async fn user_counter_alert_before_finite_equality_denial() {
    let mut harness = Harness::new().with_model("gpt-4").with_token(PERSONAL_KEY);
    harness.user_budget = Some(UserBudget {
        user_id: "user-1".to_owned(),
        user_email: Some("user@example.com".to_owned()),
        max_budget: Money::Finite(Decimal::TEN),
        spend: Decimal::TEN,
    });
    *harness
        .recorder
        .spend
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Decimal::TEN;
    let error = harness
        .run()
        .await
        .expect_err("the spend equals the ceiling");
    let exception = exception(&error);
    assert_eq!(exception.code, "422");
    assert!(
        exception
            .message
            .contains("ExceededBudget: User=user-1 over budget. Spend=10, Budget=10"),
        "{}",
        exception.message
    );
    assert_eq!(harness.recorder.alerts().len(), 1);
    assert_eq!(harness.recorder.alerts()[0].event_group, USER_EVENT_GROUP);
}

#[tokio::test]
async fn user_nonfinite_still_alerts() {
    let mut harness = Harness::new().with_model("gpt-4").with_token(PERSONAL_KEY);
    harness.user_budget = Some(UserBudget {
        user_id: "user-1".to_owned(),
        user_email: None,
        max_budget: Money::PositiveInfinity,
        spend: Decimal::ZERO,
    });
    harness
        .run()
        .await
        .expect("a nonfinite ceiling never denies");
    assert_eq!(harness.recorder.alerts().len(), 1);
    assert_eq!(harness.recorder.spend_calls(), vec!["spend:user:user-1"]);
}

#[tokio::test]
async fn postbudget_user_global_guardrail_org_route_vector_tool_order() {
    let mut harness = team_update_harness();
    harness.run().await.expect("the request passes");
    let seen = harness.recorder.seen();
    let team_org = position(&seen, "team_org");
    let route = position(&seen, "route ");
    let vector = position(&seen, "vector");
    assert!(team_org < route && route < vector, "{seen:?}");

    let mut denied = team_update_harness();
    set_flag(&denied.recorder.route_deny, true);
    let error = denied.run().await.expect_err("the route check refuses");
    assert_eq!(exception(&error).error_type, "custom_admin_only_route");
    assert!(!denied.recorder.seen().contains(&"vector".to_owned()));

    let mut enforced = Harness::new().with_model("gpt-4").with_token(USER_KEY);
    enforced.pricing_settings.enforce_user_param = true;
    enforced
        .run()
        .await
        .expect_err("the user parameter is required");

    let mut overspent = Harness::new().with_model("gpt-4").with_token(USER_KEY);
    overspent.pricing_settings.max_budget = MaxBudget::Finite(Decimal::ONE);
    overspent.global_spend = Some(Decimal::TWO);
    let budget_error = overspent.run().await.expect_err("the proxy budget is over");
    assert_eq!(exception(&budget_error).error_type, "budget_exceeded");

    let mut guard = Harness::new().with_model("gpt-4").with_token(USER_KEY);
    guard.team = Some(team(GUARDRAIL_TEAM));
    guard
        .body
        .insert("guardrails".to_owned(), Json::List(Vec::new()));
    let guard_error = guard
        .run()
        .await
        .expect_err("the team forbids guardrail changes");
    assert!(
        guard_error
            .to_string()
            .contains("does not have permission to modify guardrails"),
        "{guard_error}"
    );
}

#[tokio::test]
async fn enrichment_only_catches_http() {
    let mut caught = team_update_harness();
    set_flag(&caught.recorder.organization_http, true);
    caught
        .run()
        .await
        .expect("the enrichment treats the HTTPException as missing");
    assert!(saw(&caught.recorder.seen(), "route "));

    let mut escaped = team_update_harness();
    set_text(
        &escaped.recorder.organization_other,
        "the team reader failed",
    );
    let error = escaped
        .run()
        .await
        .expect_err("the failed team read escapes");
    assert!(error.to_string().contains("the team reader failed"));
    assert!(!saw(&escaped.recorder.seen(), "route "));
}

#[tokio::test]
async fn route_false_return_is_ignored() {
    let mut harness = Harness::new().with_model("gpt-4").with_token(USER_KEY);
    *harness
        .recorder
        .route_result
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = false;
    harness
        .run()
        .await
        .expect("the gate enforces by raising, its answer is ignored");
}

#[tokio::test]
async fn success_returns_true() {
    let mut harness = Harness::new().with_model("gpt-4").with_token(USER_KEY);
    assert!(harness.run().await.expect("the request passes"));
    let seen = harness.recorder.seen();
    assert!(seen.contains(&"pre_seed".to_owned()), "{seen:?}");
    assert!(seen.contains(&"key_tags".to_owned()), "{seen:?}");
    assert_eq!(
        *harness
            .recorder
            .vectors
            .lock()
            .unwrap_or_else(PoisonError::into_inner),
        1
    );
}

#[test]
fn model_names_and_alias_maps_carry_only_names() {
    assert!(!names_model(&RequestedModels::None));
    assert!(!names_model(&RequestedModels::One(String::new())));
    assert!(names_model(&RequestedModels::One("gpt-4".to_owned())));
    assert!(!names_model(&RequestedModels::Many(Vec::new())));
    assert!(names_model(&RequestedModels::Many(vec![
        "gpt-4".to_owned()
    ])));

    let plain = key(r#"{"token":"sk-plain"}"#);
    assert!(team_aliases(Some(&plain)).is_empty());
    assert!(key_aliases(Some(&plain)).is_empty());
    assert!(team_aliases(None).is_empty());

    let mut aliased = key(r#"{"token":"sk-aliased"}"#);
    aliased.view.team_model_aliases = Some(Payload(BTreeMap::from([(
        "claude".to_owned(),
        JsonData::String("gpt-4".to_owned()),
    )])));
    aliased.view.token.aliases = Payload(BTreeMap::from([(
        "claude".to_owned(),
        JsonData::String("gpt-4".to_owned()),
    )]));
    let expected = BTreeMap::from([("claude".to_owned(), "gpt-4".to_owned())]);
    assert_eq!(team_aliases(Some(&aliased)), expected);
    assert_eq!(key_aliases(Some(&aliased)), expected);
}

#[test]
fn deployment_route_gate_forwards_the_denial_and_the_allow() {
    let body = JsonObject::new();
    let refused = RouteRequest {
        route: "/v1/chat/completions",
        method: Some("POST"),
        user_id_query: None,
        body: &body,
        token: None,
        user: None,
        registry: &EMPTY_ROUTES,
        admin_only_routes: &[],
        team_allowed_routes: &[],
    };
    let Err(_refusal) = DeploymentRouteGate.check(&refused) else {
        panic!("a request with no token is refused");
    };

    let token = key(r#"{"token":"sk-plain"}"#);
    let allowed = RouteRequest {
        route: "/v1/chat/completions",
        method: Some("POST"),
        user_id_query: None,
        body: &body,
        token: Some(&token),
        user: None,
        registry: &EMPTY_ROUTES,
        admin_only_routes: &[],
        team_allowed_routes: &[],
    };
    assert!(
        DeploymentRouteGate
            .check(&allowed)
            .expect("the LLM route is allowed")
    );
}
