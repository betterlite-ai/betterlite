use async_trait::async_trait;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::team_rows::team::LiteLLMTeamTable;

use crate::team_lists::DB_NOT_CONNECTED;
use crate::team_lists::legacy::{TeamListResponseObject, list_team};
use crate::team_lists::params::LegacyParams;
use crate::user_info::error::UserInfoError;
use crate::user_info::source::UserInfoStore;

// list_team's answer: a list of B813 team projections, or something that is not a list at all
pub enum TeamAnswer {
    List(Vec<TeamListResponseObject>),
    NotAList,
}

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct TeamServiceError {
    pub message: String,
}

#[async_trait]
pub trait UserInfoTeamList: Send + Sync {
    async fn list_team(&self, user_id: Option<&str>) -> Result<TeamAnswer, TeamServiceError>;
}

// the B813 legacy list_team service, reached without its HTTP handler and without a database of its own
pub struct LegacyTeamList<'list> {
    pub lookup: Option<&'list UserLookup>,
    pub caller: &'list UserAPIKeyAuth,
    pub client: Option<PrismaClient<'list>>,
}

#[async_trait]
impl UserInfoTeamList for LegacyTeamList<'_> {
    async fn list_team(&self, user_id: Option<&str>) -> Result<TeamAnswer, TeamServiceError> {
        let (Some(lookup), Some(client)) = (self.lookup, self.client) else {
            return Err(TeamServiceError {
                message: String::from(DB_NOT_CONNECTED),
            });
        };
        let params = LegacyParams {
            user_id: user_id.map(str::to_owned),
            organization_id: None,
        };
        let teams = list_team(lookup, self.caller, client, &params)
            .await
            .map_err(|error| TeamServiceError {
                message: error.to_string(),
            })?;
        Ok(TeamAnswer::List(teams))
    }
}

// A team appended from the user's own team field keeps the plain row shape LiteLLM appended.
pub enum TeamEntry {
    Listed(TeamListResponseObject),
    Row(LiteLLMTeamTable),
}

impl TeamEntry {
    #[must_use]
    pub fn team_id(&self) -> &str {
        match self {
            Self::Listed(entry) => &entry.team.fields.base.team_id,
            Self::Row(team) => &team.fields.base.team_id,
        }
    }

    #[must_use]
    pub fn team_alias(&self) -> &str {
        match self {
            Self::Listed(entry) => entry.team.fields.base.team_alias.as_deref().unwrap_or(""),
            Self::Row(team) => team.fields.base.team_alias.as_deref().unwrap_or(""),
        }
    }

    pub fn to_json(&self) -> Result<JsonValue, UserInfoError> {
        match self {
            Self::Listed(entry) => {
                serde_json::to_value(entry).map_err(|error| UserInfoError::Build(error.to_string()))
            }
            Self::Row(team) => {
                serde_json::to_value(team).map_err(|error| UserInfoError::Build(error.to_string()))
            }
        }
    }
}

pub struct MergedTeams {
    pub entries: Vec<TeamEntry>,
    // teams_1 alone feeds the key alias lookup, exactly as LiteLLM passes it
    pub first_list: Option<Vec<LiteLLMTeamTable>>,
}

// _get_user_info_teams: the listed teams first, then the target's own teams that are not in it yet
pub async fn merge_teams<Store, Service>(
    service: &Service,
    store: &Store,
    user_id: Option<&str>,
    target_team_ids: &[String],
    caller_id: Option<&str>,
) -> Result<MergedTeams, UserInfoError>
where
    Store: UserInfoStore,
    Service: UserInfoTeamList,
{
    let answer = service
        .list_team(user_id)
        .await
        .map_err(|error| UserInfoError::TeamService(error.message))?;
    let (mut entries, first_list) = match answer {
        TeamAnswer::List(list) => {
            let rows = list.iter().map(|entry| entry.team.clone()).collect();
            (
                list.into_iter().map(TeamEntry::Listed).collect(),
                Some(rows),
            )
        }
        TeamAnswer::NotAList => (Vec::new(), None),
    };
    let mut known: Vec<String> = entries
        .iter()
        .map(|entry| entry.team_id().to_owned())
        .collect();
    let appended = appended_rows(store, user_id, target_team_ids, caller_id).await?;
    for team in appended {
        if !known
            .iter()
            .any(|known_id| known_id == &team.fields.base.team_id)
        {
            known.push(team.fields.base.team_id.clone());
            entries.push(TeamEntry::Row(team));
        }
    }
    Ok(MergedTeams {
        entries,
        first_list,
    })
}

// target_team_ids truthy wins; otherwise a query for no user falls back to the caller's own teams
async fn appended_rows<Store>(
    store: &Store,
    user_id: Option<&str>,
    target_team_ids: &[String],
    caller_id: Option<&str>,
) -> Result<Vec<LiteLLMTeamTable>, UserInfoError>
where
    Store: UserInfoStore,
{
    if !target_team_ids.is_empty() {
        return Ok(store.teams(target_team_ids).await?);
    }
    let (Some(caller_id), None) = (caller_id, user_id) else {
        return Ok(Vec::new());
    };
    let Some(caller) = store.user(caller_id).await? else {
        return Ok(Vec::new());
    };
    if caller.teams.is_empty() {
        return Ok(Vec::new());
    }
    Ok(store.teams(&caller.teams).await?)
}

// Python's stable sort on team_alias or the empty string, which also settles appended rows.
pub fn sort_entries(entries: &mut [TeamEntry]) {
    entries.sort_by(|left, right| left.team_alias().cmp(right.team_alias()));
}
