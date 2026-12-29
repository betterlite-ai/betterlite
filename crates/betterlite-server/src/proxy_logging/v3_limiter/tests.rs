#![cfg(test)]

use super::hook_ports::estimation_ports::OwnedTranslation;
use crate::proxy_router::handle::RouterHandle;
use std::collections::BTreeMap;
use std::error::Error;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime};

use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::rejection_provider::ProviderResolution;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{CacheOptions, DualCache, DualCacheSettings};
use betterlite_config::sections::rate_limiter_settings::Settings;
use betterlite_config::sections::{Section as _, dynamic_rate_limit_health};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::batch_enqueued_refund::record::ReservationRecord;
use betterlite_core::api::batch_enqueued_refund::store::ReservationRecordScripts as _;
use betterlite_core::api::batch_enqueued_refund::{BatchEnqueuedRefundError, EnqueuedTokenRefund};
use betterlite_core::api::batch_enqueued_reserve::store::ReservationScripts;
use betterlite_core::api::batch_enqueued_reserve::{
    BatchEnqueuedTokenReservation, BatchEnqueuedTokenScope, BatchEnqueuedTokenSettings, Monotonic,
    ReservationBackend, ScopeKey,
};
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::decisions::Json;
use betterlite_models::resolution::{ResolutionError, ResolvedModel};
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use betterlite_rate_limit::atomic_counter::lua_script::CHECK_AND_INCREMENT_BY_N_SCRIPT;
use betterlite_rate_limit::concurrency_gauges::cache::{GaugeCache, GaugeCacheValue};
use betterlite_rate_limit::concurrency_gauges::lua_scripts::{
    PARALLEL_ACQUIRE_SCRIPT, PARALLEL_COUNT_SCRIPT, PARALLEL_RELEASE_SCRIPT,
};
use betterlite_rate_limit::fail_closed::FailClosedPolicy;
use betterlite_rate_limit::identity_descriptors::agent_registry::AgentPolicyRegistry;
use betterlite_rate_limit::limiter_records::{
    CacheCounterValue, LimiterClock, ModelGroupResolver, ScriptReply, TagRateLimit,
    TagRateLimitResolver,
};
use betterlite_rate_limit::post_call_settlement::batch_enqueued::BatchEnqueuedTokenStore;
use betterlite_rate_limit::rate_limit_window_store::batch_counter_read_script::BATCH_COUNTER_READ_SCRIPT;
use betterlite_rate_limit::rate_limit_window_store::batch_get::batch_get_counter_values;
use betterlite_rate_limit::rate_limit_window_store::batch_rate_limiter_script::BATCH_RATE_LIMITER_SCRIPT;
use betterlite_rate_limit::rate_limit_window_store::{CounterCache, CounterScript, RedisCacheKind};
use betterlite_rate_limit::request_scopes::deployment_health::{
    DeploymentHealthError, DeploymentHealthSource, DeploymentRef,
};
use betterlite_rate_limit::token_adjustments::scripts::{
    TOKEN_INCREMENT_SCRIPT, WINDOW_GUARDED_TOKEN_INCREMENT_SCRIPT,
};
use betterlite_rate_limit::token_adjustments::store::UsageIncrements;
use betterlite_rate_limit::token_estimation::services::{
    GenAiTranslation, GenAiTranslationRequest, InputTokenCounter, ResponsesInput,
    ResponsesInputRequest, TokenCounterRequest, TranslatedChat,
};
use betterlite_redis::cache_primitives::pipeline_increment::IncrementOperation;
use betterlite_redis::cache_primitives::protocol::RedisScalar;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_cache::connect::{RedisCacheOptions, connect};
use betterlite_redis::redis_client_reuse::breaker::{BreakerAdmission, BreakerOpen};
use betterlite_redis::redis_client_reuse::breaker_gate::BreakerGate;
use betterlite_redis::redis_client_reuse::service_event::ServiceEvent;
use betterlite_redis::redis_client_reuse::service_hooks::ServiceHooks;
use betterlite_redis::redis_client_reuse::store::RedisClientStore;
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_redis::redis_connection_settings::model::settings::RedisOverrides;
use betterlite_redis::redis_counters::RedisCountersError;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_redis_fixture::server::RedisFixture;
use redis::aio::MultiplexedConnection;
use redis::{Client, Value, cmd};
use rstest::rstest;
use serde_json::Number;
use tokio_util::task::TaskTracker;

use super::caches::{UsageBatchTokenStore, UsageLocalStore};
use super::scripts::{
    BatchScripts, POP_RESERVATION_SCRIPT, REFUND_ENQUEUED_TOKENS_SCRIPT,
    RESERVE_ENQUEUED_TOKENS_SCRIPT, SAVE_RESERVATION_SCRIPT, reply_to_script, reserve_reply,
};
use super::{HookPorts, ScriptSet, V3Limiter, V3LimiterInputs, v3_limiter};

pub(crate) mod support;
use support::*;

#[test]
fn v3_limiter_script_reply_conversion() {
    check_reply_conversion();
}

#[test]
fn v3_limiter_reserve_reply_conversion() {
    let granted = ScriptReply::Array(vec![ScriptReply::Int(1_i64), ScriptReply::Int(7_i64)]);
    let reply = reserve_reply(granted).unwrap();
    assert_eq!((reply.status, reply.count), (1_i64, 7_i64));
    assert_bad_reserve(ScriptReply::Nil);
    assert_bad_reserve(ScriptReply::Int(1_i64));
    assert_bad_reserve(ScriptReply::Array(vec![ScriptReply::Int(1_i64)]));
    assert_bad_reserve(ScriptReply::Array(vec![
        ScriptReply::Int(1_i64),
        ScriptReply::Text("x".to_owned()),
    ]));
    assert_bad_reserve(ScriptReply::Array(vec![
        ScriptReply::Int(1_i64),
        ScriptReply::Int(2_i64),
        ScriptReply::Int(3_i64),
    ]));
}

#[tokio::test]
async fn v3_limiter_batch_pop_preserves_reply_bytes() {
    let reply = ScriptReply::Bytes(vec![0_u8, 255_u8, 42_u8]);
    let scripts = BatchScripts {
        save: Arc::new(StaticScript {
            reply: ScriptReply::Nil,
        }),
        pop: Arc::new(StaticScript {
            reply: reply.clone(),
        }),
        refund: Arc::new(StaticScript {
            reply: ScriptReply::Nil,
        }),
        reserve: Arc::new(StaticScript {
            reply: ScriptReply::Nil,
        }),
    };
    let popped = scripts.pop("reservation", 60_i64).await.unwrap();
    assert_eq!(popped, Some(vec![0_u8, 255_u8, 42_u8]));
}

#[test]
fn v3_limiter_scripts_none_without_redis() {
    let cache = dual(None);
    let settings = Settings::default();
    let limiter = v3_limiter(inputs(settings, Arc::clone(&cache)));
    assert_limiter_without_redis(&limiter, settings);
    assert_window_scripts_absent(&limiter);
    assert_gauge_scripts_absent(&limiter);
    assert_adjust_scripts_absent(&limiter);
    let scripts = ScriptSet::new(&cache);
    assert_script_set_none(&scripts);
}

#[tokio::test]
async fn v3_limiter_scripts_some_with_redis() {
    let fixture = RedisFixture::start().await.unwrap();
    let cache = dual(Some(redis_cache(&fixture).await));
    let limiter = v3_limiter(inputs(Settings::default(), Arc::clone(&cache)));
    let assembly = &limiter.hook.assembly;
    let windows = &assembly.windows;
    let rate_limiter = windows.rate_limiter_script.as_ref();
    assert_source(rate_limiter, BATCH_RATE_LIMITER_SCRIPT);
    let counter_read = windows.counter_read_script.as_ref();
    assert_source(counter_read, BATCH_COUNTER_READ_SCRIPT);
    let check_increment = assembly.check_and_increment_script.as_ref();
    assert_source(check_increment, CHECK_AND_INCREMENT_BY_N_SCRIPT);
    let gauges = &assembly.gauges;
    assert_source(gauges.acquire_script.as_ref(), PARALLEL_ACQUIRE_SCRIPT);
    assert_source(gauges.release_script.as_ref(), PARALLEL_RELEASE_SCRIPT);
    assert_source(gauges.count_script.as_ref(), PARALLEL_COUNT_SCRIPT);
    let admission = &assembly.admission;
    let refund = admission.refund_script.as_ref();
    assert_source(refund, WINDOW_GUARDED_TOKEN_INCREMENT_SCRIPT);
    let adjustments = &assembly.adjustments;
    let token_increment = adjustments.token_increment_script.as_ref();
    assert_source(token_increment, TOKEN_INCREMENT_SCRIPT);
    let guarded_token = adjustments.guarded_token_script.as_ref();
    assert_source(guarded_token, WINDOW_GUARDED_TOKEN_INCREMENT_SCRIPT);
    assert!(windows.request_batch.is_none());
    assert!(adjustments.post_call_batch.is_none());
    assert!(gauges.release_batch.is_none());
    assert_eq!(
        windows.cache.redis_cache_kind(),
        Some(RedisCacheKind::Standalone)
    );
}

#[tokio::test]
async fn v3_limiter_scripts_share_instances() {
    let fixture = RedisFixture::start().await.unwrap();
    let cache = dual(Some(redis_cache(&fixture).await));
    let limiter = v3_limiter(inputs(Settings::default(), Arc::clone(&cache)));
    let assembly = &limiter.hook.assembly;
    let windows = &assembly.windows;
    let admission = &assembly.admission;
    let adjustments = &assembly.adjustments;
    assert_shared(
        admission.refund_script.as_ref(),
        adjustments.guarded_token_script.as_ref(),
    );
    assert_shared(
        windows.rate_limiter_script.as_ref(),
        adjustments.windows.rate_limiter_script.as_ref(),
    );
    assert_shared(
        windows.counter_read_script.as_ref(),
        adjustments.windows.counter_read_script.as_ref(),
    );
}

#[tokio::test]
async fn v3_limiter_batch_scripts_some_with_redis() {
    let fixture = RedisFixture::start().await.unwrap();
    let cache = dual(Some(redis_cache(&fixture).await));
    let mut connection = raw_connection(&fixture).await;
    let scripts = ScriptSet::new(&cache);
    assert_source(scripts.batch_save.as_ref(), SAVE_RESERVATION_SCRIPT);
    assert_source(scripts.batch_pop.as_ref(), POP_RESERVATION_SCRIPT);
    assert_source(scripts.batch_refund.as_ref(), REFUND_ENQUEUED_TOKENS_SCRIPT);
    assert_source(
        scripts.batch_reserve.as_ref(),
        RESERVE_ENQUEUED_TOKENS_SCRIPT,
    );
    let batch: BatchScripts = scripts.batch_scripts().unwrap();
    let key = "batch-reserve-key";
    let first = ReservationScripts::reserve(&batch, key, 5_i64, 60_i64, 100_i64)
        .await
        .unwrap();
    assert_eq!((first.status, first.count), (1_i64, 5_i64));
    let second = ReservationScripts::reserve(&batch, key, 5_i64, 60_i64, 100_i64)
        .await
        .unwrap();
    assert_eq!((second.status, second.count), (1_i64, 10_i64));
    let over = ReservationScripts::reserve(&batch, key, 95_i64, 60_i64, 100_i64)
        .await
        .unwrap();
    assert_eq!((over.status, over.count), (0_i64, 10_i64));
    assert_eq!(raw_get(&mut connection, key).await, Some("10".to_owned()));
    assert!(raw_ttl(&mut connection, key).await > 0_i64);
}

#[tokio::test]
async fn v3_limiter_scripts_are_decided_at_build_time() {
    let fixture = RedisFixture::start().await.unwrap();
    let cache = dual(None);
    let mut connection = raw_connection(&fixture).await;
    let limiter = v3_limiter(inputs(Settings::default(), Arc::clone(&cache)));
    let assembly = &limiter.hook.assembly;
    let redis = redis_cache(&fixture).await;
    cache.attach_redis_cache(Some(Arc::clone(&redis)), None);
    assert!(cache.redis_cache.read().unwrap().is_some());
    assert!(assembly.windows.rate_limiter_script.is_none());
    assert!(assembly.gauges.acquire_script.is_none());
    assert!(assembly.adjustments.token_increment_script.is_none());
    let grant = make_grant(4_i64, single_scope(), ReservationBackend::Redis, "");
    let store = &limiter.batch_store;
    store
        .save_reservation("before-attach", &grant)
        .await
        .unwrap();
    let before_key = "batch_enqueued_token_reservation:before-attach";
    assert_eq!(raw_get(&mut connection, before_key).await, None);
    assert!(cache.get_cache(before_key, true).is_some());
    let second = v3_limiter(inputs(Settings::default(), Arc::clone(&cache)));
    let second_assembly = &second.hook.assembly;
    assert_source(
        second_assembly.windows.rate_limiter_script.as_ref(),
        BATCH_RATE_LIMITER_SCRIPT,
    );
    assert_source(
        second_assembly.gauges.acquire_script.as_ref(),
        PARALLEL_ACQUIRE_SCRIPT,
    );
    let second_store = &second.batch_store;
    second_store
        .save_reservation("after-attach", &grant)
        .await
        .unwrap();
    let after_key = "batch_enqueued_token_reservation:after-attach";
    assert!(raw_get(&mut connection, after_key).await.is_some());
}

#[tokio::test]
async fn v3_limiter_gauge_cache_keeps_local_only() {
    let fixture = RedisFixture::start().await.unwrap();
    let cache = dual(Some(redis_cache(&fixture).await));
    let mut connection = raw_connection(&fixture).await;
    let limiter = v3_limiter(inputs(Settings::default(), Arc::clone(&cache)));
    let gauges: &Arc<dyn GaugeCache> = &limiter.hook.assembly.gauges.cache;
    let registry = BTreeMap::from([("slot".to_owned(), 2.5_f64)]);
    let local = GaugeCacheValue::Registry(registry.clone());
    let ttl = Duration::from_secs(60);
    gauges.set("local-gauge", local.clone(), ttl, true).await;
    assert_eq!(gauges.get("local-gauge", true).await, Some(local.clone()));
    assert_eq!(gauges.get("local-gauge", false).await, Some(local));
    assert_eq!(raw_get(&mut connection, "local-gauge").await, None);
    let shared = GaugeCacheValue::Registry(registry.clone());
    gauges.set("shared-gauge", shared, ttl, false).await;
    let stored = raw_get(&mut connection, "shared-gauge").await.unwrap();
    let decoded: BTreeMap<String, f64> = serde_json::from_str(&stored).unwrap();
    assert_eq!(decoded, registry);
    raw_set(&mut connection, "remote-only-gauge", r#"{"g":3.5}"#).await;
    assert_eq!(gauges.get("remote-only-gauge", true).await, None);
    let remote = GaugeCacheValue::Registry(BTreeMap::from([("g".to_owned(), 3.5_f64)]));
    assert_eq!(gauges.get("remote-only-gauge", false).await, Some(remote));
}

#[tokio::test]
async fn v3_limiter_gauge_cache_batch_keeps_local_only() {
    let fixture = RedisFixture::start().await.unwrap();
    let cache = dual(Some(redis_cache(&fixture).await));
    let mut connection = raw_connection(&fixture).await;
    let limiter = v3_limiter(inputs(Settings::default(), Arc::clone(&cache)));
    let gauges: &Arc<dyn GaugeCache> = &limiter.hook.assembly.gauges.cache;
    let local = GaugeCacheValue::Registry(BTreeMap::from([("slot".to_owned(), 1.0_f64)]));
    let remote = GaugeCacheValue::Registry(BTreeMap::from([("slot".to_owned(), 4.0_f64)]));
    let ttl = Duration::from_secs(60);
    gauges
        .set("batch-local-gauge", local.clone(), ttl, true)
        .await;
    assert_eq!(raw_get(&mut connection, "batch-local-gauge").await, None);
    raw_set(&mut connection, "batch-remote-gauge", r#"{"slot":4.0}"#).await;
    let keys = [
        "batch-local-gauge".to_owned(),
        "batch-remote-gauge".to_owned(),
    ];
    assert_eq!(
        gauges.batch_get(&keys, true).await,
        Some(vec![Some(local.clone()), None])
    );
    assert_eq!(
        gauges.batch_get(&keys, false).await,
        Some(vec![Some(local), Some(remote)])
    );
    check_gauge_value(gauges, "g1", CacheCounterValue::Int(4_i64)).await;
    check_gauge_value(gauges, "g2", CacheCounterValue::Float(1.5_f64)).await;
    check_gauge_value(gauges, "g3", CacheCounterValue::Text("text".to_owned())).await;
    check_gauge_value(gauges, "g4", CacheCounterValue::Bytes(vec![1_u8, 2_u8])).await;
    assert_eq!(raw_get(&mut connection, "g4").await, None);
}

#[tokio::test]
async fn v3_limiter_counter_cache_keeps_local_only() {
    let fixture = RedisFixture::start().await.unwrap();
    let cache = dual(Some(redis_cache(&fixture).await));
    let mut connection = raw_connection(&fixture).await;
    let limiter = v3_limiter(inputs(Settings::default(), Arc::clone(&cache)));
    let counters: &Arc<dyn CounterCache> = &limiter.hook.assembly.windows.cache;
    assert_eq!(
        counters.redis_cache_kind(),
        Some(RedisCacheKind::Standalone)
    );
    counters
        .set_cache("local-counter", CacheCounterValue::Int(4_i64), 60_i64, true)
        .await;
    assert_eq!(
        counters.get_cache("local-counter", true).await,
        Some(CacheCounterValue::Int(4_i64))
    );
    assert_eq!(raw_get(&mut connection, "local-counter").await, None);
    counters
        .set_cache(
            "shared-counter",
            CacheCounterValue::Int(5_i64),
            60_i64,
            false,
        )
        .await;
    assert!(raw_get(&mut connection, "shared-counter").await.is_some());
    raw_set(&mut connection, "redis-only-counter", "7").await;
    assert_eq!(counters.get_cache("redis-only-counter", true).await, None);
    assert_eq!(
        counters.get_cache("redis-only-counter", false).await,
        Some(CacheCounterValue::Int(7_i64))
    );
    assert_eq!(counters.get_cache("missing-counter", true).await, None);
    raw_set(&mut connection, "object-counter", r#"{"a":1}"#).await;
    assert_eq!(counters.get_cache("object-counter", false).await, None);
}

#[tokio::test]
async fn v3_limiter_counter_cache_batch_keeps_local_only() {
    let fixture = RedisFixture::start().await.unwrap();
    let cache = dual(Some(redis_cache(&fixture).await));
    let mut connection = raw_connection(&fixture).await;
    let limiter = v3_limiter(inputs(Settings::default(), Arc::clone(&cache)));
    let counters: &Arc<dyn CounterCache> = &limiter.hook.assembly.windows.cache;
    let text = CacheCounterValue::Text("hey".to_owned());
    let bytes = CacheCounterValue::Bytes(vec![1_u8, 2_u8]);
    counters
        .set_cache("batch-local-counter", text.clone(), 60_i64, true)
        .await;
    counters
        .set_cache("batch-shared-counter", bytes.clone(), 60_i64, false)
        .await;
    raw_set(&mut connection, "batch-remote-counter", "9").await;
    assert_eq!(raw_get(&mut connection, "batch-local-counter").await, None);
    let keys = [
        "batch-local-counter".to_owned(),
        "batch-shared-counter".to_owned(),
        "batch-remote-counter".to_owned(),
    ];
    let local = vec![Some(text.clone()), Some(bytes.clone()), None];
    assert_eq!(counters.batch_get_cache(&keys, true).await, Some(local));
    let shared = vec![Some(text), Some(bytes), Some(CacheCounterValue::Int(9_i64))];
    assert_eq!(counters.batch_get_cache(&keys, false).await, Some(shared));
    check_counter_values(counters).await;
    counters
        .set_cache(
            "nan-counter",
            CacheCounterValue::Float(f64::NAN),
            60_i64,
            true,
        )
        .await;
    assert_eq!(counters.get_cache("nan-counter", true).await, None);
}

#[tokio::test]
async fn v3_limiter_usage_increment_shows_in_window_store() {
    let fixture = RedisFixture::start().await.unwrap();
    let cache = dual(Some(redis_cache(&fixture).await));
    let mut connection = raw_connection(&fixture).await;
    let limiter = v3_limiter(inputs(Settings::default(), Arc::clone(&cache)));
    let usage: &Arc<dyn UsageIncrements> = &limiter.hook.assembly.adjustments.usage;
    let windows = &limiter.hook.assembly.windows;
    let key = "token-window";
    usage
        .increment(&IncrementOperation {
            key: key.to_owned(),
            increment_value: 5.0_f64,
            ttl: Some(120_i64),
        })
        .await;
    let direct_values = batch_get_counter_values(windows, &[key.to_owned()], false)
        .await
        .unwrap();
    assert_eq!(direct_values, vec![Some(CacheCounterValue::Float(5.0_f64))]);
    assert!(raw_get(&mut connection, key).await.is_some());
    assert!(raw_ttl(&mut connection, key).await > 60_i64);
    let second = "token-window-pipeline";
    usage
        .increment_pipeline(&[IncrementOperation {
            key: second.to_owned(),
            increment_value: 3.0_f64,
            ttl: Some(120_i64),
        }])
        .await;
    let pipeline_values = batch_get_counter_values(windows, &[second.to_owned()], false)
        .await
        .unwrap();
    assert_eq!(
        pipeline_values,
        vec![Some(CacheCounterValue::Float(3.0_f64))]
    );
    assert!(raw_get(&mut connection, second).await.is_some());
    assert!(raw_ttl(&mut connection, second).await > 60_i64);
}

#[tokio::test]
async fn v3_limiter_usage_local_counter_in_window_store() {
    let fixture = RedisFixture::start().await.unwrap();
    let cache = dual(Some(redis_cache(&fixture).await));
    let mut connection = raw_connection(&fixture).await;
    let limiter = v3_limiter(inputs(Settings::default(), Arc::clone(&cache)));
    let usage: &Arc<dyn UsageIncrements> = &limiter.hook.assembly.adjustments.usage;
    let windows = &limiter.hook.assembly.windows;
    let local = "token-window-local";
    usage.set_local_counter(local, 9.0_f64, Some(60_i64)).await;
    let local_values = batch_get_counter_values(windows, &[local.to_owned()], true)
        .await
        .unwrap();
    assert_eq!(local_values, vec![Some(CacheCounterValue::Float(9.0_f64))]);
    assert_eq!(raw_get(&mut connection, local).await, None);
    usage
        .set_local_counter("token-window-nan", f64::NAN, None)
        .await;
    let nan_values = batch_get_counter_values(windows, &["token-window-nan".to_owned()], true)
        .await
        .unwrap();
    assert_eq!(nan_values, vec![None]);
}

#[test]
fn v3_limiter_assembly_gauges_and_adjustments_share_clock() {
    let cache = dual(None);
    let limiter = v3_limiter(tuned_inputs(Arc::clone(&cache)));
    assert_limiter_settings(&limiter);
    assert_model_group_resolver(&limiter);
    assert_shared_window_arcs(&limiter);
    assert_clock_time_bounds(&limiter.hook.assembly.clock);
}

#[rstest]
#[case::below(3_i64, None)]
#[case::at_threshold(4_i64, None)]
#[case::above(5_i64, Some(10_i64))]
#[tokio::test]
async fn v3_limiter_dynamic_rpm_uses_configured_health_threshold(
    #[case] failures: i64,
    #[case] expected_rpm: Option<i64>,
) {
    let lookup = BTreeMap::from([(
        "DYNAMIC_RATE_LIMIT_ERROR_THRESHOLD_PER_MINUTE".to_owned(),
        "4".to_owned(),
    )]);
    let mut setup = inputs(Settings::default(), dual(None));
    setup.health_settings = dynamic_rate_limit_health::Raw::default()
        .convert(&lookup)
        .unwrap();
    setup.ports.health = Arc::new(MinuteFailures(failures));
    let limiter = v3_limiter(setup);
    assert_eq!(limiter.hook.error_threshold_per_minute, 4_i64);

    let fields = serde_json::from_str(
        r#"{"api_key":"key-1","rpm_limit":10,"metadata":{"rpm_limit_type":"dynamic"}}"#,
    )
    .unwrap();
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    let data = serde_json::from_str(r#"{"model":"model-a"}"#).unwrap();
    let descriptors = limiter
        .hook
        .build_request_rate_limit_descriptors(&auth, &data, None)
        .await
        .unwrap();
    let key = descriptors.first().unwrap();
    assert_eq!(key.key, "api_key");
    assert_eq!(
        key.rate_limit.as_ref().unwrap().requests_per_unit,
        expected_rpm
    );
}

#[tokio::test]
async fn v3_limiter_batch_store_local_save_pop_refund() {
    let cache = dual(None);
    let store = local_batch_store(Arc::clone(&cache), "worker-a");
    let grant = memory_grant(4_i64, "worker-a");
    let record = ReservationRecord::from(&grant);
    let record_key = "batch_enqueued_token_reservation:batch-local";
    store.save_reservation("batch-local", &grant).await.unwrap();
    assert!(cache.get_cache(record_key, true).is_some());
    let popped = store.pop_reservation("batch-local").await.unwrap();
    assert_eq!(popped, Some(record.clone()));
    assert!(cache.get_cache(record_key, true).is_none());
    assert_eq!(store.pop_reservation("batch-local").await.unwrap(), None);
    let counter_key = "batch_enqueued_tokens:api_key:k1";
    seed_local(&cache, counter_key, &Json::Number(Number::from(10_i64)));
    store.refund(&record).await.unwrap();
    assert_eq!(
        cache.get_cache(counter_key, true),
        Some(counter_json(6_i64))
    );
    store.refund(&record).await.unwrap();
    assert_eq!(
        cache.get_cache(counter_key, true),
        Some(counter_json(2_i64))
    );
    let large = memory_record(7_i64, "worker-a");
    store.refund(&large).await.unwrap();
    assert!(cache.get_cache(counter_key, true).is_none());
}

#[tokio::test]
async fn v3_limiter_batch_store_local_edge_cases() {
    let cache = dual(None);
    let store = local_batch_store(Arc::clone(&cache), "worker-a");
    let counter_key = "batch_enqueued_tokens:api_key:k1";
    let ten = counter_json(10_i64);
    seed_local(&cache, counter_key, &ten);
    let foreign = memory_record(3_i64, "worker-b");
    store.refund(&foreign).await.unwrap();
    assert_eq!(cache.get_cache(counter_key, true), Some(ten.clone()));
    let zero = memory_record(0_i64, "worker-a");
    store.refund(&zero).await.unwrap();
    assert_eq!(cache.get_cache(counter_key, true), Some(ten.clone()));
    let mut empty_scopes = memory_record(3_i64, "worker-a");
    empty_scopes.scopes = Vec::new();
    store.refund(&empty_scopes).await.unwrap();
    assert_eq!(cache.get_cache(counter_key, true), Some(ten));
    seed_local(&cache, counter_key, &Json::Text("+5".to_owned()));
    let text_grant = memory_record(2_i64, "worker-a");
    store.refund(&text_grant).await.unwrap();
    let three = counter_json(3_i64);
    assert_eq!(cache.get_cache(counter_key, true), Some(three));
    let abc = Json::Text("abc".to_owned());
    seed_local(&cache, counter_key, &abc);
    let error = store.refund(&text_grant).await.unwrap_err();
    assert!(matches!(error, BatchEnqueuedRefundError::Store(_)));
    let mut redis_grant = memory_record(2_i64, "");
    redis_grant.backend = ReservationBackend::Redis;
    store.refund(&redis_grant).await.unwrap();
    assert_eq!(cache.get_cache(counter_key, true), Some(abc));
}

#[tokio::test]
async fn v3_limiter_batch_store_pops_local_json_record() {
    let cache = dual(None);
    let limiter = v3_limiter(inputs(Settings::default(), Arc::clone(&cache)));
    let record = memory_record(4_i64, "worker-a");
    let stored: Json = serde_json::from_str(&serde_json::to_string(&record).unwrap()).unwrap();
    let key = "batch_enqueued_token_reservation:json-record";
    seed_local(&cache, key, &stored);
    let popped = limiter
        .batch_store
        .pop_reservation("json-record")
        .await
        .unwrap();
    assert_eq!(popped, Some(record));
    assert!(cache.get_cache(key, true).is_none());
}

#[tokio::test]
async fn v3_limiter_batch_store_local_malformed_record() {
    let cache = dual(None);
    let store = local_batch_store(Arc::clone(&cache), "worker-a");
    let bad_key = "batch_enqueued_token_reservation:bad-batch";
    let bad_record = Json::Text(serde_json::to_string("not-json").unwrap());
    seed_local(&cache, bad_key, &bad_record);
    assert_eq!(store.pop_reservation("bad-batch").await.unwrap(), None);
    assert!(cache.get_cache(bad_key, true).is_none());
}

#[tokio::test]
async fn v3_limiter_batch_store_uses_redis_scripts() {
    let fixture = RedisFixture::start().await.unwrap();
    let cache = dual(Some(redis_cache(&fixture).await));
    let mut connection = raw_connection(&fixture).await;
    let limiter = v3_limiter(inputs(Settings::default(), Arc::clone(&cache)));
    let store: &Arc<dyn BatchEnqueuedTokenStore> = &limiter.batch_store;
    let grant = make_grant(4_i64, vec![token_scope()], ReservationBackend::Redis, "");
    let record = ReservationRecord::from(&grant);
    let record_key = "batch_enqueued_token_reservation:batch-redis";
    store.save_reservation("batch-redis", &grant).await.unwrap();
    let stored = raw_get(&mut connection, record_key).await.unwrap();
    let decoded: ReservationRecord = serde_json::from_str(&stored).unwrap();
    assert_eq!(decoded, record);
    assert!(raw_ttl(&mut connection, record_key).await > 0_i64);
    let popped = store.pop_reservation("batch-redis").await.unwrap();
    assert_eq!(popped, Some(record.clone()));
    assert_eq!(
        raw_get(&mut connection, record_key).await,
        Some(String::new())
    );
    assert!(raw_ttl(&mut connection, record_key).await > 0_i64);
    assert_eq!(store.pop_reservation("batch-redis").await.unwrap(), None);
    assert_eq!(store.pop_reservation("batch-missing").await.unwrap(), None);
    let counter_key = "batch_enqueued_tokens:api_key:k1";
    raw_set(&mut connection, counter_key, "10").await;
    store.refund(&record).await.unwrap();
    assert_eq!(
        raw_get(&mut connection, counter_key).await,
        Some("6".to_owned())
    );
    let mut large = record.clone();
    large.tokens = 7_i64;
    store.refund(&large).await.unwrap();
    assert_eq!(raw_get(&mut connection, counter_key).await, None);
}

#[test]
fn estimation_follows_a_swapped_cost_map() {
    let store = Arc::new(CatalogStore::bundled());
    let original = store.load();
    let translation = OwnedTranslation::new(
        Arc::new(RouterHandle::default()),
        Arc::clone(&store),
        &original.catalog,
    );
    let classified = || {
        translation.select_resolution(|resolution, capabilities| {
            (
                resolution.catalog.lookup.contains_key("fresh-text"),
                capabilities.text_models.contains("fresh-text"),
                capabilities.chat_models.contains("fresh-chat"),
            )
        })
    };
    assert_eq!(classified(), (false, false, false));
    let bytes = br#"{
        "fresh-text":{"litellm_provider":"text-completion-openai","mode":"completion"},
        "fresh-chat":{"litellm_provider":"openai","mode":"chat"}
    }"#;
    let catalog = ModelCatalog::parse(bytes, UnknownFields::Warn).unwrap();
    store.store(Arc::new(CatalogSnapshot::from(Arc::new(catalog))));
    assert_eq!(classified(), (true, true, true));
    let installed = store.load();
    store.store(original);
    assert_eq!(classified(), (false, true, true));
    let late = OwnedTranslation::new(Arc::new(RouterHandle::default()), store, &installed.catalog);
    assert!(
        late.select_resolution(|_, capabilities| capabilities.text_models.contains("fresh-text"))
    );
}
