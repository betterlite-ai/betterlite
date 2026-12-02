use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use betterlite_auth::auth_key_lookup::jwt::{JwtError, JwtMappingSource};
use betterlite_auth::auth_read::jwt_rows::{JwtMappingFilter, JwtMappingRow};
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use tokio::task::yield_now;

use super::log::EffectLog;
use super::memory::{FailurePoint, token_text};
use crate::key_events::types::KeyEventCaller;
use crate::user_bulk_delete::audit::{DeletedKeyAudit, UserAuditFailure, UserDeletionAudit};
use crate::user_bulk_delete::error::UserBatchError;
use crate::user_bulk_delete::invalidation::{BatchInvalidation, InvalidationFailure};
use betterlite_server_base::audit_events::identity::CallerIdentity;

pub struct RecordingJwt {
    pub effects: EffectLog,
    pub mappings: Vec<JwtMappingRow>,
}

#[async_trait]
impl JwtMappingSource for RecordingJwt {
    async fn find_active_mapping(
        &self,
        _filter: &JwtMappingFilter,
    ) -> Result<Option<JwtMappingRow>, JwtError> {
        Ok(None)
    }

    async fn mappings_for_tokens(
        &self,
        hashed_tokens: &[String],
    ) -> Result<Vec<JwtMappingRow>, JwtError> {
        self.effects
            .push(format!("jwt:{}", hashed_tokens.join(",")));
        Ok(self
            .mappings
            .iter()
            .filter(|row| hashed_tokens.contains(&row.token))
            .cloned()
            .collect())
    }
}

pub struct RecordingInvalidation {
    pub effects: EffectLog,
    pub failures: BTreeSet<FailurePoint>,
}

impl RecordingInvalidation {
    fn record(
        &self,
        point: FailurePoint,
        prefix: &str,
        values: &[String],
    ) -> Result<(), InvalidationFailure> {
        if self.failures.contains(&point) {
            return Err(InvalidationFailure);
        }
        for value in values {
            self.effects.push(format!("{prefix}:{value}"));
        }
        Ok(())
    }
}

#[async_trait]
impl BatchInvalidation for RecordingInvalidation {
    async fn delete_key_objects(
        &self,
        hashed_tokens: &[String],
    ) -> Result<(), InvalidationFailure> {
        self.record(FailurePoint::CacheDelete, "cache-delete", hashed_tokens)
    }

    async fn evict_and_broadcast(&self, cache_keys: &[String]) -> Result<(), InvalidationFailure> {
        self.record(FailurePoint::Broadcast, "broadcast", cache_keys)
    }
}

pub struct RecordingKeyAudit {
    pub effects: EffectLog,
    pub failures: BTreeSet<FailurePoint>,
}

impl DeletedKeyAudit for RecordingKeyAudit {
    fn schedule_deleted(
        &self,
        keys: &[LiteLLMVerificationToken],
        _caller: &KeyEventCaller,
        changed_by: Option<&str>,
    ) -> Result<(), UserBatchError> {
        if self.failures.contains(&FailurePoint::KeyAudit) {
            return Err(UserBatchError::MissingRow);
        }
        for key in keys {
            self.effects.push(format!(
                "key-audit:{}:{}",
                token_text(key),
                changed_by.unwrap_or_default()
            ));
        }
        Ok(())
    }
}

pub struct RecordingUserAudit {
    pub effects: EffectLog,
    pub fail_user: Option<String>,
    pub in_flight: AtomicUsize,
    pub peak: AtomicUsize,
}

#[async_trait]
impl UserDeletionAudit for RecordingUserAudit {
    async fn create_deleted_user_audit(
        &self,
        user: &LiteLLMUserTable,
        _caller: &CallerIdentity,
        admin_name: Option<&str>,
        changed_by: Option<&str>,
    ) -> Result<(), UserAuditFailure> {
        let in_flight = self.in_flight.fetch_add(1, Ordering::SeqCst);
        self.peak
            .fetch_max(in_flight.saturating_add(1), Ordering::SeqCst);
        self.effects.push(format!(
            "user-audit:{}:deleted:{}:{}",
            user.user_id,
            changed_by.unwrap_or_default(),
            admin_name.unwrap_or_default()
        ));
        yield_now().await;
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        if self.fail_user.as_deref() == Some(user.user_id.as_str()) {
            return Err(UserAuditFailure::Sink);
        }
        Ok(())
    }
}
