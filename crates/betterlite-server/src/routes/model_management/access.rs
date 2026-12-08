use std::collections::BTreeSet;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_server_management::access_group_read::protocols::postgres::PgAccessGroupTables;
use betterlite_server_management::access_group_read::protocols::records::AccessGroupRecord;
use betterlite_server_management::access_group_read::protocols::tables::AccessGroupTable as _;
use betterlite_server_management::model_listing::access::{
    AccessLookups, NotAMember, TeamListing, TeamMissing,
};
use betterlite_server_management::team_fields::tables::team_table;
use serde::Deserialize;

use super::state::RouteState;
use crate::agent_rows::listing::get_all_agents_from_db;
use crate::model_team_scope::postgres::PostgresScopeReads;
use crate::model_team_scope::reads::TeamScopeReads as _;

// The team, membership, access group and agent ceiling reads get_available_models_for_user makes.
pub(crate) struct RouteAccess<'state> {
    pub(crate) state: &'state RouteState,
}

impl RouteAccess<'_> {
    fn client(&self) -> Option<PrismaClient<'_>> {
        let store = self.state.store.as_deref()?;
        Some(PrismaClient {
            writer: store,
            reader: store,
            availability: &self.state.availability,
        })
    }

    // _get_models_from_access_groups: every listed group's models, an unreadable group skipped.
    async fn models_for_groups(&self, group_ids: &[String]) -> Vec<String> {
        let Some(store) = self.state.store.as_deref() else {
            return Vec::new();
        };
        let Ok(session) = store.session().await else {
            return Vec::new();
        };
        let tables = PgAccessGroupTables { client: &session };
        let mut models = Vec::new();
        for group_id in group_ids {
            let Ok(Some(record)) = tables.find_by_id(group_id).await else {
                continue;
            };
            models.extend(record.access_model_names.unwrap_or_default());
        }
        models
    }
}

#[async_trait]
impl AccessLookups for RouteAccess<'_> {
    async fn team(&self, team_id: &str) -> Result<Option<TeamListing>, TeamMissing> {
        let Some(client) = self.client() else {
            return Ok(None);
        };
        let table = team_table(Some(client)).map_err(|_error| TeamMissing {
            team_id: team_id.to_owned(),
        })?;
        let row = table
            .find_by_id(team_id)
            .await
            .map_err(|_error| TeamMissing {
                team_id: team_id.to_owned(),
            })?;
        let Some(team) = row else {
            return Err(TeamMissing {
                team_id: team_id.to_owned(),
            });
        };
        Ok(Some(TeamListing {
            team_id: team.fields.base.team_id,
            models: team.fields.base.models,
            access_group_ids: team.fields.base.access_group_ids.unwrap_or_default(),
        }))
    }

    async fn validate_membership(
        &self,
        key: &UserAPIKeyAuth,
        team: &TeamListing,
    ) -> Result<(), NotAMember> {
        let Some(fields) = CallerFields::try_from(key).ok() else {
            return Err(NotAMember {
                team_id: team.team_id.clone(),
            });
        };
        let Some(user_id) = fields.user_id else {
            return Err(NotAMember {
                team_id: team.team_id.clone(),
            });
        };
        let reads = PostgresScopeReads {
            client: self.client(),
        };
        let teams = reads
            .user_teams(&user_id)
            .await
            .map_err(|_error| NotAMember {
                team_id: team.team_id.clone(),
            })?;
        let member = teams.is_some_and(|found| found.iter().any(|id| id.as_str() == team.team_id));
        if member {
            Ok(())
        } else {
            Err(NotAMember {
                team_id: team.team_id.clone(),
            })
        }
    }

    async fn team_access_group_models(&self, team: Option<&TeamListing>) -> Vec<String> {
        let Some(listed) = team else {
            return Vec::new();
        };
        self.models_for_groups(&listed.access_group_ids).await
    }

    // get_authorized_resources_from_key_access_groups: a group counts only for its owning team or this key.
    async fn key_access_group_models(
        &self,
        key: &UserAPIKeyAuth,
        team: Option<&TeamListing>,
    ) -> Vec<String> {
        let Some(fields) = CallerFields::try_from(key).ok() else {
            return Vec::new();
        };
        let Some(group_ids) = fields.access_group_ids else {
            return Vec::new();
        };
        let key_team = fields
            .team_id
            .as_deref()
            .or_else(|| team.map(|listed| listed.team_id.as_str()));
        let token = fields.token.as_deref();
        let Some(store) = self.state.store.as_deref() else {
            return Vec::new();
        };
        let Ok(session) = store.session().await else {
            return Vec::new();
        };
        let tables = PgAccessGroupTables { client: &session };
        let mut models = Vec::new();
        for group_id in &group_ids {
            let Ok(Some(record)) = tables.find_by_id(group_id).await else {
                continue;
            };
            if group_grants_key(&record, key_team, token) {
                models.extend(record.access_model_names.unwrap_or_default());
            }
        }
        models
    }

    // resolve_agent_access_group_ceiling: None when the agent has no groups, else their union.
    async fn agent_ceiling(&self, agent_id: &str) -> Option<BTreeSet<String>> {
        let store = self.state.store.as_ref()?;
        let agents = get_all_agents_from_db(store).await.ok()?;
        let agent = agents
            .into_iter()
            .find(|agent| agent.agent_id == agent_id)?;
        let group_ids = agent.access_group_ids?;
        if group_ids.is_empty() {
            return None;
        }
        Some(
            self.models_for_groups(&group_ids)
                .await
                .into_iter()
                .collect(),
        )
    }
}

// get_authorized_resources_from_key_access_groups: the group is assigned to the key's team or to the key itself.
fn group_grants_key(
    record: &AccessGroupRecord,
    key_team: Option<&str>,
    token: Option<&str>,
) -> bool {
    let team_authorized = key_team.is_some_and(|wanted| {
        record
            .assigned_team_ids
            .as_deref()
            .is_some_and(|ids| ids.iter().any(|assigned| assigned.as_str() == wanted))
    });
    let key_authorized = token.is_some_and(|wanted| {
        record
            .assigned_key_ids
            .as_deref()
            .is_some_and(|ids| ids.iter().any(|assigned| assigned.as_str() == wanted))
    });
    team_authorized || key_authorized
}

// The UserAPIKeyAuth fields the listing reads, taken from the key's serde form.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CallerFields {
    user_id: Option<String>,
    token: Option<String>,
    team_id: Option<String>,
    access_group_ids: Option<Vec<String>>,
}

impl TryFrom<&UserAPIKeyAuth> for CallerFields {
    type Error = serde_json::Error;

    fn try_from(key: &UserAPIKeyAuth) -> Result<Self, Self::Error> {
        let value = serde_json::to_value(key)?;
        serde_json::from_value(value)
    }
}
