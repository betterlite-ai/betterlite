use std::sync::Arc;
use std::sync::atomic::Ordering;

use betterlite_cache::configuration::backend_construction::BackendConstructionError;
use betterlite_cache::configuration::cache::Backend;
use betterlite_cache::types::cache_type::LiteLlmCacheType;
use betterlite_redis::redis_cache::error::RedisCacheError;
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_redis::redis_connection_settings::error::RedisSettingsError;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_server_ops::semantic_cache::EmbeddingRouter as _;
use secrecy::ExposeSecret as _;
use tracing::Level;

use super::support::{
    AttachCall, RecordingCaches, cache_params, cache_runtime, capture_logs, dual_cache,
    environment, refused_port, router_handle, standalone_cache, wiring,
};
use crate::cache_settings_update::manager::{CacheReinit as _, CacheReinitError};
use crate::redis_cache_wiring::build::RedisCacheRequest;
use crate::shared_ports::cache::ConfigCacheSlot as _;
use crate::shared_ports::cache::params::parse;

const CONFIG_CACHE_LINE: &str =
    "litellm_config_cache: no Redis configured; cluster-wide cache sharing disabled.";

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reinit_local_cache_replaces_the_slot_and_updates_the_memory_default() {
    let caches = RecordingCaches::new(false);
    let runtime = cache_runtime(None, &caches, environment(&[]), router_handle(false), false);
    let resolved = runtime
        .init_cache(&cache_params(
            r#"{"type": "local", "ttl": 5, "default_in_memory_ttl": 2}"#,
        ))
        .expect("the local cache opens");
    assert!(resolved.is_none());
    let cache = runtime.slot.get().expect("the slot holds the cache");
    assert_eq!(cache.ttl, Some(2.0_f64));
    assert!(matches!(&cache.backend, Backend::Memory(_)));
    assert!(caches.spend.calls().is_empty());
    assert!(caches.cli.calls().is_empty());
    assert!(caches.config.target.calls().is_empty());
    assert!(caches.auth.calls().is_empty());
    assert!(runtime.usage_redis().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reinit_environment_fallback_logs_and_attaches() {
    let refused = refused_port();
    let port = refused.address.port().to_string();
    let caches = RecordingCaches::new(false);
    let runtime = cache_runtime(
        None,
        &caches,
        environment(&[("REDIS_HOST", "127.0.0.1"), ("REDIS_PORT", port.as_str())]),
        router_handle(false),
        false,
    );
    let (outcome, logs) = capture_logs(|| runtime.init_cache(&cache_params("{}")));
    let resolved = outcome
        .expect("the standalone client builds")
        .expect("a usage client");
    assert_eq!(
        caches.spend.calls(),
        vec![AttachCall::Attached { default_ttl: None }]
    );
    assert_eq!(
        caches.cli.calls(),
        vec![AttachCall::Attached {
            default_ttl: Some(600.0_f64)
        }]
    );
    assert_eq!(caches.config.target.calls(), vec![AttachCall::Replaced]);
    assert!(caches.auth.calls().is_empty());
    let attached = caches.spend.caches();
    assert!(Arc::ptr_eq(&attached[0], &resolved));
    assert!(logs.iter().any(|line| {
        line.level == Level::INFO
            && line
                .message
                .contains("Cache backend InMemoryCache is not a Redis KV cache")
    }));
    assert!(logs.iter().any(|line| {
        line.message
            .contains("built a standalone Redis from REDIS_* environment variables")
    }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reinit_without_redis_logs_the_config_cache_line() {
    let caches = RecordingCaches::new(false);
    let runtime = cache_runtime(None, &caches, environment(&[]), router_handle(false), false);
    assert!(!runtime.reinit.attach.config.has_redis());
    let (outcome, logs) = capture_logs(|| runtime.init_cache(&cache_params("{}")));
    assert!(outcome.expect("the local cache opens").is_none());
    assert!(logs.iter().any(|line| line.message == CONFIG_CACHE_LINE));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reinit_configured_config_redis_skips_the_line() {
    let caches = RecordingCaches::new(true);
    let runtime = cache_runtime(None, &caches, environment(&[]), router_handle(false), false);
    assert!(runtime.reinit.attach.config.has_redis());
    let (outcome, logs) = capture_logs(|| runtime.init_cache(&cache_params("{}")));
    assert!(outcome.expect("the local cache opens").is_none());
    assert!(
        !logs
            .iter()
            .any(|line| line.message.starts_with("litellm_config_cache:"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cache_settings_reattach_the_latest_redis_without_publishing_a_startup_client() {
    let first = refused_port();
    let second = refused_port();
    let caches = RecordingCaches::new(false);
    let runtime = cache_runtime(None, &caches, environment(&[]), router_handle(false), false);
    let initial = cache_params(&format!(
        r#"{{"type":"redis","url":"redis://{}"}}"#,
        first.address
    ));
    let latest = format!("redis://{}", second.address);
    let updated = cache_params(&format!(r#"{{"type":"redis","url":"{latest}"}}"#));
    runtime.reinit.init_cache(&initial).unwrap();
    runtime.reinit.init_cache(&updated).unwrap();
    let spend = caches.spend.caches();
    let cli = caches.cli.caches();
    let config = caches.config.target.caches();
    assert_eq!(spend.len(), 2);
    let last = &spend[1];
    let settings = &last.transport.settings;
    assert_eq!(settings.url.as_ref().unwrap().expose_secret(), latest);
    assert!(Arc::ptr_eq(last, &cli[1]));
    assert!(Arc::ptr_eq(last, &config[1]));
    assert!(runtime.usage_redis().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reinit_redis_backend_builds_and_attaches_a_usage_client() {
    let refused = refused_port();
    let caches = RecordingCaches::new(false);
    let runtime = cache_runtime(None, &caches, environment(&[]), router_handle(false), true);
    let params = cache_params(&format!(
        r#"{{"type": "redis", "host": "127.0.0.1", "port": {}, "default_redis_ttl": 30}}"#,
        refused.address.port()
    ));
    let resolved = runtime
        .init_cache(&params)
        .expect("the redis cache opens")
        .expect("a usage client");
    let cache = runtime.slot.get().expect("the slot holds the cache");
    let Backend::Redis(redis) = &cache.backend else {
        panic!("a redis backend");
    };
    assert_eq!((redis.default_ttl, resolved.default_ttl), (30, 30));
    let usage = runtime.usage_redis().expect("the usage redis is published");
    assert!(Arc::ptr_eq(&usage, &resolved));
    assert_eq!(
        caches.spend.calls(),
        vec![AttachCall::Attached {
            default_ttl: Some(30.0_f64)
        }]
    );
    assert_eq!(
        caches.cli.calls(),
        vec![AttachCall::Attached {
            default_ttl: Some(600.0_f64)
        }]
    );
    assert_eq!(
        caches.auth.calls(),
        vec![AttachCall::Attached {
            default_ttl: Some(30.0_f64)
        }]
    );
    assert_eq!(caches.config.target.calls(), vec![AttachCall::Replaced]);
    let attached = caches.config.target.caches();
    assert!(Arc::ptr_eq(&attached[0], &resolved));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn semantic_cloud_target_drops_coordination_credentials() {
    let refused = refused_port();
    let address = refused.address;
    let source = format!(r#"{{"url":"redis://user:private@{address}/2"}}"#);
    let request = RedisCacheRequest {
        overrides: serde_json::from_str(&source).unwrap(),
        family: RedisCacheFamily::Standalone,
        namespace: None,
        redis_flush_size: None,
    };
    let usage = wiring().build(request, &environment(&[])).await.unwrap();
    let runtime = cache_runtime(
        Some(Arc::new(usage)),
        &RecordingCaches::new(false),
        environment(&[]),
        router_handle(false),
        false,
    );
    let selected = runtime.reinit.deps.cloud_target.read().unwrap();
    let target = selected.origin(None).unwrap();
    assert_eq!(target.ascii_serialization(), format!("redis://{address}"));
    assert!(!format!("{target:?}").contains("private"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reinit_startup_usage_redis_wins_and_is_published() {
    let (startup, _refused) = standalone_cache().await;
    let refused = refused_port();
    let port = refused.address.port();
    let caches = RecordingCaches::new(false);
    let runtime = cache_runtime(
        Some(Arc::clone(&startup)),
        &caches,
        environment(&[]),
        router_handle(false),
        false,
    );
    let (outcome, logs) = capture_logs(|| {
        runtime.init_cache(&cache_params(&format!(
            r#"{{"type": "redis", "host": "127.0.0.1", "port": {port}, "default_redis_ttl": 30}}"#
        )))
    });
    let resolved = outcome
        .expect("the redis cache opens")
        .expect("the startup client");
    assert!(Arc::ptr_eq(&resolved, &startup));
    assert!(Arc::ptr_eq(
        &runtime.usage_redis().expect("the usage redis is published"),
        &startup
    ));
    assert_eq!(
        caches.spend.calls(),
        vec![AttachCall::Attached {
            default_ttl: Some(30.0_f64)
        }]
    );
    let attached = caches.config.target.caches();
    assert!(Arc::ptr_eq(&attached[0], &startup));
    assert!(
        !logs
            .iter()
            .any(|line| line.message.contains("not a Redis KV cache"))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reinit_malformed_option_keeps_the_previous_cache() {
    let caches = RecordingCaches::new(false);
    let runtime = cache_runtime(None, &caches, environment(&[]), router_handle(false), false);
    runtime
        .init_cache(&cache_params("{}"))
        .expect("the first cache opens");
    let before = runtime.slot.get().expect("a cache");
    let Err(error) = runtime.init_cache(&cache_params(r#"{"type": "local", "ttl": "soon"}"#))
    else {
        panic!("the row is refused");
    };
    assert!(matches!(
        error,
        CacheReinitError::Init {
            source: BackendConstructionError::Redis {
                source: RedisCacheError::Settings(RedisSettingsError::UnknownOption { name }),
            },
        } if name == "ttl"
    ));
    let after = runtime.slot.get().expect("the old cache");
    assert!(Arc::ptr_eq(&before, &after));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reinit_out_of_range_redis_ttl_names_the_option() {
    let caches = RecordingCaches::new(false);
    let runtime = cache_runtime(None, &caches, environment(&[]), router_handle(false), false);
    let Err(error) = runtime.init_cache(&cache_params(
        r#"{"type": "redis", "default_redis_ttl": 1e300}"#,
    )) else {
        panic!("the ttl does not fit a duration");
    };
    assert!(matches!(
        error,
        CacheReinitError::Init {
            source: BackendConstructionError::Redis {
                source: RedisCacheError::Settings(RedisSettingsError::UnknownOption { name }),
            },
        } if name == "default_redis_ttl"
    ));
    assert!(runtime.slot.get().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reinit_wrong_typed_redis_ttl_names_the_option() {
    let caches = RecordingCaches::new(false);
    let runtime = cache_runtime(None, &caches, environment(&[]), router_handle(false), false);
    let Err(error) = runtime.init_cache(&cache_params(
        r#"{"type": "local", "default_redis_ttl": "soon"}"#,
    )) else {
        panic!("the ttl is not a number");
    };
    assert!(matches!(
        error,
        CacheReinitError::Init {
            source: BackendConstructionError::Redis {
                source: RedisCacheError::Settings(RedisSettingsError::UnknownOption { name }),
            },
        } if name == "default_redis_ttl"
    ));
    assert!(runtime.slot.get().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reinit_null_redis_ttl_clears_the_remembered_value() {
    let refused = refused_port();
    let port = refused.address.port();
    let caches = RecordingCaches::new(false);
    let runtime = cache_runtime(None, &caches, environment(&[]), router_handle(false), false);
    let with_ttl = cache_params(&format!(
        r#"{{"type": "redis", "host": "127.0.0.1", "port": {port}, "default_redis_ttl": 30}}"#
    ));
    runtime
        .init_cache(&with_ttl)
        .expect("the redis cache opens");
    let without_ttl = cache_params(&format!(
        r#"{{"type": "redis", "host": "127.0.0.1", "port": {port}}}"#
    ));
    runtime
        .init_cache(&without_ttl)
        .expect("the row without the key opens");
    let with_null = cache_params(&format!(
        r#"{{"type": "redis", "host": "127.0.0.1", "port": {port}, "default_redis_ttl": null}}"#
    ));
    runtime
        .init_cache(&with_null)
        .expect("the null ttl is accepted");
    let cache = runtime.slot.get().expect("the slot holds the cache");
    let Backend::Redis(redis) = &cache.backend else {
        panic!("a redis backend");
    };
    assert_eq!(redis.default_ttl, 60);
    assert_eq!(
        caches.spend.calls(),
        vec![
            AttachCall::Attached {
                default_ttl: Some(30.0_f64)
            },
            AttachCall::Attached {
                default_ttl: Some(30.0_f64)
            },
            AttachCall::Attached { default_ttl: None },
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reinit_rejected_row_still_remembers_its_redis_ttl() {
    let caches = RecordingCaches::new(false);
    let runtime = cache_runtime(None, &caches, environment(&[]), router_handle(false), false);
    let Err(error) = runtime.init_cache(&cache_params(
        r#"{"type": "local", "default_redis_ttl": 45, "ttl": "soon"}"#,
    )) else {
        panic!("the row is refused");
    };
    assert!(matches!(
        error,
        CacheReinitError::Init {
            source: BackendConstructionError::Redis {
                source: RedisCacheError::Settings(RedisSettingsError::UnknownOption { name }),
            },
        } if name == "ttl"
    ));
    assert_eq!(
        *runtime.reinit.redis_ttl.lock().expect("the ttl lock"),
        Some(45.0_f64)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switch_on_response_caching_sets_the_router_flag() {
    let caches = RecordingCaches::new(false);
    let handle = router_handle(true);
    let runtime = cache_runtime(None, &caches, environment(&[]), Arc::clone(&handle), false);
    runtime
        .init_cache(&cache_params("{}"))
        .expect("the local cache opens");
    let ((), logs) = capture_logs(|| {
        runtime.reinit.switch_on_response_caching();
        runtime.reinit.switch_on_response_caching();
    });
    assert!(
        handle
            .get()
            .expect("the router")
            .cache_responses
            .load(Ordering::SeqCst)
    );
    assert_eq!(
        logs.iter()
            .filter(|line| line
                .message
                .contains("Set router.cache_responses=True after initializing cache"))
            .count(),
        1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switch_does_nothing_without_a_cache() {
    let caches = RecordingCaches::new(false);
    let handle = router_handle(true);
    let runtime = cache_runtime(None, &caches, environment(&[]), Arc::clone(&handle), false);
    runtime.reinit.switch_on_response_caching();
    assert!(
        !handle
            .get()
            .expect("the router")
            .cache_responses
            .load(Ordering::SeqCst)
    );
}

#[test]
fn reinit_cache_params_carry_the_redis_overrides() {
    let parsed = parse(&cache_params(
        r#"{"type": "redis", "host": "redis.internal", "port": 6380, "socket_timeout": 2.5}"#,
    ))
    .expect("the row parses");
    assert_eq!(parsed.cache_type, LiteLlmCacheType::Redis);
    assert_eq!(parsed.redis.host.as_deref(), Some("redis.internal"));
}

#[test]
fn reinit_cache_params_split_the_redis_option_map() {
    let parsed = parse(&cache_params(
        r#"{"type": "redis", "ttl": 5, "redis_startup_nodes": [{"host": "127.0.0.1", "port": 7000}], "url": null}"#,
    ))
    .expect("the row parses");
    assert_eq!(parsed.ttl, Some(5.0_f64));
    assert!(parsed.redis.passthrough.is_empty());
    assert!(parsed.redis.startup_nodes.is_some());
    assert!(matches!(parsed.redis.url, Some(None)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reinit_trait_init_cache_builds_the_slot() {
    let caches = RecordingCaches::new(false);
    let runtime = cache_runtime(None, &caches, environment(&[]), router_handle(false), false);
    runtime
        .reinit
        .init_cache(&cache_params("{}"))
        .expect("the trait init builds the cache");
    assert!(runtime.slot.get().is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reinit_dual_config_slot_reports_and_replaces_its_redis() {
    let (redis, _refused) = standalone_cache().await;
    let dual = dual_cache(None);
    assert!(!dual.has_redis());
    dual.as_target().replace_redis(Arc::clone(&redis));
    assert!(dual.has_redis());
    let held = dual
        .redis_cache
        .read()
        .expect("the lock is not poisoned")
        .clone()
        .expect("the replaced redis");
    assert!(Arc::ptr_eq(&held, &redis));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reinit_slot_keeps_the_redis_kwargs_the_cache_opened_with() {
    let refused = refused_port();
    let port = refused.address.port();
    let caches = RecordingCaches::new(false);
    let runtime = cache_runtime(None, &caches, environment(&[]), router_handle(false), false);
    runtime
        .init_cache(&cache_params(&format!(
            r#"{{"type": "redis", "host": "127.0.0.1", "port": {port}}}"#
        )))
        .expect("the redis cache opens");
    let live = runtime.slot.live().expect("the slot holds the cache");
    assert_eq!(live.redis.host.as_deref(), Some("127.0.0.1"));
    let cache = runtime.slot.get().expect("the slot holds the cache");
    assert!(Arc::ptr_eq(&live.cache, &cache));
    runtime
        .init_cache(&cache_params(r#"{"type": "local"}"#))
        .expect("the local cache opens");
    let replaced = runtime.slot.live().expect("the slot holds the new cache");
    assert!(replaced.redis.host.is_none());
    assert_eq!(replaced.cache.cache_type, LiteLlmCacheType::Local);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reinit_redis_backend_reads_the_live_environment() {
    let refused = refused_port();
    let port = refused.address.port().to_string();
    let caches = RecordingCaches::new(false);
    let runtime = cache_runtime(None, &caches, environment(&[]), router_handle(false), false);
    runtime
        .reinit
        .env
        .secrets
        .environment
        .lock()
        .await
        .extend(environment(&[
            ("REDIS_HOST", "127.0.0.1"),
            ("REDIS_PORT", port.as_str()),
        ]));
    let resolved = runtime
        .init_cache(&cache_params(r#"{"type": "redis"}"#))
        .expect("the redis cache opens over the live environment")
        .expect("a usage client");
    let cache = runtime.slot.get().expect("the slot holds the cache");
    assert!(matches!(&cache.backend, Backend::Redis(_)));
    let usage = runtime.usage_redis().expect("the usage redis is published");
    assert!(Arc::ptr_eq(&usage, &resolved));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reinit_environment_fallback_reads_the_live_environment() {
    let refused = refused_port();
    let port = refused.address.port().to_string();
    let caches = RecordingCaches::new(false);
    let runtime = cache_runtime(None, &caches, environment(&[]), router_handle(false), false);
    runtime
        .reinit
        .env
        .secrets
        .environment
        .lock()
        .await
        .extend(environment(&[
            ("REDIS_HOST", "127.0.0.1"),
            ("REDIS_PORT", port.as_str()),
        ]));
    let resolved = runtime
        .init_cache(&cache_params(r#"{"type": "local"}"#))
        .expect("the local cache opens")
        .expect("the usage redis builds from the live environment");
    let cache = runtime.slot.get().expect("the slot holds the cache");
    assert!(matches!(&cache.backend, Backend::Memory(_)));
    let attached = caches.spend.caches();
    assert!(Arc::ptr_eq(&attached[0], &resolved));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reinit_semantic_cache_keeps_one_backend_per_snapshot() {
    let caches = RecordingCaches::new(false);
    let runtime = cache_runtime(None, &caches, environment(&[]), router_handle(false), false);
    assert!(runtime.slot.snapshot().is_none());
    let params = cache_params(
        r#"{"type":"redis-semantic","redis_url":"redis://test","similarity_threshold":1}"#,
    );
    runtime.init_cache(&params).unwrap();
    let (cache, backend) = runtime.slot.snapshot().unwrap();
    let invalid = cache_params(r#"{"type":"redis-semantic"}"#);
    let Err(failure) = runtime.init_cache(&invalid) else {
        panic!("missing threshold must fail");
    };
    assert!(matches!(&failure, CacheReinitError::Semantic(_)));
    assert_eq!(
        failure.to_string(),
        "similarity_threshold must be provided, passed None"
    );
    assert!(Arc::ptr_eq(&cache, &runtime.slot.get().unwrap()));
    runtime.init_cache(&cache_params("{}")).unwrap();
    let (replacement, current) = runtime.slot.snapshot().unwrap();
    assert!(current.is_none());
    assert_eq!(replacement.cache_type, LiteLlmCacheType::Local);
    assert_eq!(cache.cache_type, LiteLlmCacheType::RedisSemantic);
    assert!(matches!(&cache.backend, Backend::Injected(_)));
    assert!(backend.is_some());
}

#[test]
fn semantic_router_reads_current_deployments() {
    let handle = router_handle(true);
    let router = handle.get().unwrap();
    assert!(handle.deployment("embed").is_none());
    let row = DeploymentSpec {
        model_name: "embed".to_owned(),
        model_info: cache_params(r#"{"max_input_tokens":29}"#),
        litellm_params: cache_params(r#"{"model":"openai/actual"}"#),
        extra: cache_params("{}"),
    };
    let mut catalog = router.catalog_snapshot().as_ref().clone();
    catalog.push(row.clone());
    *router.catalog.write().unwrap() = Arc::new(catalog);
    assert_eq!(handle.deployment("embed"), Some(row));
    assert!(handle.deployment("other").is_none());
    assert!(router_handle(false).deployment("embed").is_none());
}
