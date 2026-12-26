use std::sync::Arc;

use betterlite_auth::auth_cache::AuthCache;
use betterlite_auth::auth_cache::backend::AuthCacheTier;
use betterlite_auth::auth_pubsub::eviction::LocalEviction;
use betterlite_redis::redis_cache::RedisCache;

use super::super::ports::AuthInvalidation;
use crate::deployment_sync::DeploymentSync;

pub struct AuthPubSub<T: AuthCacheTier + 'static> {
    sync: Arc<DeploymentSync>,
    redis: Option<Arc<RedisCache>>,
    user_cache: Arc<AuthCache<T>>,
    additional: Vec<Arc<T::Memory>>,
    evictions: Vec<Arc<dyn LocalEviction>>,
}

impl<T: AuthCacheTier + 'static> AuthPubSub<T> {
    #[must_use]
    pub const fn new(
        sync: Arc<DeploymentSync>,
        redis: Option<Arc<RedisCache>>,
        user_cache: Arc<AuthCache<T>>,
        additional: Vec<Arc<T::Memory>>,
        evictions: Vec<Arc<dyn LocalEviction>>,
    ) -> Self {
        Self {
            sync,
            redis,
            user_cache,
            additional,
            evictions,
        }
    }
}

impl<T> AuthInvalidation for AuthPubSub<T>
where
    T: AuthCacheTier + 'static,
    T::Memory: 'static,
{
    fn start(&self) {
        self.sync.start_auth_invalidation(
            self.redis.as_ref(),
            Arc::clone(&self.user_cache),
            self.additional.clone(),
            self.evictions.clone(),
        );
    }
}
