use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use serde::Serialize;

// block_team and unblock_team return the Prisma record: the team row plus two relation fields FastAPI serializes as null
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TeamBlockResponse {
    #[serde(flatten)]
    pub team: LiteLLMTeamTable,
    pub litellm_organization_table: Option<JsonData>,
    pub projects: Option<JsonData>,
}

impl From<LiteLLMTeamTable> for TeamBlockResponse {
    fn from(team: LiteLLMTeamTable) -> Self {
        Self {
            team,
            litellm_organization_table: None,
            projects: None,
        }
    }
}
