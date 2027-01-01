use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_pubsub::endpoint::RedisAuthPubSub;
use betterlite_auth::auth_pubsub::publish::PublishTasks;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_server_management::scim_access_reconciliation::cleanup::postgres::PostgresScimUserReferences;
use betterlite_server_management::scim_access_reconciliation::key_blocks::ports::AuthStoreKeyEviction;
use betterlite_server_management::scim_access_reconciliation::key_blocks::postgres::PostgresScimKeyRows;
use betterlite_server_management::scim_access_reconciliation::membership::RosterWrite;
use betterlite_server_management::scim_access_reconciliation::membership::error::RosterWriteError;
use betterlite_server_management::scim_access_reconciliation::membership::ports::{
    MemberRequest, TeamMembershipWrite,
};
use betterlite_server_management::scim_projections::lookups::ScimLookups;
use betterlite_server_management::scim_user_delete::ScimUserDeletion;
use betterlite_server_management::scim_user_delete::roster::TeamMemberRemoval;
use betterlite_server_management::team_member_delete::error::MemberDeleteError;
use betterlite_server_management::team_member_delete::request::MemberDeleteInput;
use betterlite_server_management::user_fields::membership::TeamAddCall;

use super::error::RepairError;
use crate::routes::team_member_delete::engine::Engine;
use crate::routes::team_member_writes::NativeEnrollment;

pub(super) struct Members {
    pub(super) add: Arc<NativeEnrollment>,
    pub(super) delete: Engine,
}

#[async_trait]
impl TeamMembershipWrite for Members {
    async fn write_member(
        &self,
        write: &RosterWrite,
        auth: &UserAPIKeyAuth,
    ) -> Result<(), RosterWriteError> {
        match MemberRequest::from(write) {
            MemberRequest::Add(request) => {
                let call = TeamAddCall {
                    request: &request,
                    caller: auth,
                };
                Box::pin(self.add.add_native(&call))
                    .await
                    .map_err(RosterWriteError::Add)
            }
            MemberRequest::Remove(input) => Box::pin(self.delete.remove_member(&input, auth))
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
        let request = MemberDeleteInput {
            team_id: Some(team_id.to_owned()),
            user_id: Some(user_id.to_owned()),
            user_email: None,
        };
        Box::pin(self.delete.remove_member(&request, principal)).await
    }
}

impl Members {
    pub(super) async fn delete_placeholder(
        &self,
        lookups: ScimLookups<'_>,
        user_id: &str,
    ) -> Result<(), RepairError> {
        let stores = lookups.stores;
        let store = stores.writer.as_ref();
        let invalidation = self
            .delete
            .invalidation
            .as_deref()
            .ok_or(RepairError::NoDatabase)?;
        let deletion = ScimUserDeletion::<RedisAuthPubSub> {
            lookups,
            members: self,
            keys: &PostgresScimKeyRows { store },
            key_eviction: &AuthStoreKeyEviction { invalidation },
            references: &PostgresScimUserReferences { store },
            eviction: invalidation,
            tasks: &PublishTasks::default(),
            endpoint: None,
        };
        deletion.delete_user(user_id).await?;
        Ok(())
    }
}
