use async_trait::async_trait;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_repository::decode::decode_token_record;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;
use chrono::{DateTime, Utc};

use super::error::ExpiredRowsError;
use super::ports::ExpiredSessionKeyRows;

// the typed repository filter only compares for equality, so the strict expiry bound keeps its statement; no ORDER BY is the source's take
const FIND_EXPIRED_SQL: &str = r#"SELECT row_to_json(entry)::TEXT FROM "LiteLLM_VerificationToken" AS entry WHERE entry."team_id" = $1 AND entry."expires" < $2::timestamp LIMIT $3::bigint"#;

pub struct PostgresExpiredSessionKeys<'deps> {
    pub store: &'deps PostgresStore,
}

#[async_trait]
impl ExpiredSessionKeyRows for PostgresExpiredSessionKeys<'_> {
    async fn find_expired(
        &self,
        team_id: &str,
        before: DateTime<Utc>,
        take: i64,
    ) -> Result<Vec<LiteLLMVerificationToken>, ExpiredRowsError> {
        let client = self
            .store
            .session()
            .await
            .map_err(ExpiredRowsError::Database)?;
        let rows = client
            .query(FIND_EXPIRED_SQL, &[&team_id, &before.naive_utc(), &take])
            .await
            .map_err(backend)
            .map_err(ExpiredRowsError::Database)?;
        let mut keys = Vec::with_capacity(rows.len());
        for row in &rows {
            let text: String = row
                .try_get(0)
                .map_err(backend)
                .map_err(ExpiredRowsError::Database)?;
            keys.push(decode_token_record(text.as_bytes()).map_err(ExpiredRowsError::Decode)?);
        }
        Ok(keys)
    }
}
