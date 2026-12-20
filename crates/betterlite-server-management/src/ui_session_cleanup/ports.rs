use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use chrono::{DateTime, Utc};

use super::error::{CleanupLockError, ExpiredRowsError, HookError, SessionDeletionError};
use crate::key_delete::caller::DeleteCaller;
use crate::proxy_request_contracts::key::KeyRequest;

// VerificationTokenRepository.find_many over the dashboard team's expired session rows
#[async_trait]
pub trait ExpiredSessionKeyRows: Send + Sync {
    async fn find_expired(
        &self,
        team_id: &str,
        before: DateTime<Utc>,
        take: i64,
    ) -> Result<Vec<LiteLLMVerificationToken>, ExpiredRowsError>;
}

// PodLockManager's lease around one cleanup cycle; LiteLLM skips both acquire and release without a Redis cache
#[async_trait]
pub trait SessionCleanupLock: Send + Sync {
    fn has_cache(&self) -> bool;

    async fn acquire(&self, cronjob_id: &str) -> Result<Option<bool>, CleanupLockError>;

    async fn release(&self, cronjob_id: &str) -> Result<(), CleanupLockError>;
}

// B777's delete_verification_tokens; the auth cache it evicts through stays inside the adapter
#[async_trait]
pub trait VerificationTokenDeleter: Send + Sync {
    async fn delete(
        &self,
        tokens: &[String],
        caller: &DeleteCaller,
        litellm_changed_by: Option<&str>,
    ) -> Result<SessionDeletion, SessionDeletionError>;
}

#[derive(Debug, Clone)]
pub struct SessionDeletion {
    pub response: JsonData,
    pub rows: Vec<LiteLLMVerificationToken>,
}

// B784's async_key_deleted_hook, awaited after the deletion has committed
pub struct DeletedKeyHookCall<'call> {
    pub request: &'call KeyRequest,
    pub rows: &'call [LiteLLMVerificationToken],
    pub response: &'call JsonData,
    pub caller: &'call DeleteCaller,
    pub litellm_changed_by: Option<&'call str>,
}

#[async_trait]
pub trait DeletedKeyHook: Send + Sync {
    async fn deleted(&self, call: DeletedKeyHookCall<'_>) -> Result<(), HookError>;
}

pub trait CleanupClock: Send + Sync {
    fn now(&self) -> DateTime<Utc>;
}

// datetime.now(timezone.utc)
#[derive(Debug, Clone, Copy)]
pub struct SystemCleanupClock;

impl CleanupClock for SystemCleanupClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}
