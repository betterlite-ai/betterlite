use super::{budgets::Budgets, permissions::Reads, stores::Store};
use crate::mcp::source_reads::LiveAccessReads;
use betterlite_auth::agent_access_groups::ceiling::AgentAccessGroups;
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::auth_tenant_budgets::TenantAdmission;
use betterlite_auth::request_quota_view::{RequestQuotaViewExt as _, ServerOnlyFields};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::team_budget_admission::TeamAdmission;
use betterlite_mcp::access::{AccessReads as _, BudgetState};
use std::collections::BTreeMap;

type Ports<'deps> = LiveAccessReads<'deps, Reads, Reads>;

pub(super) async fn team_reads(reads: &Ports<'_>, store: &Store, budgets: &Budgets) {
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
    Box::pin(budget_reads(reads, store, budgets)).await;
}

async fn budget_reads(reads: &Ports<'_>, store: &Store, budgets: &Budgets) {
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
}

pub(super) async fn permission_reads(reads: &Ports<'_>) {
    let plain = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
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
}

pub(super) async fn managed_reads(reads: &Ports<'_>) {
    let plain = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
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
}

pub(super) async fn disconnected(
    teams: &mut TeamLookup,
    team_budget: &TeamAdmission<'_>,
    org_budget: &TenantAdmission<'_>,
) {
    teams.database = None;
    let disconnected = LiveAccessReads {
        teams,
        team_budget,
        org_budget,
        organizations: None,
        permissions: Reads::default(),
        managed_ceilings: AgentAccessGroups {
            reads: Reads::default(),
        },
    };
    assert!(!disconnected.has_database());
    disconnected.team("team", false).await.unwrap_err();
}
