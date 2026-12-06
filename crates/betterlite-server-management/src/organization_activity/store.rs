use std::future::Future;

use betterlite_db::auxiliary_repository::bindings::OrganizationMembership;
use betterlite_db::auxiliary_repository::repository::{
    PrismaClient, PrismaTableRepository, TableBinding,
};
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::repository::Repository;
use betterlite_db::postgres_store::rows::{FindMany, KeyColumn};
use betterlite_db::user_repository::tables::ORGANIZATION_TABLE;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use tokio_postgres::Row;

use super::error::OrganizationActivityError;
use super::scope::{OrganizationActivityStore, OrganizationMembershipRow, OrganizationMetadataRow};

// Prisma's find_many(where={"user_id": ...}) over the membership table, narrowed to the two columns read
const ORGANIZATION_MEMBERSHIP_SQL: &str = "SELECT entry.\"organization_id\" AS organization_id, entry.\"user_role\" AS user_role FROM \"LiteLLM_OrganizationMembership\" AS entry WHERE entry.\"user_id\" = $1";

// the LiteLLM_OrganizationTable binding B726's live tables need; betterlite-db registers no organization table
pub struct OrganizationTableBinding;

impl TableBinding for OrganizationTableBinding {
    const NAME: &'static str = "litellm_organizationtable";
    const TABLE: &'static str = "LiteLLM_OrganizationTable";
}

// the two reads resolve_organization_daily_activity_scope performs over the Prisma client
pub struct PostgresOrganizationActivityStore<'db> {
    pub client: PrismaClient<'db>,
}

impl OrganizationActivityStore for PostgresOrganizationActivityStore<'_> {
    fn memberships(
        &self,
        user_id: &str,
    ) -> impl Future<Output = Result<Vec<OrganizationMembershipRow>, OrganizationActivityError>> + Send
    {
        membership_rows(self.client, user_id)
    }

    fn organizations(
        &self,
        organization_ids: Option<&[String]>,
    ) -> impl Future<Output = Result<Vec<OrganizationMetadataRow>, OrganizationActivityError>> + Send
    {
        organization_rows(self.client, organization_ids)
    }
}

async fn membership_rows(
    client: PrismaClient<'_>,
    user_id: &str,
) -> Result<Vec<OrganizationMembershipRow>, OrganizationActivityError> {
    let table = PrismaTableRepository::new(
        Some(client),
        redis_config_change_publisher(None),
        OrganizationMembership,
    );
    let session = table
        .access()
        .map_err(OrganizationActivityError::Database)?
        .read
        .session()
        .await
        .map_err(OrganizationActivityError::Database)?;
    let rows = session
        .query(ORGANIZATION_MEMBERSHIP_SQL, &[&user_id])
        .await
        .map_err(database_error)?;
    rows.iter().map(membership_row).collect()
}

fn membership_row(row: &Row) -> Result<OrganizationMembershipRow, OrganizationActivityError> {
    let organization_id: String = row.try_get("organization_id").map_err(database_error)?;
    let user_role: Option<String> = row.try_get("user_role").map_err(database_error)?;
    Ok(OrganizationMembershipRow {
        organization_id,
        user_role,
    })
}

async fn organization_rows(
    client: PrismaClient<'_>,
    organization_ids: Option<&[String]>,
) -> Result<Vec<OrganizationMetadataRow>, OrganizationActivityError> {
    let table = PrismaTableRepository::new(
        Some(client),
        redis_config_change_publisher(None),
        OrganizationTableBinding,
    );
    let session = table
        .access()
        .map_err(OrganizationActivityError::Database)?
        .read
        .session()
        .await
        .map_err(OrganizationActivityError::Database)?;
    let repository = Repository {
        client: Some(&session),
        table: ORGANIZATION_TABLE,
    };
    let rows = match organization_ids {
        Some(ids) => repository
            .find_many_in(KeyColumn::Id, ids.to_vec())
            .await
            .map_err(OrganizationActivityError::Organizations)?,
        None => repository
            .find_many(FindMany::default())
            .await
            .map_err(OrganizationActivityError::Organizations)?,
    };
    Ok(rows
        .into_iter()
        .map(|row| OrganizationMetadataRow {
            organization_id: row.organization_id,
            organization_alias: row.organization_alias,
        })
        .collect())
}

fn database_error(source: tokio_postgres::Error) -> OrganizationActivityError {
    OrganizationActivityError::Database(backend(source))
}
