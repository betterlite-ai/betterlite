use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_repository::decode::decode_token_record;
use betterlite_db::key_user_writes::json_text::{SerdeJsonEncoder, jsonify_object};
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_base::key_fields::shared::with_settings_updated_at;
use chrono::{DateTime, Utc};

use super::error::KeyBlockError;
use super::ports::KeyBlockStore;
use crate::key_patch_fields::transaction::update_statement;
use crate::key_policy_fields::{microsecond_precision, zulu_datetime};

// Prisma's find_unique(where={"token": ...}) returns the whole row as JSON
const FIND_TOKEN_SQL: &str =
    "SELECT row_to_json(r)::text FROM \"LiteLLM_VerificationToken\" r WHERE r.\"token\" = $1";

// The source's update returns the row, and None when no row matched the filter.
pub struct PostgresKeyBlock<'deps> {
    pub store: &'deps PostgresStore,
}

impl PostgresKeyBlock<'_> {
    async fn find_text(&self, hash: &str) -> Result<Option<String>, KeyBlockError> {
        let client = self
            .store
            .session()
            .await
            .map_err(KeyBlockError::Database)?;
        let row = client
            .query_opt(FIND_TOKEN_SQL, &[&hash])
            .await
            .map_err(backend)
            .map_err(KeyBlockError::Database)?;
        let Some(found) = row else {
            return Ok(None);
        };
        found
            .try_get(0)
            .map(Some)
            .map_err(backend)
            .map_err(KeyBlockError::Database)
    }
}

#[async_trait]
impl KeyBlockStore for PostgresKeyBlock<'_> {
    async fn find(&self, hash: &str) -> Result<Option<LiteLLMVerificationToken>, KeyBlockError> {
        let Some(text) = self.find_text(hash).await? else {
            return Ok(None);
        };
        decode_token_record(text.as_bytes())
            .map(Some)
            .map_err(KeyBlockError::Decode)
    }

    async fn update_blocked(
        &self,
        hash: &str,
        blocked: bool,
        now: DateTime<Utc>,
    ) -> Result<Option<LiteLLMVerificationToken>, KeyBlockError> {
        let mut values = BTreeMap::new();
        values.insert(String::from("blocked"), JsonData::Bool(blocked));
        let mut record = with_settings_updated_at(&values, now);
        record.insert(
            String::from("updated_at"),
            JsonData::String(zulu_datetime(microsecond_precision(now))),
        );
        record.insert(String::from("token"), JsonData::String(hash.to_owned()));
        let converted = jsonify_object(&record, &SerdeJsonEncoder);
        let statement = update_statement(&converted).map_err(KeyBlockError::Patch)?;
        let json =
            serde_json::to_string(&JsonData::Object(converted)).map_err(KeyBlockError::Encode)?;
        let client = self
            .store
            .session()
            .await
            .map_err(KeyBlockError::Database)?;
        let stored = client
            .query_opt(statement.as_str(), &[&json, &hash])
            .await
            .map_err(backend)
            .map_err(KeyBlockError::Database)?;
        let Some(row) = stored else {
            return Ok(None);
        };
        let text: String = row
            .try_get(0)
            .map_err(backend)
            .map_err(KeyBlockError::Database)?;
        decode_token_record(text.as_bytes())
            .map(Some)
            .map_err(KeyBlockError::Decode)
    }
}
