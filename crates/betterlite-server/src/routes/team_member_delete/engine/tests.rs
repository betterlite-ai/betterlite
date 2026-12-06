#![cfg(test)]

use std::sync::Mutex;

use betterlite_auth::auth_invalidation::transport::InvalidationTransport;
use betterlite_auth::auth_pubsub::eviction::{CacheError, LocalEviction};
use betterlite_auth::auth_pubsub::message::Invalidation;

use crate::routes::tests::{empty_config, state_for};

use super::{LocalOnlyTransport, build};

#[derive(Default)]
struct Recorder {
    applied: Mutex<Vec<String>>,
}

impl LocalEviction for Recorder {
    fn apply(&self, invalidation: Invalidation) -> Result<(), CacheError> {
        let mut applied = self.applied.lock().unwrap();
        applied.push(invalidation.cache_key);
        Ok(())
    }
}

#[tokio::test]
async fn build_installs_local_invalidation() {
    let state = state_for(&empty_config());
    let engine = build(&state);
    assert!(engine.invalidation.is_some());
}

#[tokio::test]
async fn evict_and_broadcast_applies_the_local_eviction() {
    let transport = LocalOnlyTransport;
    let recorder = Recorder::default();
    let cache_keys = ["key-a".to_owned(), "key-b".to_owned()];
    transport.evict_and_broadcast(&cache_keys, &recorder).await;
    let applied = recorder.applied.lock().unwrap();
    assert_eq!(*applied, vec!["key-a".to_owned(), "key-b".to_owned()]);
}
