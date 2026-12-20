use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_server_management::scim_access_reconciliation::membership::RosterWrite;
use betterlite_server_management::scim_access_reconciliation::membership::error::RosterWriteError;
use betterlite_server_management::scim_access_reconciliation::membership::ports::{
    MemberRequest, TeamMembershipWrite,
};
use betterlite_server_management::scim_user_delete::roster::TeamMemberRemoval;
use betterlite_server_management::team_member_delete::error::MemberDeleteError;
use betterlite_server_management::team_member_delete::request::MemberDeleteInput;
use betterlite_server_management::user_fields::membership::TeamAddCall;
use std::sync::Arc;

use crate::routes::team_member_delete::engine::Engine;
use crate::routes::team_member_writes::NativeEnrollment;

pub(super) struct Members {
    pub(super) add: Arc<NativeEnrollment>,
    pub(super) remove: Engine,
}

#[async_trait]
impl TeamMembershipWrite for Members {
    async fn write_member(
        &self,
        write: &RosterWrite,
        auth: &UserAPIKeyAuth,
    ) -> Result<(), RosterWriteError> {
        match MemberRequest::from(write) {
            MemberRequest::Add(request) => self
                .add
                .add_native(&TeamAddCall {
                    request: &request,
                    caller: auth,
                })
                .await
                .map_err(RosterWriteError::Add),
            MemberRequest::Remove(input) => self
                .remove
                .remove_member(&input, auth)
                .await
                .map_err(RosterWriteError::Remove),
        }
    }
}

#[async_trait]
impl TeamMemberRemoval for Members {
    async fn remove_member(
        &self,
        team_id: &str,
        user_id: &str,
        principal: &UserAPIKeyAuth,
    ) -> Result<(), MemberDeleteError> {
        let target = MemberDeleteInput {
            team_id: Some(team_id.to_owned()),
            user_id: Some(user_id.to_owned()),
            user_email: None,
        };
        self.remove.remove_member(&target, principal).await
    }
}
