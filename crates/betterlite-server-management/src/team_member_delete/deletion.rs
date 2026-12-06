use std::collections::BTreeSet;

use async_trait::async_trait;
use betterlite_auth::auth_key_lookup::jwt::JwtMappingSource;

// ast-grep-ignore: no-long-names
use betterlite_auth::auth_key_lookup::jwt::get_jwt_key_mapping_cache_keys_for_tokens;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::member::Member;
use betterlite_db::team_rows::team::LiteLLMTeamTable;

use super::error::{MemberDeleteError, MemberDeleteRejection};
use super::projection::{MemberAddress, MemberCleanup, cleanup_members_with_roles};
use crate::bulk_team_removal::removal::writes::key_tokens;
use betterlite_server_base::audit_events::identity::CallerIdentity;

#[async_trait]
pub trait MemberDeleteTables: Send + Sync {
    async fn lock_team(&self, team_id: &str) -> Result<(), MemberDeleteError>;

    async fn roster(&self, team_id: &str) -> Result<Option<Vec<Member>>, MemberDeleteError>;

    async fn users_by_ids(
        &self,
        user_ids: &[String],
    ) -> Result<Vec<LiteLLMUserTable>, MemberDeleteError>;

    async fn users_by_email(&self, email: &str)
    -> Result<Vec<LiteLLMUserTable>, MemberDeleteError>;

    async fn tokens(
        &self,
        team_id: &str,
        user_ids: &[String],
    ) -> Result<Vec<LiteLLMVerificationToken>, MemberDeleteError>;

    async fn write_roster(&self, team_id: &str, kept: &[Member]) -> Result<(), MemberDeleteError>;

    async fn write_user_teams(
        &self,
        user_id: &str,
        teams: &[String],
    ) -> Result<(), MemberDeleteError>;

    async fn delete_membership(
        &self,
        team_id: &str,
        user_id: &str,
    ) -> Result<(), MemberDeleteError>;

    async fn archive_tokens(
        &self,
        keys: &[LiteLLMVerificationToken],
        caller: &CallerIdentity,
    ) -> Result<(), MemberDeleteError>;

    async fn delete_tokens(
        &self,
        team_id: &str,
        user_ids: &[String],
    ) -> Result<(), MemberDeleteError>;
}

// the transaction opens with a team lock and a fresh roster read, so the removal is one committed unit
#[async_trait]
pub trait MemberDeleteSession: Send + Sync {
    async fn find_team(&self, team_id: &str)
    -> Result<Option<LiteLLMTeamTable>, MemberDeleteError>;

    async fn delete_member(
        &self,
        team_id: &str,
        address: &MemberAddress,
        caller: &CallerIdentity,
        jwt: &dyn JwtMappingSource,
    ) -> Result<DeletionOutcome, MemberDeleteError>;
}

#[derive(Debug, Clone)]
pub struct DeletionOutcome {
    pub before_members: Vec<Member>,
    pub after_members: Vec<Member>,
    pub deleted_keys: Vec<LiteLLMVerificationToken>,
    pub jwt_mapping_cache_keys: Vec<String>,
    pub deleted_user_ids: Vec<String>,
}

struct DeletedKeys<'keys> {
    keys: &'keys [LiteLLMVerificationToken],
    user_ids: &'keys [String],
    caller: &'keys CallerIdentity,
}

pub async fn delete_members_from_team(
    tables: &dyn MemberDeleteTables,
    team_id: &str,
    address: &MemberAddress,
    caller: &CallerIdentity,
    jwt: &dyn JwtMappingSource,
) -> Result<DeletionOutcome, MemberDeleteError> {
    tables.lock_team(team_id).await?;
    let Some(roster) = tables.roster(team_id).await? else {
        return Err(MemberDeleteError::Rejection(
            MemberDeleteRejection::UnknownTeam(team_id.to_owned()),
        ));
    };
    let cleanup = cleanup_members_with_roles(&roster, address);
    let addressed = addressed_user_ids(address, &cleanup);
    let users = load_user_rows(tables, address, &addressed).await?;
    let stale_users: Vec<LiteLLMUserTable> = users
        .iter()
        .filter(|user| user.teams.iter().any(|team| team == team_id))
        .cloned()
        .collect();
    let cleanup_users: &[LiteLLMUserTable] = if cleanup.removed.is_empty() {
        &stale_users
    } else {
        &users
    };
    let mut user_ids_to_delete = addressed;
    for user in cleanup_users {
        user_ids_to_delete.insert(user.user_id.clone());
    }
    if cleanup.removed.is_empty() && stale_users.is_empty() {
        return Err(MemberDeleteError::Rejection(
            MemberDeleteRejection::UserNotInTeam,
        ));
    }
    let deleted_user_ids: Vec<String> = user_ids_to_delete.iter().cloned().collect();
    let keys = keys_for(tables, team_id, &deleted_user_ids).await?;
    let jwt_mapping_cache_keys =
        // ast-grep-ignore: no-long-names
        get_jwt_key_mapping_cache_keys_for_tokens(&key_tokens(&keys), jwt).await?;
    write_roster_and_memberships(tables, team_id, &cleanup, &stale_users, &deleted_user_ids)
        .await?;
    archive_and_delete_keys(
        tables,
        team_id,
        DeletedKeys {
            keys: &keys,
            user_ids: &deleted_user_ids,
            caller,
        },
    )
    .await?;
    Ok(DeletionOutcome {
        before_members: roster,
        after_members: cleanup.kept,
        deleted_keys: keys,
        jwt_mapping_cache_keys,
        deleted_user_ids,
    })
}

fn addressed_user_ids(address: &MemberAddress, cleanup: &MemberCleanup) -> BTreeSet<String> {
    if cleanup.removed.is_empty() {
        return address.user_id.iter().cloned().collect();
    }
    cleanup
        .removed
        .iter()
        .filter_map(|member| member.base.user_id.clone())
        .collect()
}

async fn load_user_rows(
    tables: &dyn MemberDeleteTables,
    address: &MemberAddress,
    addressed: &BTreeSet<String>,
) -> Result<Vec<LiteLLMUserTable>, MemberDeleteError> {
    if !addressed.is_empty() {
        let user_ids: Vec<String> = addressed.iter().cloned().collect();
        return tables.users_by_ids(&user_ids).await;
    }
    let Some(email) = address.user_email.as_deref() else {
        return Ok(Vec::new());
    };
    tables.users_by_email(email).await
}

async fn keys_for(
    tables: &dyn MemberDeleteTables,
    team_id: &str,
    user_ids: &[String],
) -> Result<Vec<LiteLLMVerificationToken>, MemberDeleteError> {
    if user_ids.is_empty() {
        return Ok(Vec::new());
    }
    tables.tokens(team_id, user_ids).await
}

async fn write_roster_and_memberships(
    tables: &dyn MemberDeleteTables,
    team_id: &str,
    cleanup: &MemberCleanup,
    stale_users: &[LiteLLMUserTable],
    user_ids: &[String],
) -> Result<(), MemberDeleteError> {
    if !cleanup.removed.is_empty() {
        tables.write_roster(team_id, &cleanup.kept).await?;
    }
    for user in stale_users {
        let teams: Vec<String> = user
            .teams
            .iter()
            .filter(|team| *team != team_id)
            .cloned()
            .collect();
        tables.write_user_teams(&user.user_id, &teams).await?;
    }
    for user_id in user_ids {
        tables.delete_membership(team_id, user_id).await?;
    }
    Ok(())
}

async fn archive_and_delete_keys(
    tables: &dyn MemberDeleteTables,
    team_id: &str,
    deleted: DeletedKeys<'_>,
) -> Result<(), MemberDeleteError> {
    if deleted.user_ids.is_empty() {
        return Ok(());
    }
    if !deleted.keys.is_empty() {
        tables.archive_tokens(deleted.keys, deleted.caller).await?;
    }
    tables.delete_tokens(team_id, deleted.user_ids).await
}
