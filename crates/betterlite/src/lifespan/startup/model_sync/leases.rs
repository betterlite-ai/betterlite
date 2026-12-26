#![allow(
    clippy::disallowed_types,
    reason = "SpendLeases carries the lock events slot, which the server fills once it installs its logging wiring"
)]

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use betterlite_config::spend_queue::{SpendQueueError, load_spend_queue_settings};
use betterlite_db::queues::pod_lock::PodLockManager;
use betterlite_db::queues::pod_lock::cache::RedisLockCache;
use betterlite_db::queues::pod_lock::owner::{PodId, PodOwnerError};
use betterlite_logging::logging_service_events::pipeline::ServicePipeline;
use betterlite_logging::logging_service_events::pod_lock::PipelineSlot;
use betterlite_redis::redis_cache::RedisCache;
use uuid::Uuid;

mod tests;

#[derive(Debug, thiserror::Error)]
pub enum SpendLeasesError {
    #[error("the cron job lock TTL could not be read")]
    Settings(#[from] SpendQueueError),
    #[error("the pod lock owner could not be made")]
    Owner(#[from] PodOwnerError),
}

// DBSpendUpdateWriter's one PodLockManager: every locked job and the spend flush leader lease share its pod owner.
pub struct SpendLeases {
    pub manager: Arc<PodLockManager<RedisLockCache>>,
    pub events: Arc<OnceLock<Arc<ServicePipeline>>>,
}

// update_values attaches the startup Redis only when there is one; without it acquire_lock answers None and the jobs run unlocked.
pub fn spend_leases(
    redis: Option<Arc<RedisCache>>,
    environment: &BTreeMap<String, String>,
) -> Result<SpendLeases, SpendLeasesError> {
    let settings = load_spend_queue_settings(environment)?;
    let events = Arc::new(OnceLock::new());
    let manager = PodLockManager::new(
        redis.map(|cache| Arc::new(RedisLockCache { cache })),
        settings.default_lock_ttl_seconds,
        Arc::new(PipelineSlot {
            pipeline: Arc::clone(&events),
        }),
        PodId::try_from(Uuid::new_v4())?,
    );
    Ok(SpendLeases {
        manager: Arc::new(manager),
        events,
    })
}
