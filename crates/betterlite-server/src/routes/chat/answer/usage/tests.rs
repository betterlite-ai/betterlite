#![cfg(test)]

use std::mem;
use std::sync::Mutex;
use std::time::Duration;

use betterlite_router::router_observations::counter::CounterSink as _;

use super::SharedUsage;
use crate::proxy_logging::testing::proxy_logging;

#[tokio::test]
async fn shared_usage_keeps_whole_counts() {
    let proxy = proxy_logging().unwrap();
    let cache = proxy.logging.internal_usage_cache();
    let counters = SharedUsage {
        cache: &cache,
        pending: Mutex::new(Vec::new()),
    };
    let key = "test-router-usage";
    let ttl = Duration::from_secs(60);
    assert_eq!(counters.read(key), None);
    counters.write(key, 3, Some(ttl));
    assert_eq!(counters.read(key), Some(3));
    counters.increment(key, 4, ttl).unwrap();
    let batch = mem::take(&mut *counters.pending.lock().unwrap());
    assert_eq!(batch[0].ttl, Some(60));
    let updated = cache
        .async_increment_cache_pipeline(&batch, false)
        .await
        .unwrap();
    assert_eq!(updated.len(), 1);
    assert_eq!(counters.read(key), Some(7));
}
