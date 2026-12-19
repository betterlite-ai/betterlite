use async_trait::async_trait;
use betterlite_db::identity_rows::Payload;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_repository::decode::decode_token_record;
use betterlite_db::postgres_store::session::PostgresStore;
use secrecy::{ExposeSecret as _, SecretString};

use super::error::ScimKeyRowError;
use super::ports::ScimKeyRows;

// the blocked column is nullable with no default, and SQL equality on NULL would silently skip those rows
const BLOCK_CANDIDATES_SQL: &str = r#"SELECT row_to_json(entry)::TEXT FROM "LiteLLM_VerificationToken" AS entry WHERE entry."user_id" = $1 AND (entry."blocked" = FALSE OR entry."blocked" IS NULL) ORDER BY entry."token""#;
const UNBLOCK_CANDIDATES_SQL: &str = r#"SELECT row_to_json(entry)::TEXT FROM "LiteLLM_VerificationToken" AS entry WHERE entry."user_id" = $1 AND entry."blocked" = TRUE ORDER BY entry."token""#;
// Prisma's @updatedAt bumps the column in UTC; $3 is text, so the explicit text cast stops the server demanding jsonb
const WRITE_BLOCK_SQL: &str = r#"UPDATE "LiteLLM_VerificationToken" SET "blocked" = $2, "metadata" = $3::text::jsonb, "updated_at" = (NOW() AT TIME ZONE 'UTC') WHERE "token" = $1"#;

pub struct PostgresScimKeyRows<'deps> {
    pub store: &'deps PostgresStore,
}

impl PostgresScimKeyRows<'_> {
    async fn candidates(
        &self,
        sql: &str,
        user_id: &str,
    ) -> Result<Vec<LiteLLMVerificationToken>, ScimKeyRowError> {
        let client = self
            .store
            .session()
            .await
            .map_err(ScimKeyRowError::Session)?;
        let rows = client
            .query(sql, &[&user_id])
            .await
            .map_err(ScimKeyRowError::Statement)?;
        let mut keys = Vec::with_capacity(rows.len());
        for row in &rows {
            let text: String = row.try_get(0).map_err(ScimKeyRowError::Statement)?;
            keys.push(decode_token_record(text.as_bytes()).map_err(ScimKeyRowError::Decode)?);
        }
        Ok(keys)
    }
}

#[async_trait]
impl ScimKeyRows for PostgresScimKeyRows<'_> {
    async fn candidate_keys(
        &self,
        user_id: &str,
        blocked: bool,
    ) -> Result<Vec<LiteLLMVerificationToken>, ScimKeyRowError> {
        let sql = if blocked {
            BLOCK_CANDIDATES_SQL
        } else {
            UNBLOCK_CANDIDATES_SQL
        };
        self.candidates(sql, user_id).await
    }

    async fn write_block(
        &self,
        token: &SecretString,
        blocked: bool,
        metadata: &Payload,
    ) -> Result<(), ScimKeyRowError> {
        let encoded = serde_json::to_string(metadata).map_err(ScimKeyRowError::Encode)?;
        let hashed_token = token.expose_secret();
        let client = self
            .store
            .session()
            .await
            .map_err(ScimKeyRowError::Session)?;
        client
            .execute(WRITE_BLOCK_SQL, &[&hashed_token, &blocked, &encoded])
            .await
            .map_err(ScimKeyRowError::Statement)?;
        Ok(())
    }
}
