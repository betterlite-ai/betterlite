use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_server_management::access_group_read::protocols::postgres::PgAccessGroupTables;
use betterlite_server_management::access_group_read::protocols::records::AccessGroupRecord;
use betterlite_server_management::access_group_read::protocols::tables::AccessGroupTable as _;
use betterlite_server_management::model_listing::access::{
    AccessLookups, NotAMember, TeamListing, TeamMissing,
};
use betterlite_server_management::team_fields::tables::team_table;
use serde::Deserialize;

use super::{Arc, DecisionError, DependencyError, ServerState, state::RouteState};
use crate::agent_rows::listing::get_all_agents_from_db;
use crate::model_team_scope::postgres::PostgresScopeReads;
use crate::model_team_scope::reads::TeamScopeReads as _;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_inference::router_preview_validation::error::PreviewError;
use betterlite_server_management::{
    member_router_writes::caller::MemberRouterCaller, model_listing::ModelListingError,
    team_info::access::validate_membership, team_logging_controls::access::team_access,
};

// The team, membership, access group and agent ceiling reads get_available_models_for_user makes.
pub(crate) struct RouteAccess<'state> {
    pub(crate) state: &'state RouteState,
}

impl RouteAccess<'_> {
    // _get_models_from_access_groups: every listed group's models, an unreadable group skipped.
    pub(super) async fn models_for_groups<Include>(
        &self,
        group_ids: &[String],
        include: Include,
    ) -> Vec<String>
    where
        Include: Fn(&AccessGroupRecord) -> bool,
    {
        let Some(stores) = self.state.stores.as_ref() else {
            return Vec::new();
        };
        let mut models = Vec::new();
        for group_id in group_ids {
            let Some(record) = read_group(stores, group_id).await else {
                continue;
            };
            if include(&record) {
                models.extend(record.access_model_names.unwrap_or_default());
            }
        }
        models
    }
}

// A probe can change the target between two grants, so each lookup owns just one checkout.
async fn read_group(stores: &RoutedStores, group_id: &str) -> Option<AccessGroupRecord> {
    let session = stores.read_target().session().await.ok()?;
    let tables = PgAccessGroupTables { client: &session };
    tables.find_by_id(group_id).await.ok().flatten()
}

#[async_trait]
impl AccessLookups for RouteAccess<'_> {
    async fn team(&self, team_id: &str) -> Result<Option<TeamListing>, TeamMissing> {
        let Some(client) = self.state.stores.as_ref().map(RoutedStores::client) else {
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
            client: self.state.stores.as_ref().map(RoutedStores::client),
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
        self.models_for_groups(&listed.access_group_ids, |_| true)
            .await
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
        self.models_for_groups(&group_ids, |record| {
            group_grants_key(record, key_team, token)
        })
        .await
    }

    // resolve_agent_access_group_ceiling: None when the agent has no groups, else their union.
    async fn agent_ceiling(&self, agent_id: &str) -> Option<BTreeSet<String>> {
        let stores = self.state.stores.as_ref()?;
        let agents = get_all_agents_from_db(stores.read_target()).await.ok()?;
        let agent = agents
            .into_iter()
            .find(|agent| agent.agent_id == agent_id)?;
        let group_ids = agent.access_group_ids?;
        if group_ids.is_empty() {
            return None;
        }
        Some(
            self.models_for_groups(&group_ids, |_| true)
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

// A requested team's grants replace the personal model list after the same check as team info.
pub(super) async fn preview_key(
    server: &Arc<ServerState>,
    state: &RouteState,
    key: &UserAPIKeyAuth,
    requested: Option<&str>,
) -> Result<Option<UserAPIKeyAuth>, DecisionError> {
    let (Some(stores), Some(id)) = (&state.stores, requested) else {
        return Ok(None);
    };
    let missing = || {
        let row = TeamMissing {
            team_id: id.to_owned(),
        };
        Box::new(DependencyError::from(ModelListingError::from(row)))
    };
    let table = team_table(Some(stores.client())).map_err(|_error| missing())?;
    let row = table.find_by_id(id).await.map_err(|_error| missing())?;
    let team = row.ok_or_else(missing)?;
    let access = team_access(server.auth_key_validation.user_lookup(server, None));
    let caller = TeamCaller::try_from(key).map_err(|_error| PreviewError::NoAccess)?;
    validate_membership(&caller, &team, &access).await?;
    let mut grants = MemberRouterCaller::read(key).map_err(PreviewError::Member)?;
    grants.fields.remove("models");
    let scoped = grants
        .scoped(&team, &BTreeMap::new())
        .map_err(PreviewError::Member)?;
    Ok(Some(scoped))
}
