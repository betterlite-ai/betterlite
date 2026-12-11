use async_trait::async_trait;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_server_base::key_fields::shared::hash_token_if_needed;
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use secrecy::{ExposeSecret as _, SecretString};

use super::{BulkRuntime, error::BulkError, request::Item, rows, selection::Query};
use crate::key_limit_policy::upperbound::TimeContext;
use crate::key_patch_fields::Row;
use crate::key_update_write::{UpdateContext, process};

pub struct NativeRuntime<'call> {
    pub context: UpdateContext<'call>,
}

#[async_trait]
impl BulkRuntime for NativeRuntime<'_> {
    async fn update(
        &self,
        item: &Item,
        existing: Option<LiteLLMVerificationToken>,
    ) -> Result<Row, BulkError> {
        let data = UpdateKeyRequest::read(&item.fields)?;
        let original = &self.context;
        let context = UpdateContext {
            deps: original.deps,
            teams: original.teams,
            hooks: original.hooks,
            upperbound: original.upperbound,
            time: TimeContext {
                now: original.time.now,
                timezone: original.time.timezone,
                database: original.time.database,
            },
            existing,
            effects: original.effects,
            changed_by: original.changed_by,
        };
        Ok(rows::prisma_record(
            Box::pin(process(&data, context)).await?,
        ))
    }

    async fn refetch(&self, key: &SecretString) -> Result<Option<Row>, BulkError> {
        let hashed = hash_token_if_needed(key.expose_secret());
        let records = rows::query(self.context.deps.client, rows::UNIQUE, &[&hashed]).await?;
        Ok(records.into_iter().next())
    }

    async fn select(&self, selection: Query<'_>) -> Result<Vec<rows::StoredKey>, BulkError> {
        rows::select(self.context.deps.client, selection).await
    }

    async fn authorize(&self, anchor: &LiteLLMVerificationToken) -> Result<(), BulkError> {
        self.context
            .teams
            .permission(&self.context.deps.caller.team_caller(), anchor)
            .await?;
        Ok(())
    }
}
