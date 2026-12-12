#![cfg(test)]

use crate::key_management::error::{CaughtFailure, DetailValue};
use crate::key_patch_fields::Row;
use crate::key_patch_fields::error::KeyPatchError;
use crate::key_update::ports::{UpdateEffects, WriteMode};
use async_trait::async_trait;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_server_base::key_fields::decode::decode_key_request;
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use rust_decimal::Decimal;
use secrecy::ExposeSecret as _;
use std::sync::{Mutex, PoisonError};

pub(super) fn request(text: &str) -> UpdateKeyRequest {
    let decoded = decode_key_request(text.as_bytes()).unwrap();
    UpdateKeyRequest::read(&decoded).unwrap()
}

pub(super) struct Harness {
    pub fail: Option<&'static str>,
    pub response: Option<Row>,
    pub existing: LiteLLMVerificationToken,
    pub events: Mutex<Vec<&'static str>>,
    pub spend: Mutex<Vec<(Decimal, u64)>>,
    pub redis: bool,
}

impl Default for Harness {
    fn default() -> Self {
        Self {
            fail: None,
            response: Some(Row::new()),
            existing: serde_json::from_str(&format!(
                r#"{{"token":"{}","key_alias":"old"}}"#,
                hash_token("sk-original")
            ))
            .unwrap(),
            events: Mutex::new(Vec::new()),
            spend: Mutex::new(Vec::new()),
            redis: true,
        }
    }
}

impl Harness {
    pub(super) fn failing(stage: &'static str) -> Self {
        Self {
            fail: Some(stage),
            response: Some(Row::new()),
            existing: serde_json::from_str(&format!(
                r#"{{"token":"{}","key_alias":"old"}}"#,
                hash_token("sk-original")
            ))
            .unwrap(),
            events: Mutex::new(Vec::new()),
            spend: Mutex::new(Vec::new()),
            redis: true,
        }
    }

    pub(super) fn with_response(response: Option<Row>) -> Self {
        let mut harness = Self::failing("unused");
        harness.fail = None;
        harness.response = response;
        harness
    }

    pub(super) fn without_redis() -> Self {
        let mut harness = Self::failing("unused");
        harness.fail = None;
        harness.redis = false;
        harness
    }

    fn record_spend(&self, counter: &str, value: Decimal, ttl: u64) {
        assert_eq!(counter, format!("spend:key:{}", hash_token("sk-original")));
        self.spend.lock().unwrap().push((value, ttl));
    }

    fn record(&self, stage: &'static str) -> Result<(), CaughtFailure> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(stage);
        if self.fail == Some(stage) {
            return Err(CaughtFailure::Http {
                status: 403,
                detail: DetailValue::Text(stage.to_owned()),
            });
        }
        Ok(())
    }
}

#[async_trait]
impl UpdateEffects for Harness {
    async fn resolve(
        &self,
        _data: &UpdateKeyRequest,
    ) -> Result<LiteLLMVerificationToken, CaughtFailure> {
        self.record("resolve")?;
        Ok(self.existing.clone())
    }
    async fn authorize(
        &self,
        _data: &mut UpdateKeyRequest,
        _existing: &LiteLLMVerificationToken,
    ) -> Result<(), CaughtFailure> {
        self.record("authorize")
    }
    async fn update_hook(&self, data: &UpdateKeyRequest) -> Result<(), CaughtFailure> {
        assert!(
            data.base
                .key_fields
                .key
                .as_ref()
                .and_then(Option::as_ref)
                .is_some()
        );
        self.record("update_hook")
    }
    fn upperbound(&self, _data: &UpdateKeyRequest) -> Result<(), CaughtFailure> {
        self.record("upperbound")
    }
    async fn prepare(
        &self,
        data: &UpdateKeyRequest,
        _existing: &LiteLLMVerificationToken,
    ) -> Result<Row, CaughtFailure> {
        self.record("prepare")?;
        let mut fields = data.project().map_err(KeyPatchError::from)?.supplied;
        fields.remove("key");
        Ok(fields)
    }
    fn alias(&self, _alias: Option<&str>) -> Result<(), CaughtFailure> {
        self.record("alias")
    }
    async fn unique(
        &self,
        _alias: Option<&str>,
        _existing: &LiteLLMVerificationToken,
    ) -> Result<(), CaughtFailure> {
        self.record("unique")
    }
    fn rotate(
        &self,
        _values: &mut Row,
        _existing: &LiteLLMVerificationToken,
    ) -> Result<(), CaughtFailure> {
        self.record("rotation")
    }
    async fn policy(
        &self,
        _data: &UpdateKeyRequest,
        _existing: &LiteLLMVerificationToken,
        _values: &Row,
    ) -> Result<(), CaughtFailure> {
        self.record("policy")
    }
    fn database(&self) -> Result<(), CaughtFailure> {
        if self.fail == Some("database") {
            return Err(CaughtFailure::Failure {
                class: "Exception",
                message: "No database".to_owned(),
            });
        }
        Ok(())
    }
    async fn permission(
        &self,
        _values: &mut Row,
        _existing: &LiteLLMVerificationToken,
    ) -> Result<(), CaughtFailure> {
        self.record("permission")
    }
    async fn write(
        &self,
        _data: &UpdateKeyRequest,
        _existing: &LiteLLMVerificationToken,
        _values: Row,
        mode: WriteMode,
    ) -> Result<Option<Row>, CaughtFailure> {
        self.record(match mode {
            WriteMode::SoftBudget => "transaction",
            WriteMode::Ordinary => "ordinary",
        })?;
        Ok(self.response.clone())
    }
    async fn permissions_changed(
        &self,
        _old: Option<&str>,
        _new: Option<&str>,
    ) -> Result<(), CaughtFailure> {
        self.record("permission_cache")
    }
    async fn evict(&self, hash: &str) -> Result<(), CaughtFailure> {
        assert_eq!(hash.len(), 64);
        self.record("key_cache")
    }
    async fn groups(
        &self,
        _data: &UpdateKeyRequest,
        _existing: &LiteLLMVerificationToken,
        _hash: &str,
    ) -> Result<(), CaughtFailure> {
        self.record("groups")
    }
    fn memory(&self, counter: &str, value: Decimal, ttl: u64) -> Result<(), CaughtFailure> {
        self.record_spend(counter, value, ttl);
        self.record("memory")
    }
    fn has_redis(&self) -> bool {
        self.redis
    }
    async fn redis(&self, counter: &str, value: Decimal, ttl: u64) -> Result<(), CaughtFailure> {
        self.record_spend(counter, value, ttl);
        self.record("redis")
    }
    fn enqueue(
        &self,
        data: UpdateKeyRequest,
        _existing: LiteLLMVerificationToken,
        _response: &Option<Row>,
    ) {
        assert!(
            !data
                .base
                .key_fields
                .key
                .as_ref()
                .and_then(Option::as_ref)
                .unwrap()
                .expose_secret()
                .is_empty()
        );
        self.events.lock().unwrap().push("event");
    }
}
