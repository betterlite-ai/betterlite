use async_trait::async_trait;
use betterlite_db::database_replica::pinned::WriterPinnedClient;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::key_hash::KeyHash;
use betterlite_db::key_repository::VerificationTokenRepository;
use betterlite_db::key_repository::table::TOKEN_TABLE_ATTRIBUTE;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::postgres_store::table_client::StoreTableClient;

use super::error::{KeyListFiltersError, KeyListReadError};
use super::ports::KeyListFiltersStore;
use crate::spend::tag_reports::store::{PostgresTagReportStore, TagReportStore as _};

pub struct PostgresKeyListFiltersStore {
    pub store: PostgresStore,
}

#[async_trait]
impl KeyListFiltersStore for PostgresKeyListFiltersStore {
    async fn user_row(
        &self,
        user_id: &str,
    ) -> Result<Option<LiteLLMUserTable>, KeyListFiltersError> {
        let reports = PostgresTagReportStore {
            store: self.store.clone(),
        };
        reports
            .user(user_id)
            .await
            .map_err(|error| KeyListFiltersError::Read(KeyListReadError::User(error)))
    }

    async fn key_by_hash(
        &self,
        key_hash: &KeyHash,
    ) -> Result<Option<LiteLLMVerificationToken>, KeyListFiltersError> {
        let client = StoreTableClient {
            store: &self.store,
            attributes: &[TOKEN_TABLE_ATTRIBUTE],
        };
        let repository = VerificationTokenRepository {
            database: Some(WriterPinnedClient::Writer(&client)),
        };
        let rows = repository
            .find_many_in(vec![key_hash.clone()])
            .await
            .map_err(|error| KeyListFiltersError::Read(KeyListReadError::Key(error)))?;
        Ok(rows.into_iter().next())
    }
}
