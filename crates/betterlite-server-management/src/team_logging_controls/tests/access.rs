use betterlite_server_base::team_access::access::TEAM_OR_ORG_ADMIN;
use betterlite_server_base::team_access::caller::TeamCaller;

use crate::team_logging_controls::access::team_access as production_team_access;

use super::*;

#[tokio::test]
async fn no_user_lookup_grants_no_org_admin() {
    let row = team("team-1", METADATA);
    let caller = TeamCaller {
        user_id: Some(String::from("u2")),
        user_role: Some(UserRole::InternalUser),
        team_id: Some(String::from("team-1")),
        team_service_account: false,
    };
    let allowed = production_team_access(None)
        .allows(&caller, &row.fields.base, &TEAM_OR_ORG_ADMIN)
        .await
        .unwrap();
    assert!(!allowed);
}
