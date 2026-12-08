use std::collections::BTreeMap;
use std::convert::Infallible;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::{JsonData, OrganizationMembership};
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;
use tokio_postgres::Row;

use crate::member_row_write::ports::MemberTableWrites as _;
use crate::member_row_write::store::PostgresMemberTables;
use crate::organization_members::error::MemberStoreError;
use crate::organization_members::store::{DeletedMembership, OrganizationMemberStore};

const ORGANIZATION_SQL: &str =
    r#"SELECT 1 FROM "LiteLLM_OrganizationTable" WHERE "organization_id" = $1"#;
const USER_SQL: &str =
    r#"SELECT to_jsonb(u.*)::text FROM "LiteLLM_UserTable" u WHERE u."user_id" = $1"#;
const USER_ROLE_SQL: &str =
    r#"SELECT u."user_role" FROM "LiteLLM_UserTable" u WHERE u."user_id" = $1"#;
const MEMBERSHIP_SQL: &str = r#"SELECT to_jsonb(m.*)::text FROM "LiteLLM_OrganizationMembership" m WHERE m."user_id" = $1 AND m."organization_id" = $2"#;
// find_unique's include: the membership row plus the budget its budget_id names
const MEMBERSHIP_WITH_BUDGET_SQL: &str = r#"SELECT (to_jsonb(m.*) || jsonb_build_object('litellm_budget_table', CASE WHEN b."budget_id" IS NULL THEN NULL ELSE to_jsonb(b.*) END))::text FROM "LiteLLM_OrganizationMembership" m LEFT JOIN "LiteLLM_BudgetTable" b ON b."budget_id" = m."budget_id" WHERE m."user_id" = $1 AND m."organization_id" = $2"#;
const CREATE_MEMBERSHIP_SQL: &str = r#"INSERT INTO "LiteLLM_OrganizationMembership" AS m ("organization_id", "user_id", "user_role") VALUES ($1, $2, $3) RETURNING to_jsonb(m.*)::text"#;
// Prisma's @updatedAt refreshes updated_at on every update
const UPDATE_ROLE_SQL: &str = r#"UPDATE "LiteLLM_OrganizationMembership" AS m SET "user_role" = $3, "updated_at" = CURRENT_TIMESTAMP WHERE m."user_id" = $1 AND m."organization_id" = $2"#;
const UPDATE_BUDGET_SQL: &str = r#"UPDATE "LiteLLM_OrganizationMembership" AS m SET "budget_id" = $3, "updated_at" = CURRENT_TIMESTAMP WHERE m."user_id" = $1 AND m."organization_id" = $2"#;
const DELETE_SQL: &str = r#"DELETE FROM "LiteLLM_OrganizationMembership" AS m WHERE m."user_id" = $1 AND m."organization_id" = $2 RETURNING to_jsonb(m.*)::text"#;

pub struct PostgresMemberStore<'store> {
    store: &'store PostgresStore,
}

impl<'store> PostgresMemberStore<'store> {
    #[must_use]
    pub const fn new(store: &'store PostgresStore) -> Self {
        Self { store }
    }
}

fn membership_text(found: Option<Row>) -> Result<Option<OrganizationMembership>, MemberStoreError> {
    let Some(row) = found else {
        return Ok(None);
    };
    let text: String = row
        .try_get(0)
        .map_err(|driver| MemberStoreError::Query(backend::<Infallible>(driver)))?;
    serde_json::from_str(&text)
        .map(Some)
        .map_err(MemberStoreError::Row)
}

#[async_trait]
impl OrganizationMemberStore for PostgresMemberStore<'_> {
    async fn organization_exists(&self, organization_id: &str) -> Result<bool, MemberStoreError> {
        let client = self
            .store
            .session()
            .await
            .map_err(MemberStoreError::Query)?;
        let found = client
            .query_opt(ORGANIZATION_SQL, &[&organization_id])
            .await
            .map_err(|driver| MemberStoreError::Query(backend::<Infallible>(driver)))?;
        Ok(found.is_some())
    }

    async fn find_user_by_id(
        &self,
        user_id: &str,
    ) -> Result<Option<LiteLLMUserTable>, MemberStoreError> {
        let client = self
            .store
            .session()
            .await
            .map_err(MemberStoreError::Query)?;
        let found = client
            .query_opt(USER_SQL, &[&user_id])
            .await
            .map_err(|driver| MemberStoreError::Query(backend::<Infallible>(driver)))?;
        let Some(row) = found else {
            return Ok(None);
        };
        let text: String = row
            .try_get(0)
            .map_err(|driver| MemberStoreError::Query(backend::<Infallible>(driver)))?;
        serde_json::from_str(&text)
            .map(Some)
            .map_err(MemberStoreError::Row)
    }

    async fn find_users_by_email(
        &self,
        email: &str,
    ) -> Result<Vec<LiteLLMUserTable>, MemberStoreError> {
        PostgresMemberTables::new(self.store)
            .find_users_by_email(email)
            .await
            .map_err(MemberStoreError::User)
    }

    async fn insert_user(
        &self,
        fields: &BTreeMap<String, JsonData>,
    ) -> Result<Option<LiteLLMUserTable>, MemberStoreError> {
        PostgresMemberTables::new(self.store)
            .create_user(fields)
            .await
            .map_err(MemberStoreError::User)
    }

    async fn create_membership(
        &self,
        organization_id: &str,
        user_id: &str,
        role: &str,
    ) -> Result<OrganizationMembership, MemberStoreError> {
        let client = self
            .store
            .session()
            .await
            .map_err(MemberStoreError::Query)?;
        let found = client
            .query_opt(CREATE_MEMBERSHIP_SQL, &[&organization_id, &user_id, &role])
            .await
            .map_err(|driver| match backend::<Infallible>(driver) {
                DbError::UniqueViolation { .. } => MemberStoreError::Duplicate,
                other => MemberStoreError::Query(other),
            })?;
        membership_text(found)?.ok_or(MemberStoreError::MissingRow)
    }

    async fn find_membership(
        &self,
        user_id: &str,
        organization_id: &str,
        with_budget: bool,
    ) -> Result<Option<OrganizationMembership>, MemberStoreError> {
        let sql = if with_budget {
            MEMBERSHIP_WITH_BUDGET_SQL
        } else {
            MEMBERSHIP_SQL
        };
        let client = self
            .store
            .session()
            .await
            .map_err(MemberStoreError::Query)?;
        let found = client
            .query_opt(sql, &[&user_id, &organization_id])
            .await
            .map_err(|driver| MemberStoreError::Query(backend::<Infallible>(driver)))?;
        membership_text(found)
    }

    async fn user_role(&self, user_id: &str) -> Result<Option<String>, MemberStoreError> {
        let client = self
            .store
            .session()
            .await
            .map_err(MemberStoreError::Query)?;
        let found = client
            .query_opt(USER_ROLE_SQL, &[&user_id])
            .await
            .map_err(|driver| MemberStoreError::Query(backend::<Infallible>(driver)))?;
        let Some(row) = found else {
            return Ok(None);
        };
        row.try_get(0)
            .map_err(|driver| MemberStoreError::Query(backend::<Infallible>(driver)))
    }

    async fn update_role(
        &self,
        user_id: &str,
        organization_id: &str,
        role: &str,
    ) -> Result<(), MemberStoreError> {
        let client = self
            .store
            .session()
            .await
            .map_err(MemberStoreError::Query)?;
        let changed = client
            .execute(UPDATE_ROLE_SQL, &[&user_id, &organization_id, &role])
            .await
            .map_err(|driver| MemberStoreError::Query(backend::<Infallible>(driver)))?;
        if changed == 0 {
            return Err(MemberStoreError::MissingRow);
        }
        Ok(())
    }

    async fn update_budget_id(
        &self,
        user_id: &str,
        organization_id: &str,
        budget_id: &str,
    ) -> Result<(), MemberStoreError> {
        let client = self
            .store
            .session()
            .await
            .map_err(MemberStoreError::Query)?;
        let changed = client
            .execute(UPDATE_BUDGET_SQL, &[&user_id, &organization_id, &budget_id])
            .await
            .map_err(|driver| MemberStoreError::Query(backend::<Infallible>(driver)))?;
        if changed == 0 {
            return Err(MemberStoreError::MissingRow);
        }
        Ok(())
    }

    async fn delete_membership(
        &self,
        user_id: &str,
        organization_id: &str,
    ) -> Result<Option<DeletedMembership>, MemberStoreError> {
        let client = self
            .store
            .session()
            .await
            .map_err(MemberStoreError::Query)?;
        let found = client
            .query_opt(DELETE_SQL, &[&user_id, &organization_id])
            .await
            .map_err(|driver| MemberStoreError::Query(backend::<Infallible>(driver)))?;
        let Some(row) = found else {
            return Ok(None);
        };
        let text: String = row
            .try_get(0)
            .map_err(|driver| MemberStoreError::Query(backend::<Infallible>(driver)))?;
        let stored: OrganizationMembership =
            serde_json::from_str(&text).map_err(MemberStoreError::Row)?;
        Ok(Some(DeletedMembership {
            user_id: stored.user_id,
            organization_id: stored.organization_id,
            user_role: stored.user_role,
            spend: stored.spend,
            budget_id: stored.budget_id,
            created_at: stored.created_at,
            updated_at: stored.updated_at,
            user: None,
            organization: None,
            litellm_budget_table: None,
        }))
    }
}
