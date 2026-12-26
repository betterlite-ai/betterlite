use std::sync::{Arc, Mutex, PoisonError};

use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings};
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rstest::rstest;

use crate::complexity_sessions::ports::SessionPinCache;

const KEY: &str = "complexity_router_session:tiered:session-1";

// _session_affinity_cache_value's pin goes through Router.cache and lives for the configured ttl
#[rstest]
#[case::read_before_the_ttl(59.0_f64, true)]
#[case::gone_after_the_ttl(61.0_f64, false)]
#[tokio::test]
async fn automatic_router_pipeline_behaviors(#[case] elapsed: f64, #[case] kept: bool) {
    let now = Arc::new(Mutex::new(0.0_f64));
    let reader = Arc::clone(&now);
    let clock = Arc::new(move || *reader.lock().unwrap_or_else(PoisonError::into_inner));
    let memory = LocalMemoryOps::new(1024, clock).expect("the local memory tier builds");
    let cache = DualCache::new(
        Arc::new(memory),
        None,
        DualCacheSettings {
            default_in_memory_ttl: None,
            default_redis_ttl: None,
            batch_cache_expiry: None,
            max_redis_batch_cache_size: 1000,
            redis_delete_chunk_size: 1000,
        },
    );
    let pin = Json::Object(IndexMap::from([
        ("model".to_owned(), Json::Text("small".to_owned())),
        ("tier".to_owned(), Json::Text("SIMPLE".to_owned())),
    ]));
    let pins: &dyn SessionPinCache = &cache;
    pins.set(KEY, pin.clone(), 60)
        .await
        .expect("the pin is written");
    *now.lock().unwrap_or_else(PoisonError::into_inner) = elapsed;
    let read = pins.get(KEY).await.expect("the pin is read");
    assert_eq!(read, kept.then_some(pin));
}
