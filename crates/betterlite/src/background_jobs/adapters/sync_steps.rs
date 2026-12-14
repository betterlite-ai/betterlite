use std::sync::Arc;

use async_trait::async_trait;
use betterlite_redis::redis_cache::RedisCache;

use super::super::ports::DeploymentSyncSteps;
use crate::deployment_sync::DeploymentSync;
use crate::deployment_sync::ports::DatabaseHandle;

pub struct SyncSteps {
    sync: Arc<DeploymentSync>,
    database: DatabaseHandle,
    redis: Option<Arc<RedisCache>>,
}

impl SyncSteps {
    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B10299 builds this port through its fixed constructor
    pub const fn new(
        sync: Arc<DeploymentSync>,
        database: DatabaseHandle,
        redis: Option<Arc<RedisCache>>,
    ) -> Self {
        Self {
            sync,
            database,
            redis,
        }
    }
}

#[async_trait]
impl DeploymentSyncSteps for SyncSteps {
    async fn add_deployment(&self) {
        let _outcome = self.sync.add_deployment(Some(self.database.client())).await;
    }

    fn start_config_sync(&self) {
        self.sync
            .start_config_sync(Some(self.database.clone()), self.redis.as_ref());
    }
}
