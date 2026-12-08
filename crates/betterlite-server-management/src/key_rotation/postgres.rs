use std::convert::Infallible;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::Timestamp;
use betterlite_db::database_replica::pinned::WriterPinnedClient;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_repository::decode::decode_token_record;
use betterlite_db::key_repository::table::columns::TokenColumn;
use betterlite_db::key_repository::table::{
    TOKEN_TABLE_ATTRIBUTE, TokenFilter, TokenValue, TokenWrite,
};
use betterlite_db::key_repository::{TokenRepositoryError, VerificationTokenRepository};
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::postgres_store::table_client::StoreTableClient;
use chrono::{DateTime, Utc};

use super::ports::{DueKeys, ExpiredDeprecatedRows, RotationScheduleWrites, RotationStoreError};

// find_many(where={"auto_rotate": True, "OR": [{"key_rotation_at": None}, {"key_rotation_at": {"lte": now}}]}):
// B722's filter has no OR or comparison, so the due select is raw SQL and decodes through the shared row decoder
const FIND_DUE_SQL: &str = r#"SELECT row_to_json(entry)::TEXT FROM "LiteLLM_VerificationToken" AS entry WHERE entry."auto_rotate" = true AND (entry."key_rotation_at" IS NULL OR entry."key_rotation_at" <= $1::timestamp)"#;

// delete_many(where={"revoke_at": {"lt": now}}), strict so a row revoked at the very instant stays
const DELETE_DEPRECATED_SQL: &str = r#"DELETE FROM "LiteLLM_DeprecatedVerificationToken" AS entry WHERE entry."revoke_at" < $1::timestamp"#;

pub struct PostgresRotationStore<'store> {
    pub store: &'store PostgresStore,
}

// the text a TIMESTAMP(3) column compares against, as the B722 binding writes it
fn stamp(instant: DateTime<Utc>) -> String {
    instant
        .naive_utc()
        .format("%Y-%m-%dT%H:%M:%S%.f")
        .to_string()
}

#[async_trait]
impl DueKeys for PostgresRotationStore<'_> {
    async fn find_due(
        &self,
        now: DateTime<Utc>,
    ) -> Result<Vec<LiteLLMVerificationToken>, RotationStoreError> {
        let client = self
            .store
            .session()
            .await
            .map_err(RotationStoreError::Session)?;
        let rows = client
            .query(FIND_DUE_SQL, &[&stamp(now)])
            .await
            .map_err(|source| RotationStoreError::Query(backend::<Infallible>(source)))?;
        rows.iter()
            .map(|row| {
                let text: String = row
                    .try_get(0)
                    .map_err(|source| RotationStoreError::Query(backend::<Infallible>(source)))?;
                decode_token_record(text.as_bytes()).map_err(RotationStoreError::Decode)
            })
            .collect()
    }
}

#[async_trait]
impl ExpiredDeprecatedRows for PostgresRotationStore<'_> {
    async fn delete_before(&self, now: DateTime<Utc>) -> Result<u64, RotationStoreError> {
        let client = self
            .store
            .session()
            .await
            .map_err(RotationStoreError::Session)?;
        client
            .execute(DELETE_DEPRECATED_SQL, &[&stamp(now)])
            .await
            .map_err(|source| RotationStoreError::Query(backend::<Infallible>(source)))
    }
}

#[async_trait]
impl RotationScheduleWrites for PostgresRotationStore<'_> {
    async fn record(
        &self,
        new_hash: &str,
        rotation_count: i64,
        last_rotation_at: DateTime<Utc>,
        key_rotation_at: DateTime<Utc>,
    ) -> Result<(), RotationStoreError> {
        let client = StoreTableClient {
            store: self.store,
            attributes: &[TOKEN_TABLE_ATTRIBUTE],
        };
        let repository = VerificationTokenRepository {
            database: Some(WriterPinnedClient::Writer(&client)),
        };
        let table = repository.table().map_err(route_failure)?;
        let filter = TokenFilter(vec![(
            TokenColumn::Token,
            TokenValue::Text(new_hash.to_owned()),
        )]);
        let mut write = TokenWrite::default();
        write.0.insert(
            TokenColumn::RotationCount,
            TokenValue::Integer(rotation_count),
        );
        write.0.insert(
            TokenColumn::LastRotationAt,
            TokenValue::Timestamp(Timestamp::Naive(last_rotation_at.naive_utc())),
        );
        write.0.insert(
            TokenColumn::KeyRotationAt,
            TokenValue::Timestamp(Timestamp::Naive(key_rotation_at.naive_utc())),
        );
        let updated = table
            .update(&filter, &write)
            .await
            .map_err(RotationStoreError::Update)?;
        if updated.is_empty() {
            return Err(RotationStoreError::MissingRow);
        }
        Ok(())
    }
}

fn route_failure(error: TokenRepositoryError<Infallible>) -> RotationStoreError {
    match error {
        TokenRepositoryError::Table(error) => RotationStoreError::Update(error),
        TokenRepositoryError::Route(error) => RotationStoreError::Route {
            message: error.to_string(),
        },
    }
}
