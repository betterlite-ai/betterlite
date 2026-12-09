use async_trait::async_trait;
use betterlite_db::postgres_store::session::PostgresStore;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive as _;

use crate::key_spend_reset::error::{KeySpendResetError, ResetDatabaseError};
use crate::key_spend_reset::ports::KeyRows;
use crate::key_spend_reset::record::{KeyRecord, UpdatedKey};

const FIND_SQL: &str = "SELECT row_to_json(entry)::text FROM (SELECT k.*, CASE WHEN b.\"budget_id\" IS NULL THEN NULL ELSE row_to_json(b) END AS \"litellm_budget_table\" FROM \"LiteLLM_VerificationToken\" AS k LEFT JOIN \"LiteLLM_BudgetTable\" AS b ON b.\"budget_id\" = k.\"budget_id\" WHERE k.\"token\" = $1) AS entry";
// spend is the source's Double column, so the checked Decimal conversion is what crosses into it
const SPEND_SQL: &str = "WITH updated AS (UPDATE \"LiteLLM_VerificationToken\" SET \"spend\" = $2 WHERE \"token\" = $1 RETURNING \"max_budget\", \"budget_reset_at\") SELECT row_to_json(updated)::text FROM updated";
// find_key reads a jsonb column as an array, but the source persists json.dumps' text through Prisma, so a write keeps the JSON string form
const WINDOWS_SQL: &str = "UPDATE \"LiteLLM_VerificationToken\" SET \"budget_limits\" = to_jsonb($2::text) WHERE \"token\" = $1";

// VerificationTokenRepository(prisma_client).table: the three statements reset_key_spend_fn issues.
pub struct PostgresKeyRows<'store> {
    pub store: &'store PostgresStore,
}

#[async_trait]
impl KeyRows for PostgresKeyRows<'_> {
    async fn find_key(&self, hashed: &str) -> Result<Option<KeyRecord>, KeySpendResetError> {
        let client = self
            .store
            .session()
            .await
            .map_err(ResetDatabaseError::from)?;
        let row = client
            .query_opt(FIND_SQL, &[&hashed])
            .await
            .map_err(ResetDatabaseError::from)?;
        let Some(row) = row else {
            return Ok(None);
        };
        let text: String = row.try_get(0).map_err(ResetDatabaseError::from)?;
        serde_json::from_str(&text)
            .map(Some)
            .map_err(|source| KeySpendResetError::Database(ResetDatabaseError::Decode(source)))
    }

    async fn set_spend(
        &self,
        hashed: &str,
        spend: Decimal,
    ) -> Result<Option<UpdatedKey>, KeySpendResetError> {
        let client = self
            .store
            .session()
            .await
            .map_err(ResetDatabaseError::from)?;
        let amount = spend
            .to_f64()
            .ok_or(KeySpendResetError::SpendOutOfRange(spend))?;
        let row = client
            .query_opt(SPEND_SQL, &[&hashed, &amount])
            .await
            .map_err(ResetDatabaseError::from)?;
        let Some(row) = row else {
            return Ok(None);
        };
        let text: String = row.try_get(0).map_err(ResetDatabaseError::from)?;
        serde_json::from_str(&text)
            .map(Some)
            .map_err(|source| KeySpendResetError::Database(ResetDatabaseError::Decode(source)))
    }

    async fn set_budget_limits(
        &self,
        hashed: &str,
        limits: &str,
    ) -> Result<(), KeySpendResetError> {
        let client = self
            .store
            .session()
            .await
            .map_err(ResetDatabaseError::from)?;
        client
            .execute(WINDOWS_SQL, &[&hashed, &limits])
            .await
            .map_err(ResetDatabaseError::from)?;
        Ok(())
    }
}
