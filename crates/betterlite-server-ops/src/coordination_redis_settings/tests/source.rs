use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use std::sync::Arc;

use super::support::{environment, live, object};
use crate::coordination_redis_settings::source::{
    CacheBackendKind, CoordinationRedisSource, live_source,
};

#[tokio::test]
async fn a_nonempty_block_wins_over_the_cache_and_the_environment() {
    let settings = object(r#"{"host": "h"}"#);
    assert_eq!(
        live_source(
            Some(&settings),
            CacheBackendKind::Redis,
            &live(&[("REDIS_HOST", "env-host")]),
        )
        .await
        .unwrap(),
        Some(CoordinationRedisSource::CoordinationRedis),
    );
}

#[tokio::test]
async fn an_empty_block_falls_back_to_the_plain_redis_cache() {
    let settings = object("{}");
    assert_eq!(
        live_source(
            Some(&settings),
            CacheBackendKind::Redis,
            &live(&[("REDIS_HOST", "env-host")]),
        )
        .await
        .unwrap(),
        Some(CoordinationRedisSource::CacheBackend),
    );
}

#[tokio::test]
async fn an_empty_block_without_a_redis_cache_falls_back_to_the_environment() {
    let settings = object("{}");
    assert_eq!(
        live_source(
            Some(&settings),
            CacheBackendKind::Other,
            &live(&[("REDIS_URL", "redis://cache:6379")]),
        )
        .await
        .unwrap(),
        Some(CoordinationRedisSource::Environment),
    );
}

#[tokio::test]
async fn without_a_block_a_redis_cache_or_the_environment_there_is_no_source() {
    assert_eq!(
        live_source(None, CacheBackendKind::Other, &live(&[]))
            .await
            .unwrap(),
        None,
    );
    assert_eq!(
        live_source(Some(&object("{}")), CacheBackendKind::Other, &live(&[]))
            .await
            .unwrap(),
        None,
    );
}

#[tokio::test]
async fn a_block_whose_only_value_is_null_is_still_nonempty() {
    let settings = object(r#"{"host": null}"#);
    assert_eq!(
        live_source(Some(&settings), CacheBackendKind::Other, &live(&[]))
            .await
            .unwrap(),
        Some(CoordinationRedisSource::CoordinationRedis),
    );
}

#[test]
fn the_source_serializes_with_the_source_literals() {
    assert_eq!(
        CoordinationRedisSource::CoordinationRedis.as_str(),
        "coordination_redis"
    );
    assert_eq!(
        CoordinationRedisSource::CacheBackend.as_str(),
        "cache_backend"
    );
    assert_eq!(CoordinationRedisSource::Environment.as_str(), "environment");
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
    let reader = Arc::new(RecordingReader::default());
    *reader.answers.lock().unwrap() = environment(&[("REDIS_HOST", "manager-host")]);
    let secrets = live_with_reader(
        Arc::clone(&reader),
        Some(vec!["REDIS_HOST".to_owned()]),
        Arc::default(),
    );
    let block = object(r#"{"host":"explicit"}"#);
    let explicit = live_source(Some(&block), CacheBackendKind::Redis, &secrets)
        .await
        .unwrap();
    assert_eq!(explicit, Some(CoordinationRedisSource::CoordinationRedis));
    let backend = live_source(None, CacheBackendKind::Redis, &secrets)
        .await
        .unwrap();
    assert_eq!(backend, Some(CoordinationRedisSource::CacheBackend));
    assert!(reader.reads.lock().unwrap().is_empty());
    let source = live_source(None, CacheBackendKind::Other, &secrets)
        .await
        .unwrap();
    assert_eq!(source, Some(CoordinationRedisSource::Environment));
    assert_eq!(reader.reads.lock().unwrap().as_slice(), ["REDIS_HOST"]);
}

#[tokio::test]
async fn live_source_without_a_target_answers_none() {
    let secrets = live(&[("REDIS_PORT", "6379")]);
    let source = live_source(None, CacheBackendKind::Other, &secrets)
        .await
        .unwrap();
    assert_eq!(source, None);
}
