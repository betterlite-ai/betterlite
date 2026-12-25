use async_trait::async_trait;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::audit_events::sink::{AuditEventSink, ObjectAuditLog};
use secrecy::SecretString;

use super::error::{StoreError, UiSessionError};
use crate::password_policy::breach::BreachChecker;
use crate::password_policy::error::PasswordError;
use crate::password_policy::hashing::{PasswordHasher, SaltSource};

// LiteLLM's UserRepository table actions this task reads and writes.
#[async_trait]
pub trait UserPasswords: Send + Sync {
    async fn stored_password(&self, user_id: &str) -> Result<Option<String>, UiSessionError>;

    async fn write_password(&self, user_id: &str, hash: &str) -> Result<(), UiSessionError>;
}

// find_many, find_unique and delete_many over the UI session rows.
#[async_trait]
pub trait UiSessionRows: Send + Sync {
    async fn sessions_for_user(
        &self,
        user_id: &str,
    ) -> Result<Vec<LiteLLMVerificationToken>, UiSessionError>;

    async fn find_session(
        &self,
        hashed_token: &str,
    ) -> Result<Option<LiteLLMVerificationToken>, UiSessionError>;

    async fn delete_sessions(&self, hashed_tokens: &[String]) -> Result<(), UiSessionError>;
}

// _persist_deleted_verification_tokens: B10129 owns the archived row shape.
#[async_trait]
pub trait SessionArchive: Send + Sync {
    async fn archive(
        &self,
        rows: &[LiteLLMVerificationToken],
        caller: &CallerIdentity,
        litellm_changed_by: Option<&str>,
    ) -> Result<(), UiSessionError>;
}

// delete_cache_key_objects: B734 owns the eviction and its warning policy.
#[async_trait]
pub trait SessionEviction: Send + Sync {
    async fn evict(&self, hashed_tokens: &[String]) -> Result<(), UiSessionError>;
}

// hash_password and verify_password, B786's formats.
#[async_trait]
pub trait PasswordHashing: Send + Sync {
    async fn hash_password(&self, password: &SecretString) -> Result<String, UiSessionError>;

    async fn verify_password(&self, password: &SecretString, stored: &str) -> bool;
}

// validate_password_policy and validate_password_not_breached, B786's checks.
#[async_trait]
pub trait BreachScreening: Send + Sync {
    async fn validate_password_not_breached(
        &self,
        password: &SecretString,
    ) -> Result<(), PasswordError>;
}

// create_object_audit_log, B2330's sink.
#[async_trait]
pub trait UiSessionAudit: Send + Sync {
    async fn create_object_audit_log(&self, entry: ObjectAuditLog<'_>);
}

#[async_trait]
impl<S: SaltSource> PasswordHashing for PasswordHasher<S> {
    async fn hash_password(&self, password: &SecretString) -> Result<String, UiSessionError> {
        self.hash(password)
            .await
            .map_err(|error| UiSessionError::from(StoreError::new(error, false)))
    }

    async fn verify_password(&self, password: &SecretString, stored: &str) -> bool {
        self.verify(password, stored).await
    }
}

#[async_trait]
impl BreachScreening for BreachChecker {
    async fn validate_password_not_breached(
        &self,
        password: &SecretString,
    ) -> Result<(), PasswordError> {
        self.validate_not_breached(password).await
    }
}

// Without a built client the check fails open, as B786's HIBP outage policy does.
#[async_trait]
impl BreachScreening for Option<BreachChecker> {
    async fn validate_password_not_breached(
        &self,
        password: &SecretString,
    ) -> Result<(), PasswordError> {
        match self {
            Some(checker) => checker.validate_not_breached(password).await,
            None => Ok(()),
        }
    }
}

#[async_trait]
impl UiSessionAudit for AuditEventSink {
    async fn create_object_audit_log(&self, entry: ObjectAuditLog<'_>) {
        self.create_object_audit_log(entry).await;
    }
}
