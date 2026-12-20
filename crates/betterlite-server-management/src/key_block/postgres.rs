use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::pinned::WriterPinnedClient;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_hash::KeyHash;
use betterlite_db::key_repository::VerificationTokenRepository;
use betterlite_db::key_repository::decode::{TokenDecodeError, decode_mapping};
use betterlite_db::key_repository::table::TOKEN_TABLE_ATTRIBUTE;
use betterlite_db::key_user_writes::json_text::{SerdeJsonEncoder, jsonify_object};
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::postgres_store::table_client::StoreTableClient;
use betterlite_server_base::key_fields::shared::with_settings_updated_at;
use chrono::{DateTime, Utc};

use super::error::KeyBlockError;
use super::ports::{KeyBlockStore, UpdatedToken};
use crate::key_patch_fields::transaction::update_statement;
use crate::key_policy_fields::{microsecond_precision, zulu_datetime};

// The source's update returns the row, and None when no row matched the filter.
pub struct PostgresKeyBlock<'deps> {
    pub store: &'deps PostgresStore,
}

#[async_trait]
impl KeyBlockStore for PostgresKeyBlock<'_> {
    // Prisma's find_unique(where={"token": ...}), through the shared VerificationTokenRepository
    async fn find(&self, hash: &str) -> Result<Option<LiteLLMVerificationToken>, KeyBlockError> {
        let client = StoreTableClient {
            store: self.store,
            attributes: &[TOKEN_TABLE_ATTRIBUTE],
        };
        let repository = VerificationTokenRepository {
            database: Some(WriterPinnedClient::Writer(&client)),
        };
        let table = repository.table().map_err(KeyBlockError::Table)?;
        let found = table
            .find_unique(&KeyHash::from(hash))
            .await
            .map_err(KeyBlockError::Keys)?;
        let Some(row) = found else {
            return Ok(None);
        };
        let JsonData::Object(fields) = row.0 else {
            return Err(KeyBlockError::Decode(TokenDecodeError::NotAnObject));
        };
        decode_mapping(fields)
            .map(Some)
            .map_err(KeyBlockError::Decode)
    }

    async fn update_blocked(
        &self,
        hash: &str,
        blocked: bool,
        now: DateTime<Utc>,
    ) -> Result<Option<UpdatedToken>, KeyBlockError> {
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
        let value: JsonData = serde_json::from_str(text.as_str())
            .map_err(|source| KeyBlockError::Decode(TokenDecodeError::RowJson(source)))?;
        let JsonData::Object(fields) = value else {
            return Err(KeyBlockError::Decode(TokenDecodeError::NotAnObject));
        };
        // a NULL policies column reads as [] the way Prisma's list validator fills it
        let policies = match fields.get("policies") {
            Some(JsonData::Array(items)) => items.clone(),
            Some(_) | None => Vec::new(),
        };
        let token = decode_mapping(fields).map_err(KeyBlockError::Decode)?;
        Ok(Some(UpdatedToken { token, policies }))
    }
}
