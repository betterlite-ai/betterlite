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
