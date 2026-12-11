use super::super::super::{BulkRuntime, error::BulkError, request::Item, rows, selection::Query};
use crate::key_patch_fields::Row;
use crate::key_update_write::fixtures::harness::Harness;
use async_trait::async_trait;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use secrecy::SecretString;

pub(crate) struct PostgresRuntime(pub(crate) Harness);
#[async_trait]
impl BulkRuntime for PostgresRuntime {
    async fn update(
        &self,
        item: &Item,
        existing: Option<LiteLLMVerificationToken>,
    ) -> Result<Row, BulkError> {
        assert!(existing.is_none());
        let document = serde_json::to_string(&item.fields.json).unwrap();
        self.0.run(&document).await.map_err(BulkError::from)
    }
    async fn refetch(&self, key: &SecretString) -> Result<Option<Row>, BulkError> {
        rows::refetch(Some(self.0.database.prisma()), key).await
    }
    async fn select(&self, selection: Query<'_>) -> Result<Vec<rows::StoredKey>, BulkError> {
        rows::select(Some(self.0.database.prisma()), selection).await
    }
    async fn authorize(&self, _anchor: &LiteLLMVerificationToken) -> Result<(), BulkError> {
        panic!("ordinary bulk has already checked proxy admin")
    }
}
