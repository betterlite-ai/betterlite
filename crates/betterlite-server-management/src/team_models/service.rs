use betterlite_db::team_repository::decoder::{TeamRecord, TeamRecordError, decode_team_record};
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_base::team_access::access::{TEAM_OR_ORG_ADMIN, TeamAccess};
use betterlite_server_base::team_access::caller::TeamCaller;
use chrono::{DateTime, Utc};

use crate::team_fields::rows::{TeamObjectCache, refresh_cached_team};
use crate::team_models::error::TeamModelsError;
use crate::team_models::request::TeamModelsRequest;
use crate::team_models::store::TeamModelStore;

// POST /team/model/add: database, target, access, then the append
pub async fn team_model_add<S>(
    store: Option<&S>,
    access: Option<&TeamAccess>,
    cache: &dyn TeamObjectCache,
    caller: &TeamCaller,
    request: &TeamModelsRequest,
) -> Result<LiteLLMTeamTable, TeamModelsError>
where
    S: TeamModelStore + ?Sized,
{
    let Some(database) = store else {
        return Err(TeamModelsError::NoDatabase);
    };
    let team = load_team(database, &request.team_id).await?;
    authorize(access, caller, &team).await?;
    append_team_models(
        database,
        cache,
        &request.team_id,
        &request.models,
        Utc::now(),
    )
    .await
}

// The service BYOK writers call once the caller is already allowed to write the team.
pub async fn append_team_models<S>(
    store: &S,
    cache: &dyn TeamObjectCache,
    team_id: &str,
    models: &[String],
    now: DateTime<Utc>,
) -> Result<LiteLLMTeamTable, TeamModelsError>
where
    S: TeamModelStore + ?Sized,
{
    store.append_models(team_id, models).await?;
    let row = reread_written(store.write(team_id, None, now).await?, team_id)?;
    let team = decode_team_record(Some(&row))?.ok_or(TeamRecordError::NotAnObject)?;
    refresh_cached_team(&row, cache).await?;
    Ok(team)
}

// POST /team/model/delete: the read/filter/write snapshot, never the append SQL's atomic merge
pub async fn team_model_delete<S>(
    store: Option<&S>,
    access: Option<&TeamAccess>,
    cache: &dyn TeamObjectCache,
    caller: &TeamCaller,
    request: &TeamModelsRequest,
) -> Result<LiteLLMTeamTable, TeamModelsError>
where
    S: TeamModelStore + ?Sized,
{
    let Some(database) = store else {
        return Err(TeamModelsError::NoDatabase);
    };
    let team = load_team(database, &request.team_id).await?;
    authorize(access, caller, &team).await?;
    let mut remaining = Vec::new();
    for model in team.fields.base.models {
        if !request.models.contains(&model) {
            remaining.push(model);
        }
    }
    let row = reread_written(
        database
            .write(&request.team_id, Some(remaining.as_slice()), Utc::now())
            .await?,
        &request.team_id,
    )?;
    let written = decode_team_record(Some(&row))?.ok_or(TeamRecordError::NotAnObject)?;
    refresh_cached_team(&row, cache).await?;
    Ok(written)
}

async fn load_team<S>(store: &S, team_id: &str) -> Result<LiteLLMTeamTable, TeamModelsError>
where
    S: TeamModelStore + ?Sized,
{
    let row = store
        .find_team(team_id)
        .await?
        .ok_or_else(|| TeamModelsError::TeamNotFound {
            team_id: team_id.to_owned(),
        })?;
    decode_team_record(Some(&row))?
        .ok_or_else(|| TeamModelsError::Record(TeamRecordError::NotAnObject))
}

async fn authorize(
    access: Option<&TeamAccess>,
    caller: &TeamCaller,
    team: &LiteLLMTeamTable,
) -> Result<(), TeamModelsError> {
    let Some(found) = access else {
        return Err(TeamModelsError::AccessLookup);
    };
    if found
        .allows(caller, &team.fields.base, &TEAM_OR_ORG_ADMIN)
        .await?
    {
        return Ok(());
    }
    Err(TeamModelsError::Forbidden)
}

fn reread_written(row: Option<TeamRecord>, team_id: &str) -> Result<TeamRecord, TeamModelsError> {
    row.ok_or_else(|| TeamModelsError::TeamNotFound {
        team_id: team_id.to_owned(),
    })
}
