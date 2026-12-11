#![cfg(test)]

use super::Members;
use crate::routes::tests::{empty_config, state_for};
use crate::routes::{team_member_delete, team_member_writes};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_server_management::scim_access_reconciliation::membership::RosterWrite;
use betterlite_server_management::scim_access_reconciliation::membership::error::RosterWriteError;
use betterlite_server_management::scim_access_reconciliation::membership::ports::TeamMembershipWrite as _;
use betterlite_server_management::team_member_delete::error::{
    MemberDeleteError, MemberDeleteRejection,
};
use betterlite_server_management::team_member_writes::error::MemberWriteError;
use std::collections::BTreeMap;

#[tokio::test]
async fn roster_uses_production_add_and_remove_errors() {
    let state = state_for(&empty_config());
    let members = Members {
        add: team_member_writes::engine::build(&state),
        remove: team_member_delete::engine::build(&state),
    };
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let add = RosterWrite::Add {
        user_id: "user".to_owned(),
        team_id: "team".to_owned(),
    };
    assert!(matches!(
        members.write_member(&add, &auth).await,
        Err(RosterWriteError::Add(MemberWriteError::Detail {
            status: 500,
            ..
        }))
    ));
    let remove = RosterWrite::Remove {
        user_id: "user".to_owned(),
        team_id: "team".to_owned(),
    };
    assert!(matches!(
        members.write_member(&remove, &auth).await,
        Err(RosterWriteError::Remove(MemberDeleteError::Rejection(
            MemberDeleteRejection::NoDatabase
        )))
    ));
}
