use std::sync::Arc;

use betterlite_redis::cache_primitives::protocol::RedisScalar;
use betterlite_redis::list_operations::results::LpopResult;
use betterlite_redis::redis_cache::RedisCache;

use crate::queues::pod_lock::LockCache;
use crate::queues::pod_lock::PodLockManager;

use super::GATEWAY_REQUESTS_BUFFER_KEY;
use super::GatewayRequestRedisError;
use super::GatewayRequestsLease;
use super::GatewayRequestsList;
use super::LeaseFuture;
use super::ListFuture;

// the transaction buffer Redis, whose list operations hold the buffer key
pub struct RedisGatewayRequestsList {
    pub cache: Arc<RedisCache>,
}

impl GatewayRequestsList for RedisGatewayRequestsList {
    // A live list needs a running Redis, which the db tests fake at the GatewayRequestsList seam.
    #[cfg_attr(test, mutants::skip)]
    fn append<'call>(&'call self, entry: &'call str) -> ListFuture<'call, ()> {
        Box::pin(async move {
            let values = [RedisScalar::Text(entry.to_owned())];
            let _pushed = self
                .cache
                .lists
                .async_rpush(GATEWAY_REQUESTS_BUFFER_KEY, &values)
                .await
                .map_err(|source| GatewayRequestRedisError::List {
                    operation: "async_rpush",
                    source,
                })?;
            Ok(())
        })
    }

    // A live list needs a running Redis, which the db tests fake at the GatewayRequestsList seam.
    #[cfg_attr(test, mutants::skip)]
    fn take(&self, count: usize) -> ListFuture<'_, Vec<String>> {
        Box::pin(async move {
            let requested = i64::try_from(count).unwrap_or(i64::MAX);
            let popped = self
                .cache
                .lists
                .async_lpop(GATEWAY_REQUESTS_BUFFER_KEY, Some(requested))
                .await
                .map_err(|source| GatewayRequestRedisError::List {
                    operation: "async_lpop",
                    source,
                })?;
            Ok(text_entries(popped))
        })
    }
}

pub(super) fn text_entries(popped: LpopResult) -> Vec<String> {
    match popped {
        LpopResult::Missing => Vec::new(),
        LpopResult::Item(text) => vec![text],
        LpopResult::Items(texts) => texts,
        LpopResult::ItemBytes(bytes) => decode_text(bytes).into_iter().collect(),
        LpopResult::ItemsBytes(values) => values.into_iter().filter_map(decode_text).collect(),
    }
}

fn decode_text(bytes: Vec<u8>) -> Option<String> {
    match String::from_utf8(bytes) {
        Ok(text) => Some(text),
        Err(error) => {
            tracing::warn!(
                "Gateway request tracking - dropped a buffered entry that is not UTF-8: {error}"
            );
            None
        }
    }
}

pub struct PodLockLease<Cache: LockCache> {
    pub manager: Arc<PodLockManager<Cache>>,
}

impl<Cache: LockCache> GatewayRequestsLease for PodLockLease<Cache> {
    // A live lease needs a running Redis, which the db tests fake at the GatewayRequestsLease seam.
    #[cfg_attr(test, mutants::skip)]
    fn acquire<'call>(&'call self, job: &'call str) -> LeaseFuture<'call> {
        Box::pin(async move { self.manager.acquire_lock(job, None, true).await })
    }
}
