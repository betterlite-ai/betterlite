use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::decisions::Json;
use deadpool_postgres::Client;
use tokio_postgres::types::ToSql;

use crate::key_query_plan::sql::SqlValue;
use crate::member_request_contracts::organization::OrganizationTableWithMembers;
use crate::organization_read::error::OrganizationReadError;
use crate::organization_read::projection::RawOrganization;
use crate::organization_read::query::{OrganizationQuery, organization_where};
use crate::organization_read::read::OrganizationReadStore;

// the membership ids the non-admin list branch intersects the filters with
const MEMBERSHIP_SQL: &str =
    r#"SELECT m."organization_id" FROM "LiteLLM_OrganizationMembership" m WHERE m."user_id" = $1"#;

// list_organization's include: the budget, the members without their user, and the teams
const LIST_SELECT: &str = r#"SELECT (to_jsonb(o.*) || jsonb_build_object(
    'litellm_budget_table', CASE WHEN b."budget_id" IS NULL THEN NULL ELSE to_jsonb(b.*) END,
    'members', COALESCE((SELECT jsonb_agg(to_jsonb(m.*) ORDER BY m."user_id") FROM "LiteLLM_OrganizationMembership" m WHERE m."organization_id" = o."organization_id"), '[]'::jsonb),
    'teams', COALESCE((SELECT jsonb_agg(to_jsonb(t.*) ORDER BY t."team_id") FROM "LiteLLM_TeamTable" t WHERE t."organization_id" = o."organization_id"), '[]'::jsonb)
))::text FROM "LiteLLM_OrganizationTable" o LEFT JOIN "LiteLLM_BudgetTable" b ON b."budget_id" = o."budget_id""#;

// info_organization's include: the budget, each member with its full user row, the teams and the object permission
const INFO_SELECT: &str = r#"SELECT (to_jsonb(o.*) || jsonb_build_object(
    'litellm_budget_table', CASE WHEN b."budget_id" IS NULL THEN NULL ELSE to_jsonb(b.*) END,
    'members', COALESCE((SELECT jsonb_agg((to_jsonb(m.*) || jsonb_build_object('user', CASE WHEN u."user_id" IS NULL THEN NULL ELSE to_jsonb(u.*) || jsonb_build_object('verified_subjects', NULL, 'litellm_organization_table', NULL, 'organization_memberships', NULL, 'invitations_created', NULL, 'invitations_updated', NULL, 'invitations_user', NULL, 'object_permission', NULL) END)) ORDER BY m."user_id") FROM "LiteLLM_OrganizationMembership" m LEFT JOIN "LiteLLM_UserTable" u ON u."user_id" = m."user_id" WHERE m."organization_id" = o."organization_id"), '[]'::jsonb),
    'teams', COALESCE((SELECT jsonb_agg(to_jsonb(t.*) ORDER BY t."team_id") FROM "LiteLLM_TeamTable" t WHERE t."organization_id" = o."organization_id"), '[]'::jsonb),
    'object_permission', CASE WHEN p."object_permission_id" IS NULL THEN NULL ELSE to_jsonb(p.*) END
))::text FROM "LiteLLM_OrganizationTable" o LEFT JOIN "LiteLLM_BudgetTable" b ON b."budget_id" = o."budget_id" LEFT JOIN "LiteLLM_ObjectPermissionTable" p ON p."object_permission_id" = o."object_permission_id""#;

// deprecated_info_organization's include is the budget only; the other relations dump as nulls
const POST_SELECT: &str = r#"SELECT (to_jsonb(o.*) || jsonb_build_object(
    'litellm_budget_table', CASE WHEN b."budget_id" IS NULL THEN NULL ELSE (to_jsonb(b.*) || jsonb_build_object('organization', NULL, 'projects', NULL, 'keys', NULL, 'end_users', NULL, 'tags', NULL, 'model_access_groups', NULL, 'team_membership', NULL, 'organization_membership', NULL)) END,
    'teams', NULL, 'users', NULL, 'keys', NULL, 'members', NULL, 'object_permission', NULL
))::text FROM "LiteLLM_OrganizationTable" o LEFT JOIN "LiteLLM_BudgetTable" b ON b."budget_id" = o."budget_id""#;

pub struct PostgresOrganizationStore {
    pub store: Arc<PostgresStore>,
}

impl PostgresOrganizationStore {
    async fn client(&self) -> Result<Client, OrganizationReadError> {
        self.store
            .session()
            .await
            .map_err(OrganizationReadError::Storage)
    }
}

#[async_trait]
impl OrganizationReadStore for PostgresOrganizationStore {
    async fn membership_organization_ids(
        &self,
        user_id: Option<&str>,
    ) -> Result<Vec<String>, OrganizationReadError> {
        let client = self.client().await?;
        let rows = client
            .query(MEMBERSHIP_SQL, &[&user_id])
            .await
            .map_err(|driver| OrganizationReadError::Storage(backend(driver)))?;
        let mut organization_ids = Vec::with_capacity(rows.len());
        for row in rows {
            let organization_id: String = row
                .try_get(0)
                .map_err(|driver| OrganizationReadError::Storage(backend(driver)))?;
            organization_ids.push(organization_id);
        }
        Ok(organization_ids)
    }

    async fn find_organizations(
        &self,
        query: &OrganizationQuery,
    ) -> Result<Vec<OrganizationTableWithMembers>, OrganizationReadError> {
        let where_sql = organization_where(query);
        let sql = format!("{LIST_SELECT}{}", where_sql.clause);
        let params: Vec<&(dyn ToSql + Sync)> =
            where_sql.params.iter().map(SqlValue::bind).collect();
        let client = self.client().await?;
        let rows = client
            .query(&sql, &params)
            .await
            .map_err(|driver| OrganizationReadError::Storage(backend(driver)))?;
        let mut organizations = Vec::with_capacity(rows.len());
        for row in rows {
            let text: String = row
                .try_get(0)
                .map_err(|driver| OrganizationReadError::Storage(backend(driver)))?;
            let value: Json = serde_json::from_str(&text).map_err(OrganizationReadError::Row)?;
            let organization = OrganizationTableWithMembers::from_value(&value)
                .map_err(OrganizationReadError::Contract)?;
            organizations.push(organization);
        }
        Ok(organizations)
    }

    async fn find_organization(
        &self,
        organization_id: &str,
    ) -> Result<Option<OrganizationTableWithMembers>, OrganizationReadError> {
        let sql = format!("{INFO_SELECT} WHERE o.\"organization_id\" = $1");
        let client = self.client().await?;
        let found = client
            .query_opt(&sql, &[&organization_id])
            .await
            .map_err(|driver| OrganizationReadError::Storage(backend(driver)))?;
        let Some(row) = found else {
            return Ok(None);
        };
        let text: String = row
            .try_get(0)
            .map_err(|driver| OrganizationReadError::Storage(backend(driver)))?;
        let value: Json = serde_json::from_str(&text).map_err(OrganizationReadError::Row)?;
        let organization = OrganizationTableWithMembers::from_value(&value)
            .map_err(OrganizationReadError::Contract)?;
        Ok(Some(organization))
    }

    async fn find_organizations_by_ids(
        &self,
        organization_ids: &[String],
    ) -> Result<Vec<RawOrganization>, OrganizationReadError> {
        let sql = format!("{POST_SELECT} WHERE o.\"organization_id\" = ANY($1::text[])");
        let client = self.client().await?;
        let rows = client
            .query(&sql, &[&organization_ids])
            .await
            .map_err(|driver| OrganizationReadError::Storage(backend(driver)))?;
        let mut organizations = Vec::with_capacity(rows.len());
        for row in rows {
            let text: String = row
                .try_get(0)
                .map_err(|driver| OrganizationReadError::Storage(backend(driver)))?;
            let raw: RawOrganization =
                serde_json::from_str(&text).map_err(OrganizationReadError::Row)?;
            organizations.push(raw);
        }
        Ok(organizations)
    }
}
