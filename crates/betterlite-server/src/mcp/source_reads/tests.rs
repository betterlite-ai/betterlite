#![cfg(test)]
use super::{map_team, team_budget};
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::team_budget_admission::error::TeamBudgetError;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_mcp::access::BudgetState;

#[test]
fn maps_members_limits_and_missing_rows() {
    let team: LiteLLMTeamTable = serde_json::from_str(r#"{"team_id":"team","organization_id":"org","members_with_roles":[{"user_id":"human","role":"user"},{"user_email":"unknown@example.com","role":"user"}],"metadata":{"mcp_rpm_limit":{"server":0}}}"#).unwrap();
    let mapped = map_team(team).unwrap();
    assert_eq!(mapped.team_id, "team");
    assert_eq!(mapped.organization_id.as_deref(), Some("org"));
    assert_eq!(mapped.member_user_ids, ["human"]);
    assert_eq!(
        mapped.metadata_mcp_rpm_limit.unwrap().get("server"),
        Some(&0_i64)
    );
    assert!(
        super::team_row(Err(TeamLookupError::TeamNotFound {
            team_id: "missing".to_owned()
        }))
        .unwrap()
        .is_none()
    );
    super::team_row(Err(TeamLookupError::NoDatabase)).unwrap_err();
    assert_eq!(team_budget(Ok(())), BudgetState::Ok);
    assert!(matches!(
        team_budget(Err(TeamBudgetError::RecurseDepth {
            model: "model".to_owned()
        })),
        BudgetState::Failed(_)
    ));
}

mod budgets;
mod permissions;
mod stores;

#[tokio::test]
async fn live_ports_read_teams_budgets_permissions_and_managed_groups() {
    use super::LiveAccessReads;
    use betterlite_auth::agent_access_groups::ceiling::AgentAccessGroups;
    use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
    use betterlite_auth::auth_model_patterns::pattern::UnresolvedProviderInference;
    use betterlite_auth::auth_tenant_budgets::TenantAdmission;
    use betterlite_auth::request_quota_view::{RequestQuotaViewExt as _, ServerOnlyFields};
    use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
    use betterlite_auth::team_budget_admission::TeamAdmission;
    use betterlite_mcp::access::AccessReads as _;
    use std::collections::BTreeMap;
    use std::sync::Arc;
    let store = Arc::new(stores::Store::default());
    let mut teams = stores::lookup(&store);
    let budgets = budgets::Budgets::default();
    let models = ModelAccessContext {
        view: None,
        global_model_aliases: &BTreeMap::new(),
        compaction: None,
        provider: &UnresolvedProviderInference,
        max_recurse_depth: 10,
    };
    let team_budget = TeamAdmission {
        reader: &budgets,
        memberships: &budgets,
        defaults: &budgets,
        member_alerts: None,
        team_alerts: None,
        durations: &budgets,
        models: &models,
        now: "2026-01-01T00:00:00Z".parse().unwrap(),
    };
    let org_budget = TenantAdmission {
        reader: &budgets,
        alerts: None,
    };
    let reads = LiveAccessReads {
        teams: &teams,
        team_budget: &team_budget,
        org_budget: &org_budget,
        organizations: None,
        permissions: permissions::Reads::default(),
        managed_ceilings: AgentAccessGroups {
            reads: permissions::Reads::default(),
        },
    };
    assert!(reads.has_database());
    assert!(reads.team("missing", true).await.unwrap().is_none());
    *store.row.lock().unwrap() =
        Some(serde_json::from_str(r#"{"team_id":"team","spend":2,"max_budget":1}"#).unwrap());
    assert_eq!(
        reads.team("team", true).await.unwrap().unwrap().team_id,
        "team"
    );
    assert_eq!(
        store.calls.lock().unwrap().last().unwrap(),
        "team:team:true"
    );
    reads.team("team", false).await.unwrap().unwrap();
    assert!(store.calls.lock().unwrap().contains(&"cache".to_owned()));
    let plain = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    assert_eq!(
        reads.team_budget_state("team", None, &plain).await.unwrap(),
        BudgetState::Exceeded
    );
    assert_eq!(*budgets.calls.lock().unwrap(), ["spend:team:team"]);
    *store.row.lock().unwrap() = Some(serde_json::from_str(r#"{"team_id":"team"}"#).unwrap());
    assert_eq!(
        reads.team_budget_state("team", None, &plain).await.unwrap(),
        BudgetState::Ok
    );
    *store.row.lock().unwrap() = None;
    assert!(matches!(
        reads.team_budget_state("gone", None, &plain).await.unwrap(),
        BudgetState::Failed(_)
    ));
    assert!(!reads.key_declares_mcp_scope(None).await.unwrap());
    assert!(!reads.key_declares_mcp_scope(Some(&plain)).await.unwrap());
    assert!(
        !reads
            .key_or_team_declares_toolsets(Some(&plain))
            .await
            .unwrap()
    );
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(serde_json::from_str(r#"{"object_permission":{"object_permission_id":"own","mcp_servers":[],"mcp_toolsets":["tools"]}}"#).unwrap())).unwrap();
    assert!(reads.key_declares_mcp_scope(Some(&key)).await.unwrap());
    assert!(
        reads
            .key_or_team_declares_toolsets(Some(&key))
            .await
            .unwrap()
    );
    assert!(
        reads
            .managed_agent_ceilings(&plain)
            .await
            .unwrap()
            .is_empty()
    );
    let mut agent = plain;
    agent.attach_server_only_fields(ServerOnlyFields {
        managed_agent_policy: Some(serde_json::from_str(r#"{"agent_id":"agent","agent_name":"Agent","agent_card_params":{},"access_group_ids":["group"]}"#).unwrap()),
        invoked_agent_id: None, invoked_agent_policy: None, source_team_rpm_limits: None,
    });
    assert_eq!(
        reads.managed_agent_ceilings(&agent).await.unwrap(),
        [vec!["a", "b"]]
    );
    assert_eq!(
        *reads.managed_ceilings.reads.calls.lock().unwrap(),
        ["group:group:true"]
    );
    agent.attach_server_only_fields(ServerOnlyFields {
        managed_agent_policy: Some(serde_json::from_str(r#"{"agent_id":"agent","agent_name":"Agent","agent_card_params":{},"access_group_ids":["missing"]}"#).unwrap()),
        invoked_agent_id: None, invoked_agent_policy: None, source_team_rpm_limits: None,
    });
    reads.managed_agent_ceilings(&agent).await.unwrap_err();
    teams.database = None;
    let disconnected = LiveAccessReads {
        teams: &teams,
        team_budget: &team_budget,
        org_budget: &org_budget,
        organizations: None,
        permissions: permissions::Reads::default(),
        managed_ceilings: AgentAccessGroups {
            reads: permissions::Reads::default(),
        },
    };
    assert!(!disconnected.has_database());
    disconnected.team("team", false).await.unwrap_err();
}

#[test]
fn maps_budget_denials_and_other_failures() {
    use super::{org_budget, team_row};
    use betterlite_auth::auth_key_budgets::key_budget::Denial;
    use betterlite_auth::auth_tenant_budgets::error::TenantBudgetError;
    use betterlite_auth::current_spend::CurrentSpendError;
    use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
    use rust_decimal::Decimal;
    let denial = Denial {
        current_cost: Decimal::ONE,
        max_budget: Decimal::ONE,
        entity_type: "team".to_owned(),
        entity_id: None,
        message: "budget".to_owned(),
        status_code: 422,
    };
    assert_eq!(
        team_budget(Err(TeamBudgetError::Denied(denial.clone()))),
        BudgetState::Exceeded
    );
    assert_eq!(
        org_budget(Err(TenantBudgetError::Denied(denial))),
        BudgetState::Exceeded
    );
    assert_eq!(org_budget(Ok(())), BudgetState::Ok);
    let row: LiteLLMTeamTableCachedObj = serde_json::from_str(r#"{"team_id":"team"}"#).unwrap();
    assert_eq!(
        team_row(Ok(row)).unwrap().unwrap().fields.base.team_id,
        "team"
    );
    assert!(matches!(
        org_budget(Err(TenantBudgetError::Spend(
            CurrentSpendError::Unverifiable {
                counter_key: "spend:org:o".to_owned()
            }
        ))),
        BudgetState::Failed(_)
    ));
}

#[rstest::rstest]
#[case::absent("null")]
#[case::missing("{}")]
#[case::empty(r#"{"mcp_rpm_limit":{}}"#)]
#[case::nonobject(r#"{"mcp_rpm_limit":[]}"#)]
fn metadata_without_limits_is_none(#[case] metadata: &str) {
    let row =
        serde_json::from_str(&format!(r#"{{"team_id":"team","metadata":{metadata}}}"#)).unwrap();
    assert!(map_team(row).unwrap().metadata_mcp_rpm_limit.is_none());
}
#[rstest::rstest]
#[case::string(r#""bad""#)]
#[case::fraction("0.5")]
#[case::boolean("true")]
#[case::null("null")]
fn metadata_rejects_nonintegers(#[case] value: &str) {
    let row = serde_json::from_str(&format!(
        r#"{{"team_id":"team","metadata":{{"mcp_rpm_limit":{{"server":{value}}}}}}}"#
    ))
    .unwrap();
    map_team(row).unwrap_err();
}
