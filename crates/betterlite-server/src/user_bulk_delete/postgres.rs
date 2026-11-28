use std::time::Duration;

use async_trait::async_trait;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::{DbSession, PostgresStore};
use betterlite_db::user_repository::projection::decode_user_record;
use deadpool_postgres::GenericClient as _;
use tokio::time::timeout;
use tokio_postgres::types::ToSql;

use super::error::{BatchFailure, UserBatchError};
use super::rows::{OrganizationGrant, TeamMembershipRow};
use super::session::{BatchRequest, OrgAdminFilter, UserBatchSession};
use super::tables::UserBatchDeletion;
use crate::bulk_team_removal::error::BulkRemovalError;
use crate::key_archive::clock::ArchiveClock;

mod removal;
mod sql;
mod tables;

pub struct PostgresUserBatch<'deps> {
    pub store: &'deps PostgresStore,
    pub clock: &'deps dyn ArchiveClock,
    pub timeout: Duration,
}

struct PostgresBatchTables<'tables, 'client> {
    session: &'tables DbSession<'client>,
    clock: &'tables dyn ArchiveClock,
}

impl PostgresBatchTables<'_, '_> {
    async fn execute_batch(
        &self,
        sql: &str,
        parameters: &[&(dyn ToSql + Sync)],
    ) -> Result<(), UserBatchError> {
        self.session
            .execute(sql, parameters)
            .await
            .map_err(backend)?;
        Ok(())
    }

    async fn execute_removal(
        &self,
        sql: &str,
        parameters: &[&(dyn ToSql + Sync)],
    ) -> Result<(), BulkRemovalError> {
        self.session
            .execute(sql, parameters)
            .await
            .map_err(backend)?;
        Ok(())
    }
}

async fn query_texts<C>(
    client: &C,
    sql: &str,
    parameters: &[&(dyn ToSql + Sync)],
) -> Result<Vec<String>, DbError>
where
    C: GenericClient + Sync,
{
    let rows = client.query(sql, parameters).await.map_err(backend)?;
    let mut texts = Vec::with_capacity(rows.len());
    for row in &rows {
        texts.push(row.try_get(0).map_err(backend)?);
    }
    Ok(texts)
}

#[async_trait]
impl UserBatchSession for PostgresUserBatch<'_> {
    async fn org_admin_org_ids(
        &self,
        filter: &OrgAdminFilter<'_>,
    ) -> Result<Vec<String>, UserBatchError> {
        let client = self.store.session().await?;
        let texts = query_texts(
            &client,
            sql::ORG_ADMIN_SQL,
            &[&filter.user_id, &filter.user_role],
        )
        .await?;
        let mut organization_ids = Vec::with_capacity(texts.len());
        for text in &texts {
            let grant: OrganizationGrant = serde_json::from_str(text)?;
            if let Some(organization_id) = grant.organization_id.filter(|value| !value.is_empty()) {
                organization_ids.push(organization_id);
            }
        }
        Ok(organization_ids)
    }

    async fn users_by_ids(
        &self,
        user_ids: &[String],
    ) -> Result<Vec<LiteLLMUserTable>, UserBatchError> {
        let client = self.store.session().await?;
        let texts = query_texts(&client, sql::USERS_SQL, &[&user_ids]).await?;
        let mut users = Vec::with_capacity(texts.len());
        for text in &texts {
            users.push(decode_user_record(text.as_bytes())?.ok_or(UserBatchError::MissingRow)?);
        }
        Ok(users)
    }

    async fn target_org_memberships(
        &self,
        user_ids: &[String],
    ) -> Result<Vec<OrganizationGrant>, UserBatchError> {
        let client = self.store.session().await?;
        let texts = query_texts(&client, sql::TARGET_ORGS_SQL, &[&user_ids]).await?;
        let mut memberships = Vec::with_capacity(texts.len());
        for text in &texts {
            memberships.push(serde_json::from_str(text)?);
        }
        Ok(memberships)
    }

    async fn team_memberships(
        &self,
        user_ids: &[String],
    ) -> Result<Vec<TeamMembershipRow>, UserBatchError> {
        let client = self.store.session().await?;
        let texts = query_texts(&client, sql::TEAM_MEMBERSHIPS_SQL, &[&user_ids]).await?;
        let mut memberships = Vec::with_capacity(texts.len());
        for text in &texts {
            memberships.push(serde_json::from_str(text)?);
        }
        Ok(memberships)
    }

    async fn delete_batch(
        &self,
        request: &BatchRequest<'_>,
    ) -> Result<UserBatchDeletion, BatchFailure> {
        let mut client = match self.store.session().await {
            Ok(client) => client,
            Err(error) => return Err(UserBatchError::from(error).failure()),
        };
        let transaction = match client.transaction().await {
            Ok(transaction) => transaction,
            Err(error) => return Err(UserBatchError::from(backend(error)).failure()),
        };
        let tables = PostgresBatchTables {
            session: &transaction,
            clock: self.clock,
        };
        let outcome = timeout(
            self.timeout,
            super::batch::delete_users_tx(&tables, &tables, request),
        )
        .await;
        match outcome {
            Ok(Ok(deletion)) => match transaction.commit().await {
                Ok(()) => Ok(deletion),
                Err(error) => Err(UserBatchError::from(backend(error)).failure()),
            },
            Ok(Err(error)) => Err(error.failure()),
            Err(_) => Err(BatchFailure::Message {
                text: format!(
                    "the bulk delete transaction did not finish within {} seconds",
                    self.timeout.as_secs()
                ),
            }),
        }
    }
}
