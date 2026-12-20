use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::sync::{Arc, PoisonError};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::batch_enqueued_reserve::store::{
    BatchEnqueuedReserveError, EnqueuedTokenCounters,
};
use betterlite_core::api::batch_enqueued_reserve::{
    BatchEnqueuedTokenReservation, BatchEnqueuedTokenScope, ReservationBackend as EnqueuedBackend,
    ScopeKey,
};
use betterlite_core::api::batch_limit_counters::ports::{
    BatchCounterLimiter as _, BatchCounterStash, BatchWindowCache,
};
use betterlite_core::api::batch_limit_counters::records::{
    BatchCounterLimitType, BatchReservationBackend, BatchTpdRefundOperation, WindowStartValue,
};
use betterlite_core::api::batch_limit_descriptors::descriptors::{
    BatchDescriptorIncrements, BatchDescriptorRateLimit, BatchLimitDescriptor,
};
use betterlite_core::api::batch_limit_descriptors::input::BatchModelUsage;
use betterlite_core::api::batch_limit_descriptors::limiter::BatchLimiterSource as _;
use betterlite_core::api::batch_precall::ports::{
    BatchPrecallMemory, BatchPrecallRemote, BatchPrecallStash,
};
use betterlite_core::api::request_destination::RequestData;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_rate_limit::limiter_records::ReservationBackend;
use betterlite_rate_limit::request_stash::RequestStashSlot;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_cache::connect::{RedisCacheOptions, connect};
use betterlite_redis::redis_client_reuse::breaker::{BreakerAdmission, BreakerOpen};
use betterlite_redis::redis_client_reuse::breaker_gate::BreakerGate;
use betterlite_redis::redis_client_reuse::service_event::ServiceEvent;
use betterlite_redis::redis_client_reuse::service_hooks::ServiceHooks;
use betterlite_redis::redis_client_reuse::store::RedisClientStore;
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_redis::redis_connection_settings::model::scalars::IntOrText;
use betterlite_redis::redis_connection_settings::model::settings::RedisOverrides;
use betterlite_redis::redis_live_client::LiveClientFactory;
use indexmap::IndexMap;
use serde_json::Number;

use super::super::ports::cache::{local_options, window_start_from_json};
use super::super::ports::limiter::{HookDescriptorSource, PreCallBatchLimiter};
use super::super::ports::principal_from_auth;
use super::super::ports::stash::SlotBatchStash;
use super::{FILE, auth, batch_data, dual, hook_request, number, rig};
use crate::proxy_logging::v3_limiter::caches::UsageCachePorts;

struct SilentHooks;

impl ServiceHooks for SilentHooks {
    fn success(&self, _event: &ServiceEvent) {}

    fn failure(&self, _event: &ServiceEvent, _error: &(dyn StdError + Send + Sync)) {}
}

struct OpenGate;

impl BreakerGate for OpenGate {
    fn enter(&self, _name: &'static str) -> Result<BreakerAdmission, BreakerOpen> {
        Ok(BreakerAdmission::from(0_u64))
    }

    fn exit(&self, _admission: BreakerAdmission) {}

    fn record_failure(&self, _error: &(dyn StdError + Send + Sync)) {}

    fn swallowed(&self, _admission: &BreakerAdmission, _error: &(dyn StdError + Send + Sync)) {}
}

async fn unreachable_redis() -> Arc<RedisCache> {
    let mut overrides: RedisOverrides =
        serde_json::from_str("{}").expect("the empty overrides deserialize");
    overrides.host = Some("127.0.0.1".to_owned());
    overrides.port = Some(IntOrText::Value(1_i64));
    let options = RedisCacheOptions {
        overrides,
        family: RedisCacheFamily::Standalone,
        namespace: None,
        default_ttl: 60_i64,
        redis_flush_size: None,
        default_major_version: 7_u32,
        factory: Arc::new(LiveClientFactory::new(None)),
        store: Arc::new(RedisClientStore::new()),
        hooks: Arc::new(SilentHooks),
        gate: Arc::new(OpenGate),
    };
    let cache = connect(options, &BTreeMap::new())
        .await
        .expect("the cache opens without a server");
    Arc::new(cache)
}

fn project_auth() -> UserAPIKeyAuth {
    auth(
        r#"{"api_key":"key-1","project_id":"proj-1","project_metadata":{"model_itpm_limit":{"gpt-4o":6},"model_otpm_limit":{"gpt-4o":5}}}"#,
    )
}

#[test]
fn batch_limiter_cache_local_options_force_ttl_and_local_only() {
    let with_ttl = local_options(Some(1.5_f64));
    assert_eq!(with_ttl.ttl, Some(1.5_f64));
    assert!(with_ttl.local_only);
    assert!(!with_ttl.refresh_ttl);
    let no_ttl = local_options(None);
    assert_eq!(no_ttl.ttl, None);
    assert!(no_ttl.local_only);
    assert!(!no_ttl.refresh_ttl);
}

#[tokio::test]
async fn batch_limiter_memory_ports_store_and_list_entries() {
    let cache = dual();
    let ports = UsageCachePorts {
        cache: Arc::clone(&cache),
    };
    assert!(ports.keys().is_empty());
    <UsageCachePorts as BatchPrecallMemory>::set(&ports, "alpha", number(1_i64), 60.0_f64)
        .await
        .unwrap();
    ports
        .set_many(
            vec![
                ("beta".to_owned(), number(2_i64)),
                ("gamma".to_owned(), number(3_i64)),
            ],
            60.0_f64,
        )
        .await
        .unwrap();
    let keys = ports.keys();
    assert_eq!(keys.len(), 3_usize);
    assert!(keys.contains(&"alpha".to_owned()));
    assert!(keys.contains(&"beta".to_owned()));
    assert!(keys.contains(&"gamma".to_owned()));
    assert_eq!(
        <UsageCachePorts as BatchPrecallMemory>::get(&ports, "alpha").unwrap(),
        Some(number(1_i64))
    );
    assert_eq!(
        <UsageCachePorts as BatchPrecallMemory>::get(&ports, "missing").unwrap(),
        None
    );
    assert_eq!(cache.get_cache("beta", true), Some(number(2_i64)));
    assert_eq!(cache.get_cache("gamma", true), Some(number(3_i64)));
}

#[test]
fn batch_limiter_window_start_json_conversion_accepts_numbers_and_text() {
    assert_eq!(
        window_start_from_json(&number(42_i64)),
        Some(WindowStartValue::Integer(42_i64))
    );
    let float = Json::Number(Number::from_f64(1.5_f64).unwrap());
    assert_eq!(
        window_start_from_json(&float),
        Some(WindowStartValue::Float(1.5_f64))
    );
    assert_eq!(
        window_start_from_json(&Json::Text("7".to_owned())),
        Some(WindowStartValue::Text("7".to_owned()))
    );
    assert_eq!(window_start_from_json(&Json::Null), None);
    assert_eq!(window_start_from_json(&Json::Bool(true)), None);
    assert_eq!(window_start_from_json(&Json::List(Vec::new())), None);
    assert_eq!(
        window_start_from_json(&Json::Object(JsonObject::new())),
        None
    );
}

#[tokio::test]
async fn batch_limiter_window_cache_reads_stored_starts() {
    let cache = dual();
    let ports = UsageCachePorts {
        cache: Arc::clone(&cache),
    };
    cache.set_cache("win-int", &number(42_i64), local_options(Some(60.0_f64)));
    cache.set_cache(
        "win-text",
        &Json::Text("window-7".to_owned()),
        local_options(Some(60.0_f64)),
    );
    let integer = <UsageCachePorts as BatchWindowCache>::get(&ports, "win-int")
        .await
        .unwrap();
    assert_eq!(integer, Some(WindowStartValue::Integer(42_i64)));
    let text = <UsageCachePorts as BatchWindowCache>::get(&ports, "win-text")
        .await
        .unwrap();
    assert_eq!(text, Some(WindowStartValue::Text("window-7".to_owned())));
}

#[tokio::test]
async fn batch_limiter_window_cache_ignores_null_and_missing() {
    let cache = dual();
    let ports = UsageCachePorts {
        cache: Arc::clone(&cache),
    };
    cache.set_cache("win-null", &Json::Null, local_options(Some(60.0_f64)));
    let null = <UsageCachePorts as BatchWindowCache>::get(&ports, "win-null")
        .await
        .unwrap();
    assert_eq!(null, None);
    let missing = <UsageCachePorts as BatchWindowCache>::get(&ports, "missing")
        .await
        .unwrap();
    assert_eq!(missing, None);
}

#[tokio::test]
async fn batch_limiter_remote_ports_report_no_redis_and_read_local_entries() {
    let cache = dual();
    let ports = UsageCachePorts {
        cache: Arc::clone(&cache),
    };
    cache.set_cache("local", &number(5_i64), local_options(Some(60.0_f64)));
    assert!(!ports.is_redis());
    assert_eq!(ports.cache_key(&RequestData::new()), None);
    assert!(ports.scan("*", 10_usize).await.unwrap().is_empty());
    assert_eq!(
        <UsageCachePorts as BatchPrecallRemote>::get(&ports, "local")
            .await
            .unwrap(),
        Some(number(5_i64))
    );
    assert_eq!(
        <UsageCachePorts as BatchPrecallRemote>::get(&ports, "missing")
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn batch_limiter_remote_ports_detect_attached_redis() {
    let cache = dual();
    let redis = unreachable_redis().await;
    *cache
        .redis_cache
        .write()
        .unwrap_or_else(PoisonError::into_inner) = Some(redis);
    let ports = UsageCachePorts { cache };
    assert!(ports.is_redis());
}

#[test]
fn batch_limiter_enqueued_counters_read_integer_shapes() {
    let cache = dual();
    let mut ports = UsageCachePorts {
        cache: Arc::clone(&cache),
    };
    assert_eq!(
        <UsageCachePorts as EnqueuedTokenCounters>::get(&mut ports, "missing").unwrap(),
        None
    );
    cache.set_cache("null", &Json::Null, local_options(Some(60.0_f64)));
    assert_eq!(
        <UsageCachePorts as EnqueuedTokenCounters>::get(&mut ports, "null").unwrap(),
        None
    );
    cache.set_cache("int", &number(7_i64), local_options(Some(60.0_f64)));
    assert_eq!(
        <UsageCachePorts as EnqueuedTokenCounters>::get(&mut ports, "int").unwrap(),
        Some(7_i64)
    );
    cache.set_cache(
        "text",
        &Json::Text("12".to_owned()),
        local_options(Some(60.0_f64)),
    );
    assert_eq!(
        <UsageCachePorts as EnqueuedTokenCounters>::get(&mut ports, "text").unwrap(),
        Some(12_i64)
    );
}

#[test]
fn batch_limiter_enqueued_counters_reject_non_integer_values() {
    let cache = dual();
    let mut ports = UsageCachePorts {
        cache: Arc::clone(&cache),
    };
    let float = Json::Number(Number::from_f64(1.5_f64).unwrap());
    cache.set_cache("float", &float, local_options(Some(60.0_f64)));
    cache.set_cache(
        "bad-text",
        &Json::Text("x".to_owned()),
        local_options(Some(60.0_f64)),
    );
    cache.set_cache("bool", &Json::Bool(true), local_options(Some(60.0_f64)));
    assert!(matches!(
        <UsageCachePorts as EnqueuedTokenCounters>::get(&mut ports, "float"),
        Err(BatchEnqueuedReserveError::StoredCounter)
    ));
    assert!(matches!(
        <UsageCachePorts as EnqueuedTokenCounters>::get(&mut ports, "bad-text"),
        Err(BatchEnqueuedReserveError::StoredCounter)
    ));
    assert!(matches!(
        <UsageCachePorts as EnqueuedTokenCounters>::get(&mut ports, "bool"),
        Err(BatchEnqueuedReserveError::StoredCounter)
    ));
}

#[test]
fn batch_limiter_enqueued_counters_store_values_and_validate_ttl() {
    let cache = dual();
    let mut ports = UsageCachePorts {
        cache: Arc::clone(&cache),
    };
    <UsageCachePorts as EnqueuedTokenCounters>::set(&mut ports, "counter", 9_i64, 30_i64).unwrap();
    assert_eq!(cache.get_cache("counter", true), Some(number(9_i64)));
    assert_eq!(
        <UsageCachePorts as EnqueuedTokenCounters>::get(&mut ports, "counter").unwrap(),
        Some(9_i64)
    );
    let failed = <UsageCachePorts as EnqueuedTokenCounters>::set(&mut ports, "bad", 9_i64, -1_i64)
        .unwrap_err();
    assert!(matches!(
        failed,
        BatchEnqueuedReserveError::TtlOutOfRange { .. }
    ));
}

fn refund_operation(
    key: &str,
    increment_value: i64,
    backend: BatchReservationBackend,
) -> BatchTpdRefundOperation {
    BatchTpdRefundOperation {
        key: key.to_owned(),
        increment_value,
        ttl: 60_i64,
        window_key: format!("{key}-window"),
        expected_window_start: "100".to_owned(),
        reservation_backend: backend,
    }
}

#[test]
fn batch_limiter_stash_round_trips_reservation() {
    let stash = SlotBatchStash(RequestStashSlot::default());
    let reservation = BatchEnqueuedTokenReservation {
        tokens: 10_i64,
        scopes: vec![BatchEnqueuedTokenScope {
            key: ScopeKey::ApiKey,
            value: "key-1".to_owned(),
            limit: 20_i64,
        }],
        backend: EnqueuedBackend::Memory,
        owner: "owner".to_owned(),
        reserved_at_monotonic: 1.5_f64,
    };
    <SlotBatchStash as BatchCounterStash>::set_batch_enqueued_reservation(
        &stash,
        reservation.clone(),
    );
    let created = stash.0.get_or_create();
    let stored = created
        .state
        .lock()
        .unwrap()
        .batch_enqueued_reservation
        .clone();
    assert_eq!(stored, Some(reservation.clone()));
    assert_eq!(
        <SlotBatchStash as BatchPrecallStash>::take_reservation(&stash),
        Some(reservation)
    );
    assert_eq!(
        <SlotBatchStash as BatchPrecallStash>::take_reservation(&stash),
        None
    );
}

#[test]
fn batch_limiter_stash_converts_and_takes_refund_operations() {
    let stash = SlotBatchStash(RequestStashSlot::default());
    let local = refund_operation("local", 7_i64, BatchReservationBackend::Local);
    let redis = refund_operation("redis", 5_i64, BatchReservationBackend::Redis);
    <SlotBatchStash as BatchCounterStash>::set_batch_tpd_refund_ops(
        &stash,
        vec![local.clone(), redis.clone()],
    );
    let created = stash.0.get_or_create();
    let state = created.state.lock().unwrap();
    assert_eq!(state.batch_tpd_refund_ops.len(), 2_usize);
    let first = &state.batch_tpd_refund_ops[0];
    assert_eq!(first.operation.key, "local");
    assert_eq!(first.operation.increment_value.to_bits(), 7.0_f64.to_bits());
    assert_eq!(first.operation.ttl, Some(60_i64));
    assert_eq!(first.window_key.as_deref(), Some("local-window"));
    assert_eq!(first.expected_window_start.as_deref(), Some("100"));
    assert_eq!(first.reservation_backend, Some(ReservationBackend::Local));
    let second = &state.batch_tpd_refund_ops[1];
    assert_eq!(
        second.operation.increment_value.to_bits(),
        5.0_f64.to_bits()
    );
    assert_eq!(second.reservation_backend, Some(ReservationBackend::Redis));
    drop(state);
    let taken = <SlotBatchStash as BatchPrecallStash>::take_refund_operations(&stash);
    assert_eq!(taken, vec![local, redis]);
    assert!(<SlotBatchStash as BatchPrecallStash>::take_refund_operations(&stash).is_empty());
}

#[test]
fn batch_limiter_descriptor_source_builds_key_descriptors() {
    let case = rig(FILE);
    let source = HookDescriptorSource(Arc::clone(&case.limiter.hook));
    let fields = auth(r#"{"api_key":"key-1","tpm_limit":20}"#);
    let descriptors = source
        .descriptors_for(&fields, &RequestData::new())
        .unwrap();
    let expected = vec![BatchLimitDescriptor {
        key: "api_key".to_owned(),
        value: "key-1".to_owned(),
        rate_limit: Some(BatchDescriptorRateLimit {
            requests_per_unit: None,
            tokens_per_unit: Some(20_i64),
            max_parallel_requests: None,
            window_size: Some(60_i64),
        }),
    }];
    assert_eq!(descriptors, expected);
}

#[test]
fn batch_limiter_counter_limiter_builds_base_descriptors() {
    let case = rig(FILE);
    let limiter = PreCallBatchLimiter::new(Arc::clone(&case.limiter.hook));
    let fields = auth(r#"{"api_key":"key-1","tpm_limit":20}"#);
    let descriptors = limiter
        .base_descriptors(&fields, &RequestData::new())
        .unwrap();
    assert_eq!(descriptors.len(), 1_usize);
    assert_eq!(descriptors[0].key, "api_key");
    assert_eq!(descriptors[0].value, "key-1");
    let limit = descriptors[0].rate_limit.as_ref().unwrap();
    assert_eq!(limit.tokens_per_unit, Some(20_i64));
    assert_eq!(limit.window_size, Some(60_i64));
}

#[test]
fn batch_limiter_descriptor_source_builds_project_io_descriptors() {
    let case = rig(FILE);
    let source = HookDescriptorSource(Arc::clone(&case.limiter.hook));
    let fields = project_auth();
    let mut descriptors = Vec::new();
    source.project_io_for(&fields, "gpt-4o", &mut descriptors);
    assert_eq!(descriptors.len(), 2_usize);
    assert_eq!(descriptors[0].key, "model_per_project_itpm");
    assert_eq!(descriptors[0].value, "proj-1:gpt-4o");
    let input = descriptors[0].rate_limit.as_ref().unwrap();
    assert_eq!(input.requests_per_unit, None);
    assert_eq!(input.tokens_per_unit, Some(6_i64));
    assert_eq!(input.window_size, Some(60_i64));
    assert_eq!(descriptors[1].key, "model_per_project_otpm");
    assert_eq!(descriptors[1].value, "proj-1:gpt-4o");
    let output = descriptors[1].rate_limit.as_ref().unwrap();
    assert_eq!(output.tokens_per_unit, Some(5_i64));
}

#[test]
fn batch_limiter_descriptor_source_reads_candidate_count_and_floor() {
    let case = rig(FILE);
    let source = HookDescriptorSource(Arc::clone(&case.limiter.hook));
    let mut body = RequestData::new();
    assert_eq!(source.candidate_count(&body), 1_i64);
    body.insert("n".to_owned(), number(3_i64));
    assert_eq!(source.candidate_count(&body), 3_i64);
    assert_eq!(source.output_floor(None), 1_024_i64);
    assert_eq!(source.output_floor(Some(100_i64)), 25_i64);
    assert_eq!(source.output_floor(Some(2_i64)), 1_i64);
}

#[test]
fn batch_limiter_counter_limiter_builds_project_increments() {
    let case = rig(FILE);
    let limiter = PreCallBatchLimiter::new(Arc::clone(&case.limiter.hook));
    let fields = project_auth();
    let mut usage = IndexMap::new();
    usage.insert(
        "gpt-4o".to_owned(),
        BatchModelUsage {
            total_tokens: 10_i64,
            output_tokens: 5_i64,
        },
    );
    let (descriptors, increments) = limiter.project_io_descriptors(&fields, &usage);
    assert_eq!(descriptors.len(), 2_usize);
    assert_eq!(descriptors[0].key, "model_per_project_itpm");
    assert_eq!(descriptors[1].key, "model_per_project_otpm");
    assert_eq!(
        increments,
        vec![
            BatchDescriptorIncrements {
                requests: 0_i64,
                tokens: 10_i64,
            },
            BatchDescriptorIncrements {
                requests: 0_i64,
                tokens: 5_i64,
            },
        ]
    );
}

#[test]
fn batch_limiter_counter_limiter_formats_rate_limit_keys() {
    let case = rig(FILE);
    let limiter = PreCallBatchLimiter::new(Arc::clone(&case.limiter.hook));
    let requests =
        limiter.create_rate_limit_keys("api_key", "key-1", BatchCounterLimitType::Requests);
    let tokens = limiter.create_rate_limit_keys("api_key", "key-1", BatchCounterLimitType::Tokens);
    let parallel = limiter.create_rate_limit_keys(
        "api_key",
        "key-1",
        BatchCounterLimitType::MaxParallelRequests,
    );
    assert_eq!(requests, "{api_key:key-1}:requests");
    assert_eq!(tokens, "{api_key:key-1}:tokens");
    assert_eq!(parallel, "{api_key:key-1}:max_parallel_requests");
}

#[tokio::test]
async fn batch_limiter_charges_project_io_limits_per_model() {
    let case = rig(FILE);
    let fields = auth(
        r#"{"api_key":"key-1","project_id":"proj-1","project_metadata":{"model_itpm_limit":{"gpt-4o":20},"model_otpm_limit":{"gpt-4o":10}}}"#,
    );
    let stash = RequestStashSlot::default();
    let mut data = batch_data();
    case.limiter
        .hook
        .pre_call_hook(hook_request(&fields, &mut data, &stash))
        .await
        .unwrap();
    assert_eq!(
        case.cache
            .get_cache("{model_per_project_itpm:proj-1:gpt-4o}:tokens", true),
        Some(number(10_i64))
    );
    assert_eq!(
        case.cache
            .get_cache("{model_per_project_otpm:proj-1:gpt-4o}:tokens", true),
        Some(number(5_i64))
    );
}

#[test]
fn batch_limiter_principal_from_auth_keeps_non_null_fields() {
    let fields = auth(r#"{"api_key":"key-1"}"#);
    let principal = principal_from_auth(&fields).unwrap();
    assert_eq!(
        principal.0.get("api_key"),
        Some(&JsonData::String("key-1".to_owned()))
    );
    assert!(
        principal
            .0
            .values()
            .all(|value| !matches!(value, JsonData::Null))
    );
}
