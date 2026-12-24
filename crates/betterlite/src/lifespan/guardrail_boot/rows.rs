use std::sync::{Arc, Mutex, PoisonError};

use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_redis::config_sync::publish::{PublishChange, PublishFuture, publish_config_change};
use betterlite_redis::redis_cache::RedisCache;

pub(super) fn live_usage(usage: &Mutex<Option<Arc<RedisCache>>>) -> Option<Arc<RedisCache>> {
    let held = usage.lock().unwrap_or_else(PoisonError::into_inner);
    let cache = held.clone();
    drop(held);
    cache
}

pub(super) fn publish_change(
    usage: Arc<Mutex<Option<Arc<RedisCache>>>>,
) -> PublishChange<TableError> {
    Arc::new(move |object_type: &str| {
        let cache = live_usage(&usage);
        let object = object_type.to_owned();
        let future: PublishFuture<TableError> = Box::pin(async move {
            publish_config_change(cache.as_deref(), &object).await;
            Ok(())
        });
        future
    })
}
