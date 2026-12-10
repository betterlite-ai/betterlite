use std::time::Duration;

use super::member::MemberWrite;
use super::{LOCK_KEY, Mutation, SlotBackend, SlotError, SlotTransaction, coordinate};
use crate::model_team_assignment::types::ConfigChangePublisher;
use async_trait::async_trait;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_rows::model::ProxyModelTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use tokio::time::timeout;
use tokio_postgres::Transaction;

pub struct PostgresSlot<'db> {
    pub store: &'db PostgresStore,
    pub publisher: &'db dyn ConfigChangePublisher,
}

#[async_trait]
impl SlotBackend for PostgresSlot<'_> {
    async fn transact(
        &self,
        member: &MemberWrite<'_>,
        mutation: &Mutation<'_>,
    ) -> Result<ProxyModelTable, SlotError> {
        let written = timeout(Duration::from_secs(30), async {
            let mut session = self.store.session().await?;
            let transaction = session.transaction().await.map_err(backend)?;
            // Dropping a query future does not cancel the server's wait for a lock.
            transaction
                .batch_execute("SET LOCAL statement_timeout = '30s'")
                .await
                .map_err(backend)?;
            let outcome = coordinate(
                &Pinned {
                    transaction: &transaction,
                },
                member,
                mutation,
            )
            .await;
            match outcome {
                Ok(row) => {
                    transaction.commit().await.map_err(backend)?;
                    Ok(row)
                }
                Err(error) => {
                    transaction.rollback().await.map_err(backend)?;
                    Err(error)
                }
            }
        })
        .await??;
        self.publisher.publish("litellm_proxymodeltable").await?;
        Ok(written)
    }
}

// The session is borrowed until commit, so every read, recheck and write uses the locked connection.
pub struct Pinned<'transaction, 'session> {
    pub transaction: &'transaction Transaction<'session>,
}

#[async_trait]
impl SlotTransaction for Pinned<'_, '_> {
    async fn advisory_lock(&self) -> Result<(), SlotError> {
        self.transaction
            .query(
                "SELECT 1 AS locked FROM pg_advisory_xact_lock($1)",
                &[&LOCK_KEY],
            )
            .await
            .map_err(backend)?;
        Ok(())
    }
    async fn row_lock(&self, model_id: &str) -> Result<(), SlotError> {
        self.transaction
            .query(
                "SELECT model_id FROM \"LiteLLM_ProxyModelTable\" WHERE model_id = $1 FOR UPDATE",
                &[&model_id],
            )
            .await
            .map_err(backend)?;
        Ok(())
    }
    async fn team(&self, team_id: &str) -> Result<Option<LiteLLMTeamTable>, SlotError> {
        let row = self.transaction.query_opt(
            "SELECT (to_jsonb(t) || jsonb_build_object('litellm_model_table', to_jsonb(m)))::text FROM \"LiteLLM_TeamTable\" t LEFT JOIN \"LiteLLM_ModelTable\" m ON m.id = t.model_id WHERE t.team_id = $1",
            &[&team_id],
        ).await.map_err(backend)?;
        row.map(|found| {
            let text: String = found.try_get(0).map_err(backend)?;
            serde_json::from_str(&text).map_err(SlotError::Row)
        })
        .transpose()
    }
    async fn models(&self, model_id: Option<&str>) -> Result<Vec<ProxyModelTable>, SlotError> {
        let rows = self.transaction.query("SELECT row_to_json(t)::text FROM \"LiteLLM_ProxyModelTable\" t WHERE $1::text IS NULL OR model_id = $1", &[&model_id]).await.map_err(backend)?;
        rows.iter()
            .map(|row| {
                let text: String = row.try_get(0).map_err(backend)?;
                serde_json::from_str(&text).map_err(SlotError::Row)
            })
            .collect()
    }
    async fn write(&self, mutation: &Mutation<'_>) -> Result<ProxyModelTable, SlotError> {
        let row = match mutation {
            Mutation::Create(model) => self.transaction.query_one(
                "INSERT INTO \"LiteLLM_ProxyModelTable\" AS t (model_id, model_name, litellm_params, model_info, created_by, updated_by) VALUES ($1, $2, $3::text::jsonb, $4::text::jsonb, $5, $6) RETURNING row_to_json(t)::text",
                &[&model.model_id, &model.model_name, &model.litellm_params, &model.model_info, &model.created_by, &model.updated_by],
            ).await,
            Mutation::Update { model_id, update, updated_by, updated_at } => self.transaction.query_one(
                "UPDATE \"LiteLLM_ProxyModelTable\" AS t SET model_name = $2, litellm_params = $3::text::jsonb, model_info = $4::text::jsonb, blocked = COALESCE($5, blocked), updated_by = COALESCE($6, updated_by), updated_at = COALESCE($7::text::timestamp, CURRENT_TIMESTAMP) WHERE model_id = $1 RETURNING row_to_json(t)::text",
                &[model_id, &update.model_name, &update.litellm_params, &update.model_info, &update.blocked, updated_by, updated_at],
            ).await,
        }.map_err(backend)?;
        let text: String = row.try_get(0).map_err(backend)?;
        serde_json::from_str(&text).map_err(SlotError::Row)
    }
}
