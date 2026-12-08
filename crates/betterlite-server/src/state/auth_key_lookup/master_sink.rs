use std::sync::Arc;

use betterlite_auth::auth_key_lookup::cache::KeyCacheWriter;
use betterlite_auth::master_database_auth::ports::MasterKeyCacheSink;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use tokio_util::task::TaskTracker;

// asyncio.create_task(_cache_key_object(...)): the master record's copy is written beside the request, never awaited by it.
pub(crate) struct CachedMasterKey {
    pub(super) writer: Arc<dyn KeyCacheWriter>,
    pub(super) tasks: TaskTracker,
}

impl MasterKeyCacheSink for CachedMasterKey {
    fn schedule(&self, hashed_token: String, token: &UserAPIKeyAuth) {
        let writer = Arc::clone(&self.writer);
        let mut record = token.clone();
        drop(self.tasks.spawn(async move {
            if let Err(error) = writer.write_key(&hashed_token, &mut record).await {
                tracing::error!(%error, "the master key record could not be written to the cache");
            }
        }));
    }
}
