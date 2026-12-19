use std::collections::BTreeSet;

use axum::http::StatusCode;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::loader::ConfigError;
use betterlite_config::sections::auth_user_lookup::DefaultUserParams;
use betterlite_config::sections::default_user_teams::{DefaultTeam, DefaultTeamRole, teams};
use betterlite_core::budget_reset::ResetClocks;
use betterlite_server_base::key_fields::values::Amount;
use betterlite_server_base::management_guards::duration::validate_budget_duration;
use uuid::Uuid;

use crate::bulk_user_write::contracts::{PendingUser, RowFailure};
use crate::key_delegation::caller::Caller;
use crate::key_delegation::permissions::check_permissions_access;
use crate::key_delegation::request::Sent;
use crate::key_policy_fields::KeyClock;
use crate::proxy_request_contracts::user::{NewUserRequestTeam, NewUserTeams, TeamUserRole};
use crate::user_contracts::bulk_new::BulkNewUserItem;

pub struct PartitionContext<'context> {
    pub caller: Caller,
    pub defaults: Option<&'context DefaultUserParams>,
    pub clock: KeyClock<'context>,
    pub new_id: &'context (dyn Fn() -> Uuid + Send + Sync),
}

pub(crate) fn normalized_email(email: Option<&str>) -> Option<String> {
    email
        .filter(|value| !value.is_empty())
        .map(|value| value.trim().to_lowercase())
}

pub(crate) fn requested_teams(
    item: &BulkNewUserItem,
    defaults: Option<&DefaultUserParams>,
) -> Result<Vec<NewUserRequestTeam>, ConfigError> {
    if let Some(team_id) = item.request.base.team_id.as_ref().and_then(Option::as_ref) {
        return Ok(vec![NewUserRequestTeam {
            team_id: team_id.clone(),
            user_role: TeamUserRole::User,
            max_budget_in_team: None,
        }]);
    }
    match &item.request.teams {
        Some(NewUserTeams::Records(records)) => Ok(records.clone()),
        Some(NewUserTeams::Ids(ids)) => Ok(ids
            .iter()
            .map(|team_id| NewUserRequestTeam {
                team_id: team_id.clone(),
                user_role: TeamUserRole::User,
                max_budget_in_team: None,
            })
            .collect()),
        None => {
            let configured = teams(defaults)?;
            Ok(configured
                .check()
                .unwrap_or_default()
                .iter()
                .map(default_team)
                .collect())
        }
    }
}

fn default_team(team: &DefaultTeam) -> NewUserRequestTeam {
    match team {
        DefaultTeam::Id(team_id) => NewUserRequestTeam {
            team_id: team_id.clone(),
            user_role: TeamUserRole::User,
            max_budget_in_team: None,
        },
        DefaultTeam::Record(record) => NewUserRequestTeam {
            team_id: record.team_id.clone(),
            user_role: match record.user_role {
                DefaultTeamRole::User => TeamUserRole::User,
                DefaultTeamRole::Admin => TeamUserRole::Admin,
            },
            max_budget_in_team: record.max_budget_in_team.map(Amount),
        },
    }
}

pub fn partition_rows(
    users: &[BulkNewUserItem],
    context: &PartitionContext<'_>,
) -> Result<(Vec<PendingUser>, Vec<RowFailure>), ConfigError> {
    let assigned = assign_ids(users, context.new_id);
    let mut ids = BTreeSet::new();
    let mut emails = BTreeSet::new();
    let mut pending = Vec::new();
    let mut failures = Vec::new();
    for (index, (item, user_id)) in users.iter().zip(assigned).enumerate() {
        let failure = duplicate_error(item, &user_id, &mut ids, &mut emails)
            .or_else(|| row_error(item, context));
        if let Some(error) = failure {
            failures.push(RowFailure {
                index,
                user_id: Some(user_id),
                user_email: item.request.user_email.clone(),
                error,
            });
        } else {
            pending.push(PendingUser {
                index,
                request: item.clone(),
                user_id,
                teams: requested_teams(item, context.defaults)?,
            });
        }
    }
    Ok((pending, failures))
}

fn assign_ids(users: &[BulkNewUserItem], new_id: &(dyn Fn() -> Uuid + Send + Sync)) -> Vec<String> {
    users
        .iter()
        .map(|item| {
            item.request
                .base
                .user_id
                .clone()
                .flatten()
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| new_id().to_string())
        })
        .collect()
}

fn duplicate_error(
    item: &BulkNewUserItem,
    id: &str,
    ids: &mut BTreeSet<String>,
    emails: &mut BTreeSet<String>,
) -> Option<String> {
    let first_id = ids.insert(id.to_owned());
    let first_email = normalized_email(item.request.user_email.as_deref())
        .is_none_or(|email| emails.insert(email));
    if !first_id {
        return Some(format!("Duplicate user_id in request: {id}"));
    }
    if !first_email {
        return Some(format!(
            "Duplicate user_email in request: {}",
            item.request.user_email.as_deref().unwrap_or_default()
        ));
    }
    None
}

fn row_error(item: &BulkNewUserItem, context: &PartitionContext<'_>) -> Option<String> {
    if let Some(error) = admin_role_error(item.request.user_role, context.caller.role) {
        return Some(error);
    }
    let clocks = ResetClocks {
        reset_now: context.clock.now,
        calendar_now: context.clock.now,
        calendar_timezone: None,
    };
    if let Err(error) = validate_budget_duration(
        item.request
            .base
            .budget_duration
            .as_ref()
            .and_then(Option::as_deref),
        StatusCode::BAD_REQUEST,
        context.clock.reset,
        clocks,
        context.clock.database,
    ) {
        return Some(error.to_string());
    }
    let permissions = Sent {
        supplied: item.request.base.permissions.is_some(),
        value: item.request.base.permissions.clone().flatten(),
    };
    check_permissions_access(&permissions, context.caller)
        .err()
        .map(|error| error.to_string())
}

fn admin_role_error(requested: Option<UserRole>, caller: Option<UserRole>) -> Option<String> {
    if matches!(
        requested,
        Some(UserRole::ProxyAdmin | UserRole::ProxyAdminViewer)
    ) && caller != Some(UserRole::ProxyAdmin)
    {
        return Some(format!(
            "Only proxy admins can create administrative users (proxy_admin, proxy_admin_viewer). Requested role: {}. Caller role: {}",
            requested.map(|role| role.to_string()).unwrap_or_default(),
            caller.map(|role| role.to_string()).unwrap_or_default()
        ));
    }
    None
}
