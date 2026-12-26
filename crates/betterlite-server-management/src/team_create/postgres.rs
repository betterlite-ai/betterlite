use std::collections::BTreeMap;
use std::convert::Infallible;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::auth_user_lookup::DefaultUserParams;
use betterlite_config::sections::member_row_write::Settings;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::team_rows::member::Member;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use tokio_postgres::types::ToSql;

use crate::access_group_sync::cache::invalidate_access_group_caches;
use crate::access_group_sync::team::reconcile_team_access_groups;
use crate::member_request_contracts::members::{OneOrMany, TeamMemberAddRequest};
use crate::member_row_write::ports::MemberBudgetSelection;
use crate::object_permissions::update::set_object_permission;
use crate::resource_delegation::admin_grant::guard_all_proxy_team_grant;
use crate::team_member_add_service::{TeamMemberAddDeps, add_team_members_to_team};
use crate::team_parent_limits::organization::check_org_team_limits;
use crate::team_parent_limits::request::TeamLimitRequest;

use super::error::TeamCreateError;
use super::ports::{InsertedTeam, TeamCreateBackend};
use super::postgres_sql::{
    ALIAS_INSERT_SQL, ORGANIZATION_SQL, TEAM_EXISTS_SQL, WriteParameter, insert_statement,
    mcp_servers_of, read_back, string_field,
};

// the raw existence and insert statements run on the writer; the Prisma client reads prisma_client.db
pub struct PostgresTeamCreate<'connect> {
    pub store: &'connect PostgresStore,
    pub reader: &'connect PostgresStore,
    pub cache: Option<&'connect AuthInvalidation>,
    pub member_settings: &'connect Settings,
    pub member_params: Option<&'connect DefaultUserParams>,
    pub member_budget: &'connect dyn MemberBudgetSelection,
    pub availability: &'connect Availability,
    pub timeout: Duration,
}

// the team row lookup new_team and the SSO group sync both run before they create a team
pub async fn team_exists(store: &PostgresStore, team_id: &str) -> Result<bool, TeamCreateError> {
    let client = store.session().await?;
    let row = client
        .query_opt(TEAM_EXISTS_SQL, &[&team_id])
        .await
        .map_err(backend::<Infallible>)?;
    Ok(row.is_some())
}

impl PostgresTeamCreate<'_> {
    const fn client(&self) -> PrismaClient<'_> {
        PrismaClient {
            writer: self.store,
            reader: self.reader,
            availability: self.availability,
        }
    }
}

#[async_trait]
impl TeamCreateBackend for PostgresTeamCreate<'_> {
    fn has_database(&self) -> bool {
        true
    }

    async fn team_exists(&self, team_id: &str) -> Result<bool, TeamCreateError> {
        team_exists(self.store, team_id).await
    }

    async fn organization(
        &self,
        organization_id: &str,
    ) -> Result<Option<OrganizationTable>, TeamCreateError> {
        let client = self.store.session().await?;
        let rows = client
            .query(ORGANIZATION_SQL, &[&organization_id])
            .await
            .map_err(backend::<Infallible>)?;
        let Some(row) = rows.first() else {
            return Ok(None);
        };
        let stored: String = row.try_get(0).map_err(backend::<Infallible>)?;
        serde_json::from_str(&stored)
            .map(Some)
            .map_err(TeamCreateError::Encode)
    }

    async fn check_org_limits(
        &self,
        organization: &OrganizationTable,
        request: &TeamLimitRequest<'_>,
    ) -> Result<(), TeamCreateError> {
        check_org_team_limits(organization, request, Some(self.client()))
            .await
            .map_err(TeamCreateError::from)
    }

    async fn create_model_alias(
        &self,
        aliases: &BTreeMap<String, JsonData>,
        actor: &str,
    ) -> Result<i64, TeamCreateError> {
        let serialized = serde_json::to_string(aliases).map_err(TeamCreateError::Encode)?;
        let client = self.store.session().await?;
        let row = client
            .query_one(ALIAS_INSERT_SQL, &[&serialized, &actor, &actor])
            .await
            .map_err(backend::<Infallible>)?;
        let id: i32 = row.try_get(0).map_err(backend::<Infallible>)?;
        Ok(i64::from(id))
    }

    async fn set_object_permission(
        &self,
        fields: &mut BTreeMap<String, JsonData>,
        is_proxy_admin: bool,
    ) -> Result<(), TeamCreateError> {
        let requested = mcp_servers_of(fields.get("object_permission"));
        guard_all_proxy_team_grant(
            requested.as_deref(),
            None,
            is_proxy_admin,
            Some(self.client()),
        )
        .await
        .map_err(TeamCreateError::from)?;
        set_object_permission(fields, Some(self.client()), &[])
            .await
            .map_err(TeamCreateError::from)
    }

    async fn insert_team(
        &self,
        fields: BTreeMap<String, JsonData>,
    ) -> Result<InsertedTeam, TeamCreateError> {
        let mut client = self.store.session().await?;
        let transaction = client.transaction().await.map_err(backend::<Infallible>)?;
        let (statement, parameters) = insert_statement(&fields)?;
        let bound: Vec<&(dyn ToSql + Sync)> =
            parameters.iter().map(WriteParameter::as_sql).collect();
        transaction
            .execute(&statement, &bound)
            .await
            .map_err(backend::<Infallible>)?;
        let team_id = string_field(&fields, "team_id")?;
        let affected_access_groups = reconcile_team_access_groups(&transaction, &team_id)
            .await
            .map_err(TeamCreateError::AccessGroups)?;
        let team = read_back(&transaction, &team_id).await?;
        transaction.commit().await.map_err(backend::<Infallible>)?;
        Ok(InsertedTeam {
            team,
            affected_access_groups,
        })
    }

    async fn invalidate_access_groups(&self, groups: &[String]) -> Result<(), TeamCreateError> {
        let Some(cache) = self.cache else {
            return Ok(());
        };
        invalidate_access_group_caches(cache, groups)
            .await
            .map_err(TeamCreateError::Invalidation)
    }

    async fn add_members(
        &self,
        team: &mut LiteLLMTeamTable,
        roster: &[Member],
        caller: &UserAPIKeyAuth,
        proxy_admin_name: &str,
    ) -> Result<(), TeamCreateError> {
        let request = TeamMemberAddRequest {
            member: OneOrMany::Many(roster.to_vec()),
            team_id: team.fields.base.team_id.clone(),
            max_budget_in_team: None,
            budget_duration: None,
            allowed_models: None,
        };
        let deps = TeamMemberAddDeps {
            client: self.client(),
            settings: self.member_settings,
            params: self.member_params,
            budget: self.member_budget,
            timeout: self.timeout,
        };
        add_team_members_to_team(deps, &request, team, caller, Some(proxy_admin_name))
            .await
            .map(drop)
            .map_err(TeamCreateError::from)
    }
}
