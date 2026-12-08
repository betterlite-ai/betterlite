use std::collections::BTreeMap;
use std::convert::Infallible;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::{JsonData, OrganizationMembership};
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;
use deadpool_postgres::Client;
use serde::de::DeserializeOwned;
use tokio_postgres::Row;
use tokio_postgres::types::ToSql;

use crate::member_row_write::ports::MemberTableWrites as _;
use crate::member_row_write::store::PostgresMemberTables;
use crate::organization_members::error::MemberStoreError;
use crate::organization_members::store::{
    DeletedMembership, MembershipField, OrganizationMemberStore,
};

const ORGANIZATION_SQL: &str =
    r#"SELECT 1 FROM "LiteLLM_OrganizationTable" WHERE "organization_id" = $1"#;
const USER_SQL: &str =
    r#"SELECT to_jsonb(u.*)::text FROM "LiteLLM_UserTable" u WHERE u."user_id" = $1"#;
const USER_ROLE_SQL: &str =
    r#"SELECT u."user_role" FROM "LiteLLM_UserTable" u WHERE u."user_id" = $1"#;
const MEMBERSHIP_SQL: &str = r#"SELECT to_jsonb(m.*)::text FROM "LiteLLM_OrganizationMembership" m WHERE m."user_id" = $1 AND m."organization_id" = $2"#;
// find_unique's include: the membership row plus the budget its budget_id names
const MEMBERSHIP_WITH_BUDGET_SQL: &str = r#"SELECT (to_jsonb(m.*) || jsonb_build_object('litellm_budget_table', CASE WHEN b."budget_id" IS NULL THEN NULL ELSE to_jsonb(b.*) END))::text FROM "LiteLLM_OrganizationMembership" m LEFT JOIN "LiteLLM_BudgetTable" b ON b."budget_id" = m."budget_id" WHERE m."user_id" = $1 AND m."organization_id" = $2"#;
// Prisma raises P2002 on the unique pair; ON CONFLICT reports the same conflict as no returned row
const CREATE_MEMBERSHIP_SQL: &str = r#"INSERT INTO "LiteLLM_OrganizationMembership" AS m ("organization_id", "user_id", "user_role") VALUES ($1, $2, $3) ON CONFLICT DO NOTHING RETURNING to_jsonb(m.*)::text"#;
// Prisma's @updatedAt refreshes updated_at on every update
const UPDATE_ROLE_SQL: &str = r#"UPDATE "LiteLLM_OrganizationMembership" AS m SET "user_role" = $3, "updated_at" = CURRENT_TIMESTAMP WHERE m."user_id" = $1 AND m."organization_id" = $2"#;
const UPDATE_BUDGET_SQL: &str = r#"UPDATE "LiteLLM_OrganizationMembership" AS m SET "budget_id" = $3, "updated_at" = CURRENT_TIMESTAMP WHERE m."user_id" = $1 AND m."organization_id" = $2"#;
const DELETE_SQL: &str = r#"DELETE FROM "LiteLLM_OrganizationMembership" AS m WHERE m."user_id" = $1 AND m."organization_id" = $2 RETURNING to_jsonb(m.*)::text"#;

// the driver's failure keeps the generic slot no member statement fills
impl From<tokio_postgres::Error> for MemberStoreError {
    fn from(driver: tokio_postgres::Error) -> Self {
        Self::Query(backend::<Infallible>(driver))
    }
}

// the statement organization_member_update writes through for each nullable column
const fn update_sql(field: MembershipField) -> &'static str {
    match field {
        MembershipField::Role => UPDATE_ROLE_SQL,
        MembershipField::Budget => UPDATE_BUDGET_SQL,
    }
}

// find_unique's include only when the caller asks for the budget relation
const fn membership_sql(with_budget: bool) -> &'static str {
    if with_budget {
        MEMBERSHIP_WITH_BUDGET_SQL
    } else {
        MEMBERSHIP_SQL
    }
}

// a table row's single JSON column, decoded into the type the table stores
trait JsonRow: Sized + DeserializeOwned {
    fn from_json_row(row: Row) -> Result<Self, MemberStoreError> {
        let text: String = row.try_get(0).map_err(MemberStoreError::from)?;
        serde_json::from_str(&text).map_err(MemberStoreError::Row)
    }
}

impl JsonRow for OrganizationMembership {}
impl JsonRow for LiteLLMUserTable {}

pub struct PostgresMemberStore<'store> {
    store: &'store PostgresStore,
}

impl<'store> PostgresMemberStore<'store> {
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - the handlers construct this port handle by its fixed name
    pub const fn new(store: &'store PostgresStore) -> Self {
        Self { store }
    }

    // ast-grep-ignore: no-one-line-functions - the port method is the one place the driver error becomes ours
    async fn session(&self) -> Result<Client, MemberStoreError> {
        self.store.session().await.map_err(MemberStoreError::Query)
    }

    async fn query_json<T>(
        &self,
        sql: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<T>, MemberStoreError>
    where
        T: JsonRow,
    {
        let client = self.session().await?;
        let found = client
            .query_opt(sql, params)
            .await
            .map_err(MemberStoreError::from)?;
        found.map(T::from_json_row).transpose()
    }
}

#[async_trait]
impl OrganizationMemberStore for PostgresMemberStore<'_> {
    async fn organization_exists(&self, organization_id: &str) -> Result<bool, MemberStoreError> {
        let client = self.session().await?;
        let found = client
            .query_opt(ORGANIZATION_SQL, &[&organization_id])
            .await;
        Ok(found.map_err(MemberStoreError::from)?.is_some())
    }

    async fn find_user_by_id(
        &self,
        user_id: &str,
    ) -> Result<Option<LiteLLMUserTable>, MemberStoreError> {
        self.query_json(USER_SQL, &[&user_id]).await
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
        let found = self
            .query_json(CREATE_MEMBERSHIP_SQL, &[&organization_id, &user_id, &role])
            .await?;
        found.ok_or(MemberStoreError::Duplicate)
    }

    async fn find_membership(
        &self,
        user_id: &str,
        organization_id: &str,
        with_budget: bool,
    ) -> Result<Option<OrganizationMembership>, MemberStoreError> {
        self.query_json(membership_sql(with_budget), &[&user_id, &organization_id])
            .await
    }

    async fn user_role(&self, user_id: &str) -> Result<Option<String>, MemberStoreError> {
        let client = self.session().await?;
        let found = client.query_opt(USER_ROLE_SQL, &[&user_id]).await;
        let Some(row) = found.map_err(MemberStoreError::from)? else {
            return Ok(None);
        };
        row.try_get(0).map_err(MemberStoreError::from)
    }

    async fn update_membership(
        &self,
        user_id: &str,
        organization_id: &str,
        field: MembershipField,
        value: &str,
    ) -> Result<(), MemberStoreError> {
        let client = self.session().await?;
        let changed = client
            .execute(update_sql(field), &[&user_id, &organization_id, &value])
            .await
            .map_err(MemberStoreError::from)?;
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
        let client = self.session().await?;
        let found = client
            .query_opt(DELETE_SQL, &[&user_id, &organization_id])
            .await
            .map_err(MemberStoreError::from)?;
        let Some(row) = found else {
            return Ok(None);
        };
        let stored = OrganizationMembership::from_json_row(row)?;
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
