use std::panic::Location;

use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_repository::repository::{TeamDatabase, TeamRepository};
use betterlite_db::team_rows::team::LiteLLMTeamTable;

use super::error::{ScimLegacyMembersError, ScimUserDeleteError};

// Prisma's @updatedAt moves updated_at in UTC alongside the members write, and the explicit cast keeps the array text typed
const WRITE_LEGACY_MEMBERS_SQL: &str = r#"UPDATE "LiteLLM_TeamTable" SET "members" = $2::TEXT[], "updated_at" = (NOW() AT TIME ZONE 'UTC') WHERE "team_id" = $1"#;

// existing_user.teams: every named team is read before the first write, and an id with no row is skipped
pub(super) async fn load_teams(
    stores: &RoutedStores,
    team_ids: &[String],
) -> Result<Vec<LiteLLMTeamTable>, ScimUserDeleteError> {
    let teams = TeamRepository {
        database: TeamDatabase {
            db: stores.read_target(),
            writer_db: &stores.writer,
        },
        use_writer: false,
    };
    let mut found = Vec::with_capacity(team_ids.len());
    for team_id in team_ids {
        let found_team =
            teams
                .find_by_id(team_id)
                .await
                .map_err(|source| ScimUserDeleteError::TeamRead {
                    team_id: team_id.clone(),
                    source: Box::new(source),
                    location: Location::caller(),
                })?;
        if let Some(team) = found_team {
            found.push(team);
        }
    }
    Ok(found)
}

// team.members: the legacy TEXT[] column loses the user, and a team without it is not written at all
pub(super) async fn clear_legacy_member(
    store: &PostgresStore,
    team: &LiteLLMTeamTable,
    user_id: &str,
) -> Result<(), ScimUserDeleteError> {
    if !team
        .fields
        .base
        .members
        .iter()
        .any(|member| member.as_str() == user_id)
    {
        return Ok(());
    }
    let kept: Vec<String> = team
        .fields
        .base
        .members
        .iter()
        .filter(|member| member.as_str() != user_id)
        .cloned()
        .collect();
    let team_id = team.fields.base.team_id.as_str();
    let client = store
        .session()
        .await
        .map_err(|source| ScimUserDeleteError::LegacyMembers {
            team_id: team_id.to_owned(),
            source: Box::new(ScimLegacyMembersError::Session(source)),
            location: Location::caller(),
        })?;
    client
        .execute(WRITE_LEGACY_MEMBERS_SQL, &[&team_id, &kept])
        .await
        .map_err(|source| ScimUserDeleteError::LegacyMembers {
            team_id: team_id.to_owned(),
            source: Box::new(ScimLegacyMembersError::Statement(source)),
            location: Location::caller(),
        })?;
    Ok(())
}
