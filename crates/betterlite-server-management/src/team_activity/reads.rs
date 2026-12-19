use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::team_rows::team::LiteLLMTeamTable;

use crate::team_activity::error::TeamActivityError;
use crate::team_fields::tables::{raw_team_table, team_table};
use crate::team_list_query::read::find_teams as find_team_rows;

// _team_db.find_many(where={"team_id": {"in": list(team_ids_list)}}); narrower than the stored row, so its null array columns never fail the decoder
const TEAMS_IN_SQL: &str = "SELECT row_to_json(team)::TEXT FROM (SELECT team_id, team_alias, members_with_roles, team_member_permissions FROM \"LiteLLM_TeamTable\" WHERE team_id = ANY($1::text[])) team";
// _team_db.find_many() when the requested team list is falsey
const ALL_TEAMS_SQL: &str = "SELECT row_to_json(team)::TEXT FROM (SELECT team_id, team_alias, members_with_roles, team_member_permissions FROM \"LiteLLM_TeamTable\") team";
// _tokens_db.find_many(where={"user_id": user_api_key_dict.user_id})
const USER_TOKENS_SQL: &str =
    "SELECT \"token\" FROM \"LiteLLM_VerificationToken\" WHERE \"user_id\" IS NOT DISTINCT FROM $1";

// the team rows the alias metadata and the per-team permission check read
pub async fn find_teams(
    client: Option<PrismaClient<'_>>,
    team_ids: Option<&[String]>,
) -> Result<Vec<LiteLLMTeamTable>, TeamActivityError> {
    let rows = match team_ids.filter(|ids| !ids.is_empty()) {
        Some(ids) => {
            let values = ids.to_vec();
            find_team_rows(client, TEAMS_IN_SQL, &[&values]).await
        }
        None => find_team_rows(client, ALL_TEAMS_SQL, &[]).await,
    };
    rows.map_err(|error| TeamActivityError::internal(&error))
}

// the caller's own keys, keeping only the tokens the stored row actually carries
pub async fn user_tokens(
    client: Option<PrismaClient<'_>>,
    user_id: Option<&str>,
) -> Result<Vec<String>, TeamActivityError> {
    let repository = team_table(client).map_err(|error| TeamActivityError::internal(&error))?;
    let store = raw_team_table(&repository).store;
    let session = store
        .session()
        .await
        .map_err(|error| TeamActivityError::internal(&error))?;
    let rows = session
        .query(USER_TOKENS_SQL, &[&user_id])
        .await
        .map_err(|error| TeamActivityError::internal(&error))?;
    let mut tokens = Vec::with_capacity(rows.len());
    for row in &rows {
        let token: Option<String> = row
            .try_get(0)
            .map_err(|error| TeamActivityError::internal(&error))?;
        if let Some(stored) = token.filter(|value| !value.is_empty()) {
            tokens.push(stored);
        }
    }
    Ok(tokens)
}
