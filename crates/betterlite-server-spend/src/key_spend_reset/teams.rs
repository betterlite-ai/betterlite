use async_trait::async_trait;
use betterlite_auth::auth_team_lookup::lookup::{TeamLookup, TeamRequest, TeamSource};
use betterlite_auth::auth_team_lookup::team::get_team_object;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;

use crate::key_spend_reset::error::KeySpendResetError;
use crate::key_spend_reset::ports::ResetTeams;

// get_team_object(check_db_only=True) over B734's cache: the authorization gate's one lookup.
pub struct TeamLookupTeams<'lookup> {
    pub lookup: &'lookup TeamLookup,
}

#[async_trait]
impl ResetTeams for TeamLookupTeams<'_> {
    async fn team(&self, team_id: &str) -> Result<LiteLLMTeamTableCachedObj, KeySpendResetError> {
        get_team_object(
            self.lookup,
            TeamRequest {
                team_id,
                source: TeamSource::Writer,
                team_id_upsert: false,
            },
        )
        .await
        .map_err(KeySpendResetError::Team)
    }
}
