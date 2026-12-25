use std::sync::Arc;

use betterlite_secret_managers::secret_lookup::live::fake::live_with_reader;
use tokio::sync::Mutex as AsyncMutex;

use super::support::{environment, live_environment, object, reader};
use crate::coordination_redis_settings::source::{
    CacheBackendKind, CoordinationRedisSource, coordination_redis_source,
};

#[tokio::test]
async fn a_nonempty_block_wins_over_the_cache_and_the_environment() {
    let settings = object(r#"{"host": "h"}"#);
    let secrets = live_environment(&[("REDIS_HOST", "env-host")]);
    assert_eq!(
        coordination_redis_source(Some(&settings), CacheBackendKind::Redis, &secrets)
            .await
            .unwrap(),
        Some(CoordinationRedisSource::CoordinationRedis),
    );
}

#[tokio::test]
async fn an_empty_block_falls_back_to_the_plain_redis_cache() {
    let settings = object("{}");
    let secrets = live_environment(&[("REDIS_HOST", "env-host")]);
    assert_eq!(
        coordination_redis_source(Some(&settings), CacheBackendKind::Redis, &secrets)
            .await
            .unwrap(),
        Some(CoordinationRedisSource::CacheBackend),
    );
}

#[tokio::test]
async fn an_empty_block_without_a_redis_cache_falls_back_to_the_environment() {
    let settings = object("{}");
    let secrets = live_environment(&[("REDIS_URL", "redis://cache:6379")]);
    assert_eq!(
        coordination_redis_source(Some(&settings), CacheBackendKind::Other, &secrets)
            .await
            .unwrap(),
        Some(CoordinationRedisSource::Environment),
    );
}

#[tokio::test]
async fn without_a_block_a_redis_cache_or_the_environment_there_is_no_source() {
    let secrets = live_environment(&[]);
    assert_eq!(
        coordination_redis_source(None, CacheBackendKind::Other, &secrets)
            .await
            .unwrap(),
        None,
    );
    assert_eq!(
        coordination_redis_source(Some(&object("{}")), CacheBackendKind::Other, &secrets)
            .await
            .unwrap(),
        None,
    );
}

#[tokio::test]
async fn a_block_whose_only_value_is_null_is_still_nonempty() {
    let settings = object(r#"{"host": null}"#);
    assert_eq!(
        coordination_redis_source(
            Some(&settings),
            CacheBackendKind::Other,
            &live_environment(&[])
        )
        .await
        .unwrap(),
        Some(CoordinationRedisSource::CoordinationRedis),
    );
}

#[test]
fn the_source_serializes_with_the_source_literals() {
    assert_eq!(
        serde_json::to_value(CoordinationRedisSource::CoordinationRedis)
            .expect("the source serializes"),
        serde_json::json!("coordination_redis"),
    );
    assert_eq!(
        serde_json::to_value(CoordinationRedisSource::CacheBackend).expect("the source serializes"),
        serde_json::json!("cache_backend"),
    );
    assert_eq!(
        serde_json::to_value(CoordinationRedisSource::Environment).expect("the source serializes"),
        serde_json::json!("environment"),
    );
}

#[tokio::test]
async fn live_source_reads_a_manager_held_host() {
    let manager = reader(&[("REDIS_HOST", "vault.internal")]);
    let secrets = live_with_reader(
        Arc::clone(&manager),
        Some(vec!["REDIS_HOST".to_owned()]),
        Arc::new(AsyncMutex::new(environment(&[]))),
    );
    assert_eq!(
        coordination_redis_source(None, CacheBackendKind::Other, &secrets)
            .await
            .unwrap(),
        Some(CoordinationRedisSource::Environment),
    );
    let reads = manager.reads.lock().unwrap().clone();
    assert_eq!(reads, vec!["REDIS_HOST".to_owned()]);
}

// once the manager is consulted for every name, a REDIS_HOST only the map holds names no target
#[tokio::test]
async fn live_source_without_a_target_answers_none() {
    let manager = reader(&[]);
    let secrets = live_with_reader(
        Arc::clone(&manager),
        None,
        Arc::new(AsyncMutex::new(environment(&[("REDIS_HOST", "env-host")]))),
    );
    assert_eq!(
        coordination_redis_source(None, CacheBackendKind::Other, &secrets)
            .await
            .unwrap(),
        None,
    );
    assert!(
        manager
            .reads
            .lock()
            .unwrap()
            .contains(&"REDIS_HOST".to_owned())
    );
}
