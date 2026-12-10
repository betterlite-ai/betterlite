use std::panic::Location;
use std::sync::Arc;

use betterlite_auth::auth_pubsub::endpoint::AuthPubSub;
use betterlite_auth::auth_pubsub::eviction::LocalEviction;
use betterlite_auth::auth_pubsub::publish::{PublishTasks, evict_and_broadcast};
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_rows::team::LiteLLMTeamTable;

pub mod error;
mod faults;
pub mod roster;
mod teams;
mod user_row;

mod tests;

use self::error::ScimUserDeleteError;
use self::roster::{TeamMemberRemoval, proxy_admin};
use self::teams::{clear_legacy_member, load_teams};
use self::user_row::delete_user_row;
use crate::scim_access_reconciliation::cleanup::delete_rows_referencing_user;
use crate::scim_access_reconciliation::cleanup::ports::ScimUserReferences;
use crate::scim_access_reconciliation::key_blocks::ports::{ScimKeyEviction, ScimKeyRows};
use crate::scim_access_reconciliation::key_blocks::set_user_keys_blocked;
use crate::scim_projections::error::ProjectionError;
use crate::scim_projections::lookups::ScimLookups;

// delete_user: the SCIM deletion B1638's route and B1643's merge both run, holding the services and cache handles the caller builds
pub struct ScimUserDeletion<'deps, Endpoint: AuthPubSub + 'static> {
    pub lookups: ScimLookups<'deps>,
    pub members: &'deps dyn TeamMemberRemoval,
    pub keys: &'deps dyn ScimKeyRows,
    pub key_eviction: &'deps dyn ScimKeyEviction,
    pub references: &'deps dyn ScimUserReferences,
    pub eviction: &'deps dyn LocalEviction,
    pub tasks: &'deps PublishTasks,
    pub endpoint: Option<&'deps Arc<Endpoint>>,
}

impl<Endpoint: AuthPubSub + 'static> ScimUserDeletion<'_, Endpoint> {
    // no transaction wraps the steps: each write commits on its own, a failure keeps the writes before it, and only a deleted user is evicted
    pub async fn delete_user(&self, user_id: &str) -> Result<(), ScimUserDeleteError> {
        tracing::debug!("SCIM DELETE USER request for user_id={user_id}");
        let Some(store) = self.lookups.connected().ok() else {
            return Err(ScimUserDeleteError::NoDatabase);
        };
        let user = self.load_user(user_id).await?;
        let teams = load_teams(store, &user.teams).await?;
        self.leave_teams(store, &teams, user_id).await?;
        self.block_keys(user_id).await?;
        delete_rows_referencing_user(self.references, user_id)
            .await
            .map_err(|source| ScimUserDeleteError::Cleanup {
                source: Box::new(source),
                location: Location::caller(),
            })?;
        delete_user_row(store, user_id).await?;
        evict_and_broadcast(
            &[user_id.to_owned()],
            self.eviction,
            self.tasks,
            self.endpoint,
        )
        .await;
        Ok(())
    }

    async fn load_user(&self, user_id: &str) -> Result<LiteLLMUserTable, ScimUserDeleteError> {
        match self.lookups.check_user_exists(user_id).await {
            Ok(user) => Ok(user),
            Err(ProjectionError::UserNotFound {
                user_id: missing_id,
            }) => Err(ScimUserDeleteError::UserNotFound {
                user_id: missing_id,
            }),
            Err(source) => Err(ScimUserDeleteError::UserRead {
                source: Box::new(source),
                location: Location::caller(),
            }),
        }
    }

    // the legacy members write comes first, and the roster check reads the row as it was read before that write
    async fn leave_teams(
        &self,
        store: &PostgresStore,
        teams: &[LiteLLMTeamTable],
        user_id: &str,
    ) -> Result<(), ScimUserDeleteError> {
        for team in teams {
            clear_legacy_member(store, team, user_id).await?;
            let rostered = team
                .fields
                .base
                .members_with_roles
                .iter()
                .any(|member| member.base.user_id.as_deref() == Some(user_id));
            if !rostered {
                continue;
            }
            let principal = proxy_admin().map_err(|source| ScimUserDeleteError::Principal {
                source: Box::new(source),
                location: Location::caller(),
            })?;
            self.members
                .remove_member(&team.fields.base.team_id, user_id, &principal)
                .await
                .map_err(|source| ScimUserDeleteError::MemberDelete {
                    team_id: team.fields.base.team_id.clone(),
                    source: Box::new(source),
                    location: Location::caller(),
                })?;
        }
        Ok(())
    }

    async fn block_keys(&self, user_id: &str) -> Result<(), ScimUserDeleteError> {
        set_user_keys_blocked(self.keys, self.key_eviction, user_id, true)
            .await
            .map_err(|source| ScimUserDeleteError::KeyBlock {
                source: Box::new(source),
                location: Location::caller(),
            })?;
        Ok(())
    }
}
