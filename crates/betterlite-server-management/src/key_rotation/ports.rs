use std::convert::Infallible;

use async_trait::async_trait;
use betterlite_db::database_replica::routing::RouteError;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_repository::decode::TokenDecodeError;
use betterlite_db::key_repository::table::TokenTableError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::queues::pod_lock::{PodLockManager, cache::RedisLockCache};
use betterlite_server_base::key_fields::regenerate::RegenerateKeyRequest;
use chrono::{DateTime, Utc};

use crate::key_create_caller::CreateCaller;
use crate::key_events::types::RotatedEvent;
use crate::key_management::error::CaughtFailure;
use crate::key_regenerate::ports::Regenerated;

#[derive(Debug, thiserror::Error)]
pub enum RotationStoreError {
    #[error("the database session could not be opened")]
    Session(#[from] DbError),
    #[error("the key rotation query failed")]
    Query(#[source] DbError<Infallible>),
    #[error("a stored key row is invalid")]
    Decode(#[source] TokenDecodeError),
    #[error("the key rotation update failed")]
    Update(#[source] TokenTableError),
    #[error("the new key row disappeared before its schedule write")]
    MissingRow,
    #[error("the key table route failed")]
    Route(#[source] RouteError<Infallible>),
}

// VerificationTokenRepository.find_many(where={"auto_rotate": True, "OR": [...]})
#[async_trait]
pub trait DueKeys: Send + Sync {
    async fn find_due(
        &self,
        now: DateTime<Utc>,
    ) -> Result<Vec<LiteLLMVerificationToken>, RotationStoreError>;
}

// DeprecatedVerificationTokenRepository.delete_many(where={"revoke_at": {"lt": now}})
#[async_trait]
pub trait ExpiredDeprecatedRows: Send + Sync {
    async fn delete_before(&self, now: DateTime<Utc>) -> Result<u64, RotationStoreError>;
}

// the second write: on the NEW token, rotation_count, last_rotation_at and key_rotation_at
#[async_trait]
pub trait RotationScheduleWrites: Send + Sync {
    async fn record(
        &self,
        new_hash: &str,
        rotation_count: i64,
        last_rotation_at: DateTime<Utc>,
        key_rotation_at: DateTime<Utc>,
    ) -> Result<(), RotationStoreError>;
}

// B070's lease around one cycle; a manager without a Redis cache skips both acquire and release
#[async_trait]
pub trait RotationLock: Send + Sync {
    fn has_cache(&self) -> bool;
    async fn acquire(&self, cronjob_id: &str, ttl: i64) -> Option<bool>;
    async fn release(&self, cronjob_id: &str);
}

// proxy_server reuses the spend writer's pod lock, so the job leases through B070's manager rather than a second one.
#[async_trait]
impl RotationLock for PodLockManager<RedisLockCache> {
    #[cfg_attr(test, mutants::skip)]
    fn has_cache(&self) -> bool {
        self.cache.is_some()
    }
    #[cfg_attr(test, mutants::skip)]
    async fn acquire(&self, cronjob_id: &str, ttl: i64) -> Option<bool> {
        self.acquire_lock(cronjob_id, Some(ttl), true).await
    }
    #[cfg_attr(test, mutants::skip)]
    async fn release(&self, cronjob_id: &str) {
        self.release_lock(cronjob_id).await;
    }
}

// regenerate_key_fn as the scheduled job calls it, with B2314's internal jobs principal as the caller
#[async_trait]
pub trait KeyRegenerator: Send + Sync {
    async fn regenerate(
        &self,
        request: &RegenerateKeyRequest,
        existing: &LiteLLMVerificationToken,
        caller: &CreateCaller,
        changed_by: &str,
    ) -> Result<Regenerated, CaughtFailure>;
}

// KeyManagementEventHooks.async_key_rotated_hook, after the schedule write and only for a typed response
#[async_trait]
pub trait RotatedHook: Send + Sync {
    async fn rotated(
        &self,
        event: RotatedEvent,
        caller: &CreateCaller,
        changed_by: &str,
    ) -> Result<(), CaughtFailure>;
}

pub trait RotationClock: Send + Sync {
    fn now(&self) -> DateTime<Utc>;
}

#[derive(Debug, Clone, Copy)]
pub struct SystemRotationClock;

impl RotationClock for SystemRotationClock {
    #[cfg_attr(test, mutants::skip)]
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}
