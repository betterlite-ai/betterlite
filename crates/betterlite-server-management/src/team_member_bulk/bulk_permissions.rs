use std::collections::BTreeSet;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::user_roles::UserRole;

use crate::team_member_bulk::ports::{
    TeamPermissionRow, TeamPermissionTables, TeamPermissionUpdate,
};
use crate::team_member_writes::error::{InternalFailure, MemberWriteError};
use crate::team_request_contracts::permissions::{
    BulkPermissionUpdateRequest, BulkPermissionUpdateResponse,
};
use crate::team_request_contracts::values::KeyManagementRoutes;
use crate::ui_settings_routes::decode::list_repr;

const PAGE_SIZE: usize = 500;

// bulk_update_team_member_permissions: only proxy admins, appending into each target team's existing list.
pub struct BulkTeamMemberPermissions<'deps> {
    pub tables: Option<&'deps dyn TeamPermissionTables>,
}

impl BulkTeamMemberPermissions<'_> {
    pub async fn run(
        &self,
        request: &BulkPermissionUpdateRequest,
        auth: &UserAPIKeyAuth,
    ) -> Result<BulkPermissionUpdateResponse, MemberWriteError> {
        let Some(tables) = self.tables else {
            return Err(MemberWriteError::Detail {
                status: 500_u16,
                message: String::from("No db connected"),
            });
        };
        if auth.extra.user_role != Some(UserRole::ProxyAdmin) {
            return Err(MemberWriteError::Detail {
                status: 403_u16,
                message: String::from("Only proxy admins can bulk-update team permissions"),
            });
        }
        if request.permissions.is_empty() {
            return Ok(BulkPermissionUpdateResponse {
                message: String::from("No permissions provided"),
                teams_updated: 0_i64,
                permissions_appended: None,
            });
        }
        let targets = target_mode(request)?;
        let appended = permission_strings(&request.permissions)?;
        let additions: BTreeSet<&str> = appended.iter().map(String::as_str).collect();
        let teams_updated = match targets {
            Some(team_ids) => specific(tables, team_ids, &additions).await?,
            None => every_page(tables, &additions).await?,
        };
        Ok(BulkPermissionUpdateResponse {
            message: String::from("Team permissions updated successfully"),
            teams_updated,
            permissions_appended: Some(appended),
        })
    }
}

// LiteLLM validates the target mode only after the empty-list answer, so an empty list skips both checks.
fn target_mode(
    request: &BulkPermissionUpdateRequest,
) -> Result<Option<&[String]>, MemberWriteError> {
    let team_ids = request
        .team_ids
        .as_deref()
        .filter(|team_ids| !team_ids.is_empty());
    if !request.apply_to_all_teams && team_ids.is_none() {
        return Err(bad_request(
            "Must provide team_ids or set apply_to_all_teams=true",
        ));
    }
    if request.apply_to_all_teams && team_ids.is_some() {
        return Err(bad_request(
            "Cannot set both apply_to_all_teams=true and team_ids",
        ));
    }
    Ok(team_ids)
}

async fn specific(
    tables: &dyn TeamPermissionTables,
    team_ids: &[String],
    additions: &BTreeSet<&str>,
) -> Result<i64, MemberWriteError> {
    let teams = tables.by_ids(team_ids).await?;
    let found: BTreeSet<&str> = teams.iter().map(|team| team.team_id.as_str()).collect();
    let requested: BTreeSet<&str> = team_ids.iter().map(String::as_str).collect();
    let missing: Vec<String> = requested
        .difference(&found)
        .map(|team_id| (*team_id).to_owned())
        .collect();
    if !missing.is_empty() {
        return Err(MemberWriteError::Detail {
            status: 404_u16,
            message: format!("Team(s) not found: {}", list_repr(&missing)),
        });
    }
    commit(tables, &merge(&teams, additions)).await
}

// _append_permissions_to_all_teams: 500 rows ordered by id, the last id as cursor with skip=1, one commit per page.
async fn every_page(
    tables: &dyn TeamPermissionTables,
    additions: &BTreeSet<&str>,
) -> Result<i64, MemberWriteError> {
    let mut updated = 0_i64;
    let mut cursor: Option<String> = None;
    loop {
        let page = tables.page_after(cursor.as_deref(), PAGE_SIZE).await?;
        if page.is_empty() {
            break;
        }
        let last_page = page.len() < PAGE_SIZE;
        updated = updated.saturating_add(commit(tables, &merge(&page, additions)).await?);
        let Some(last) = page.last() else {
            break;
        };
        cursor = Some(last.team_id.clone());
        if last_page {
            break;
        }
    }
    Ok(updated)
}

// _compute_and_batch_updates: skip a team that already has every permission, sort the merged list.
fn merge(teams: &[TeamPermissionRow], additions: &BTreeSet<&str>) -> Vec<TeamPermissionUpdate> {
    teams
        .iter()
        .filter_map(|team| {
            let existing: BTreeSet<&str> = team
                .team_member_permissions
                .as_deref()
                .unwrap_or_default()
                .iter()
                .map(String::as_str)
                .collect();
            if additions.is_subset(&existing) {
                return None;
            }
            let permissions = existing
                .union(additions)
                .map(|permission| (*permission).to_owned())
                .collect();
            Some(TeamPermissionUpdate {
                team_id: team.team_id.clone(),
                permissions,
            })
        })
        .collect()
}

async fn commit(
    tables: &dyn TeamPermissionTables,
    updates: &[TeamPermissionUpdate],
) -> Result<i64, MemberWriteError> {
    if updates.is_empty() {
        return Ok(0_i64);
    }
    tables.write_permissions(updates).await?;
    Ok(i64::try_from(updates.len()).unwrap_or(i64::MAX))
}

// KeyManagementRoutes keeps its string private; the validated values cross back through serde.
fn permission_strings(
    permissions: &[KeyManagementRoutes],
) -> Result<Vec<String>, MemberWriteError> {
    let value = serde_json::to_value(permissions).map_err(InternalFailure::from)?;
    let strings: Vec<String> = serde_json::from_value(value).map_err(InternalFailure::from)?;
    Ok(strings)
}

fn bad_request(message: &str) -> MemberWriteError {
    MemberWriteError::Detail {
        status: 400_u16,
        message: message.to_owned(),
    }
}
