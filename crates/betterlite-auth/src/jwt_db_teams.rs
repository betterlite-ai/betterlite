pub mod admin;
pub mod db_fallback;
pub mod error;
pub mod membership;
pub mod route;
pub mod settings;
pub mod single;

mod tests;

use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::LiteLLMTeamTable;

// What a fallback resolved: the id it matched, the row it loaded and, with a user id, the member row.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResolvedTeam {
    pub team_id: Option<String>,
    pub team: Option<LiteLLMTeamTable>,
    pub membership: Option<LiteLLMTeamMembership>,
}
