use super::error::JwtMappingStoreError;
use super::types::{CreateJwtMapping, JwtMappingChange, JwtMappingRow};

#[async_trait::async_trait]
pub trait JwtMappingStore: Send + Sync {
    async fn create(&self, new: CreateJwtMapping) -> Result<JwtMappingRow, JwtMappingStoreError>;

    async fn find_unique(&self, id: &str) -> Result<Option<JwtMappingRow>, JwtMappingStoreError>;

    async fn update(
        &self,
        id: &str,
        change: JwtMappingChange,
    ) -> Result<Option<JwtMappingRow>, JwtMappingStoreError>;

    async fn delete(&self, id: &str) -> Result<(), JwtMappingStoreError>;

    async fn find_many(
        &self,
        skip: i64,
        take: i64,
    ) -> Result<Vec<JwtMappingRow>, JwtMappingStoreError>;

    async fn count(&self) -> Result<i64, JwtMappingStoreError>;
}

pub mod postgres;
