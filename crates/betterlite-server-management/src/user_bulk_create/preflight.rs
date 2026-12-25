use std::collections::{BTreeMap, BTreeSet};

use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_base::team_access::access::{TEAM_OR_ORG_ADMIN, TeamAccess};
use betterlite_server_base::team_access::caller::TeamCaller;
use futures_util::future::try_join_all;

use crate::bulk_user_write::contracts::{PendingUser, RowFailure};

use super::error::CreateError;
use super::partition::normalized_email;
use super::ports::Collaborators;

pub(super) struct Preflight {
    pub creatable: Vec<PendingUser>,
    pub failures: Vec<RowFailure>,
    pub teams: BTreeMap<String, LiteLLMTeamTable>,
}

pub(super) async fn preflight<B>(
    backend: &B,
    pending: Vec<PendingUser>,
    caller: &TeamCaller,
    access: &TeamAccess,
) -> Result<Preflight, CreateError<B::Error>>
where
    B: Collaborators,
{
    let (existing_ids, existing_emails) = conflicts(backend, &pending).await?;
    let teams = load_teams(backend, &pending).await?;
    let checks = try_join_all(
        teams
            .values()
            .map(|team| access.allows(caller, &team.fields.base, &TEAM_OR_ORG_ADMIN)),
    )
    .await?;
    let denied: BTreeMap<String, String> = teams
        .keys()
        .zip(checks)
        .filter(|(_, allowed)| !allowed)
        .map(|(id, _)| {
            (
                id.clone(),
                format!("Call not allowed. User not proxy admin OR team admin. team_id={id}"),
            )
        })
        .collect();
    let (creatable, failures) = classify(pending, &existing_ids, &existing_emails, &teams, &denied);
    // The billable count still runs for an empty batch; betterlite deliberately has no license seat cap.
    backend
        .billable_count()
        .await
        .map_err(CreateError::Collaborator)?;
    Ok(Preflight {
        creatable,
        failures,
        teams,
    })
}

fn classify(
    pending: Vec<PendingUser>,
    existing_ids: &BTreeSet<String>,
    existing_emails: &BTreeSet<String>,
    teams: &BTreeMap<String, LiteLLMTeamTable>,
    denied: &BTreeMap<String, String>,
) -> (Vec<PendingUser>, Vec<RowFailure>) {
    let mut creatable = Vec::new();
    let mut failures = Vec::new();
    for user in pending {
        let failure = db_failure(&user, existing_ids, existing_emails)
            .or_else(|| team_errors(&user, teams, denied));
        if let Some(error) = failure {
            failures.push(RowFailure {
                index: user.index,
                user_id: Some(user.user_id),
                user_email: user.request.request.user_email,
                error,
            });
        } else {
            creatable.push(user);
        }
    }
    (creatable, failures)
}

async fn load_teams<B>(
    backend: &B,
    pending: &[PendingUser],
) -> Result<BTreeMap<String, LiteLLMTeamTable>, CreateError<B::Error>>
where
    B: Collaborators,
{
    let ids: Vec<String> = pending
        .iter()
        .flat_map(|user| user.teams.iter().map(|team| team.team_id.clone()))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    let rows = backend
        .teams(&ids)
        .await
        .map_err(CreateError::Collaborator)?;
    Ok(rows
        .into_iter()
        .map(|row| (row.fields.base.team_id.clone(), row))
        .collect())
}

async fn conflicts<B>(
    backend: &B,
    pending: &[PendingUser],
) -> Result<(BTreeSet<String>, BTreeSet<String>), CreateError<B::Error>>
where
    B: Collaborators,
{
    if pending.is_empty() {
        return Ok((BTreeSet::new(), BTreeSet::new()));
    }
    let mut ids: Vec<String> = pending.iter().map(|user| user.user_id.clone()).collect();
    ids.sort();
    let emails: Vec<String> = pending
        .iter()
        .filter_map(|user| user.request.request.user_email.as_ref())
        .filter(|email| !email.is_empty())
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let id_rows = backend
        .users_by_ids(&ids)
        .await
        .map_err(CreateError::Collaborator)?;
    let email_rows = if emails.is_empty() {
        Vec::new()
    } else {
        backend
            .users_by_emails(&emails)
            .await
            .map_err(CreateError::Collaborator)?
    };
    Ok((
        id_rows.into_iter().map(|row| row.user_id).collect(),
        email_rows
            .iter()
            .filter_map(|row| normalized_email(row.user_email.as_deref()))
            .collect(),
    ))
}

fn db_failure(
    user: &PendingUser,
    ids: &BTreeSet<String>,
    emails: &BTreeSet<String>,
) -> Option<String> {
    if ids.contains(&user.user_id) {
        return Some(format!("User id={} already exists", user.user_id));
    }
    if normalized_email(user.request.request.user_email.as_deref())
        .is_some_and(|email| emails.contains(&email))
    {
        return Some(format!(
            "User email={} already exists",
            user.request
                .request
                .user_email
                .as_deref()
                .unwrap_or_default()
        ));
    }
    None
}

fn team_errors(
    user: &PendingUser,
    teams: &BTreeMap<String, LiteLLMTeamTable>,
    denied: &BTreeMap<String, String>,
) -> Option<String> {
    let errors: Vec<String> = user
        .teams
        .iter()
        .filter_map(|team| {
            if teams.contains_key(&team.team_id) {
                denied.get(&team.team_id).cloned()
            } else {
                Some(format!("Team id={} does not exist", team.team_id))
            }
        })
        .collect();
    if errors.is_empty() {
        None
    } else {
        Some(errors.join("; "))
    }
}
