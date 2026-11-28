use std::collections::{BTreeMap, BTreeSet};

// ast-grep-ignore: no-long-names
use betterlite_auth::auth_key_lookup::jwt::get_jwt_key_mapping_cache_keys_for_tokens;
use betterlite_db::member_removal_identity::identity::MemberIdentity;

use super::error::UserBatchError;
use super::session::BatchRequest;
use super::tables::{DeletedKeys, UserBatchDeletion, UserBatchTables};
use crate::bulk_team_removal::removal::writes::key_tokens;
use crate::bulk_team_removal::removal::{RemovalTables, TeamRemoval, remove_members_from_team};

// _delete_users_tx: every team the users belong to is rewritten, then their rows go, in one transaction
pub async fn delete_users_tx(
    tables: &dyn UserBatchTables,
    removal_tables: &dyn RemovalTables,
    request: &BatchRequest<'_>,
) -> Result<UserBatchDeletion, UserBatchError> {
    let removals = remove_teams(tables, removal_tables, request).await?;
    let user_ids = candidate_ids(request);
    let remaining = delete_user_rows(tables, &user_ids, request).await?;
    let mut deleted_keys = remaining.keys;
    let mut jwt_mapping_cache_keys = remaining.jwt_mapping_cache_keys;
    for removal in removals.values() {
        deleted_keys.extend(removal.deleted_keys.iter().cloned());
        jwt_mapping_cache_keys.extend(removal.jwt_mapping_cache_keys.iter().cloned());
    }
    Ok(UserBatchDeletion {
        removals,
        deleted_keys,
        jwt_mapping_cache_keys,
    })
}

// existing teams only, by sorted id; a team a user still names but which no longer exists is skipped
async fn remove_teams(
    tables: &dyn UserBatchTables,
    removal_tables: &dyn RemovalTables,
    request: &BatchRequest<'_>,
) -> Result<BTreeMap<String, TeamRemoval>, UserBatchError> {
    let mut team_ids = tables.existing_teams(&team_union(request.teams_of)).await?;
    team_ids.sort();
    let mut removals = BTreeMap::new();
    for team_id in team_ids {
        let members = team_members(request, &team_id);
        let removal = remove_members_from_team(
            removal_tables,
            &team_id,
            &members,
            request.caller,
            request.jwt,
        )
        .await?;
        removals.insert(team_id, removal);
    }
    Ok(removals)
}

// _delete_user_rows: keys first, then the user's invitations, memberships and row
async fn delete_user_rows(
    tables: &dyn UserBatchTables,
    user_ids: &[String],
    request: &BatchRequest<'_>,
) -> Result<DeletedKeys, UserBatchError> {
    let keys = tables.user_keys(user_ids).await?;
    let jwt_mapping_cache_keys =
        get_jwt_mapping_cache_keys_for_tokens(&key_tokens(&keys), request.jwt).await?;
    if !keys.is_empty() {
        tables
            .archive_user_tokens(&keys, request.caller, request.changed_by)
            .await?;
        tables.delete_user_keys(user_ids).await?;
    }
    tables.delete_invitations(user_ids).await?;
    tables.delete_org_memberships(user_ids).await?;
    tables.delete_team_memberships(user_ids).await?;
    tables.delete_users(user_ids).await?;
    Ok(DeletedKeys {
        keys,
        jwt_mapping_cache_keys,
    })
}

fn candidate_ids(request: &BatchRequest<'_>) -> Vec<String> {
    request
        .users
        .iter()
        .map(|user| user.user_id.clone())
        .collect()
}

// the sorted union of the users' teams, as the one membership read names them
fn team_union(teams_of: &BTreeMap<String, BTreeSet<String>>) -> Vec<String> {
    teams_of
        .values()
        .flatten()
        .cloned()
        .collect::<BTreeSet<String>>()
        .into_iter()
        .collect()
}

fn team_members(request: &BatchRequest<'_>, team_id: &str) -> Vec<MemberIdentity> {
    request
        .users
        .iter()
        .filter(|user| {
            request
                .teams_of
                .get(&user.user_id)
                .is_some_and(|teams| teams.contains(team_id))
        })
        .map(|user| MemberIdentity {
            user_id: Some(user.user_id.clone()),
            user_email: user.user_email.clone(),
        })
        .collect()
}
