use async_trait::async_trait;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use rust_decimal::Decimal;
use secrecy::SecretString;

use crate::key_management::error::CaughtFailure;
use crate::key_patch_fields::Row;

#[derive(Clone, Copy)]
pub enum WriteMode {
    Ordinary,
    SoftBudget,
}

#[async_trait]
pub trait UpdateEffects: Send + Sync {
    async fn resolve(
        &self,
        data: &UpdateKeyRequest,
    ) -> Result<LiteLLMVerificationToken, CaughtFailure>;
    async fn authorize(
        &self,
        data: &mut UpdateKeyRequest,
        existing: &LiteLLMVerificationToken,
    ) -> Result<(), CaughtFailure>;
    async fn update_hook(&self, data: &UpdateKeyRequest) -> Result<(), CaughtFailure>;
    fn upperbound(&self, data: &UpdateKeyRequest) -> Result<(), CaughtFailure>;
    async fn prepare(
        &self,
        data: &UpdateKeyRequest,
        existing: &LiteLLMVerificationToken,
    ) -> Result<Row, CaughtFailure>;
    fn alias(&self, alias: Option<&str>) -> Result<(), CaughtFailure>;
    async fn unique(
        &self,
        alias: Option<&str>,
        existing: &LiteLLMVerificationToken,
    ) -> Result<(), CaughtFailure>;
    fn rotate(
        &self,
        values: &mut Row,
        existing: &LiteLLMVerificationToken,
    ) -> Result<(), CaughtFailure>;
    async fn policy(
        &self,
        data: &UpdateKeyRequest,
        existing: &LiteLLMVerificationToken,
        values: &Row,
    ) -> Result<(), CaughtFailure>;
    fn database(&self) -> Result<(), CaughtFailure>;
    async fn permission(
        &self,
        values: &mut Row,
        existing: &LiteLLMVerificationToken,
    ) -> Result<(), CaughtFailure>;
    async fn write(
        &self,
        data: &UpdateKeyRequest,
        existing: &LiteLLMVerificationToken,
        values: Row,
        mode: WriteMode,
    ) -> Result<Option<Row>, CaughtFailure>;
    async fn permissions_changed(
        &self,
        old: Option<&str>,
        new: Option<&str>,
    ) -> Result<(), CaughtFailure>;
    async fn evict(&self, hash: &str) -> Result<(), CaughtFailure>;
    async fn groups(
        &self,
        data: &UpdateKeyRequest,
        existing: &LiteLLMVerificationToken,
        hash: &str,
    ) -> Result<(), CaughtFailure>;
    fn memory(&self, counter: &str, value: Decimal, ttl: u64) -> Result<(), CaughtFailure>;
    fn has_redis(&self) -> bool;
    async fn redis(&self, counter: &str, value: Decimal, ttl: u64) -> Result<(), CaughtFailure>;
    fn enqueue(
        &self,
        data: UpdateKeyRequest,
        existing: LiteLLMVerificationToken,
        response: &Option<Row>,
    );
}

pub struct Prepared {
    pub data: UpdateKeyRequest,
    pub existing: LiteLLMVerificationToken,
    pub key: SecretString,
    pub values: Row,
}
