use std::{collections::BTreeSet, sync::Arc};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_db::{database_replica::stores::RoutedStores, team_rows::team::LiteLLMTeamTable};
use betterlite_server_management::access_group_read::protocols::postgres::PgAccessGroupTables;
use betterlite_server_management::access_group_read::protocols::records::AccessGroupRecord;
use betterlite_server_management::access_group_read::protocols::tables::AccessGroupTable as _;
use betterlite_server_management::model_listing::access::{
    AccessLookups, NotAMember, TeamListing, TeamMissing,
};
use betterlite_server_management::team_fields::tables::{team_table, user_table};
use serde::Deserialize;

use super::state::RouteState;
use crate::agent_rows::listing::get_all_agents_from_db;
use betterlite_server_base::team_access::{
    access::{OrgRoles, TeamAccess},
    caller::TeamCaller,
    error::TeamAccessError,
};
use betterlite_server_management::{
    team_info::access::validate_membership, user_fields::projections::holds_org_admin,
};

struct ListingRoles(RoutedStores);

#[async_trait]
impl OrgRoles for ListingRoles {
    async fn is_org_admin(&self, user: &str, organization: &str) -> Result<bool, TeamAccessError> {
        let store = self.0.read_target();
        let session = store.session().await.map_err(|_| TeamAccessError::Denied)?;
        let row = user_table(Some(&session))
            .find_by_id(user)
            .await
            .map_err(|_error| TeamAccessError::Denied)?;
        Ok(holds_org_admin(row.as_ref(), organization))
    }
}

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
        let Some(stores) = &self.state.stores else {
            return Ok(None);
        };
        let team = team_row(stores, team_id).await?;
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
        let denied = || NotAMember {
            team_id: team.team_id.clone(),
        };
        let stores = self.state.stores.as_ref().ok_or_else(denied)?;
        let row = team_row(stores, &team.team_id)
            .await
            .map_err(|_| denied())?;
        let caller = TeamCaller::try_from(key).map_err(|_error| denied())?;
        let access = TeamAccess {
            org_roles: Arc::new(ListingRoles(stores.clone())),
        };
        validate_membership(&caller, &row, &access)
            .await
            .map_err(|_error| denied())
    }

    async fn team_access_group_models(&self, team: Option<&TeamListing>) -> Vec<String> {
        let Some(listed) = team else {
            return Vec::new();
        };
        self.models_for_groups(&listed.access_group_ids, |_| true)
            .await
    }

    async fn key_access_group_models(
        &self,
        key: &UserAPIKeyAuth,
        team: Option<&TeamListing>,
    ) -> Vec<String> {
        let Ok(fields) = transcode::<_, CallerFields>(key) else {
            return Vec::new();
        };
        let Some(ids) = fields.access_group_ids else {
            return Vec::new();
        };
        let owner = fields.team_id.as_ref().or_else(|| team.map(|t| &t.team_id));
        self.models_for_groups(&ids, |group| {
            let teams = group.assigned_team_ids.as_deref().unwrap_or_default();
            let keys = group.assigned_key_ids.as_deref().unwrap_or_default();
            owner.is_some_and(|id| teams.contains(id))
                || fields.token.as_ref().is_some_and(|id| keys.contains(id))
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

async fn team_row(stores: &RoutedStores, id: &str) -> Result<LiteLLMTeamTable, TeamMissing> {
    let missing = || TeamMissing {
        team_id: id.to_owned(),
    };
    let table = team_table(Some(stores.client())).map_err(|_| missing())?;
    table
        .find_by_id(id)
        .await
        .map_err(|_| missing())?
        .ok_or_else(missing)
}

#[derive(Deserialize)]
struct CallerFields {
    token: Option<String>,
    team_id: Option<String>,
    access_group_ids: Option<Vec<String>>,
}
