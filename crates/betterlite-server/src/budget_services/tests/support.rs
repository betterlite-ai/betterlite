#![cfg(test)]

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::error::Error;
use std::future::Future;
use std::future::ready;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use betterlite_auth::budget_primitives::window_start::DurationParser;
use betterlite_auth::model_budget_limiter::clock::{BudgetClock, SystemClock as UptimeClock};
use betterlite_auth::model_budget_values::amount_text::amount_from_text;
use betterlite_auth::model_budget_values::budget_scope::BudgetScope;
use betterlite_auth::model_budget_values::candidates::BedrockCatalog;
use betterlite_auth::model_budget_values::spend_keys::model_budget_spend_cache_key;
use betterlite_auth::model_budget_values::spend_reads::CachedSpend;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::spend_counter_batch::scope::SpendCounterScope;
use betterlite_auth::spend_reseed::locks::LockRegistry;
use betterlite_auth::spend_reseed::reseed::SpendCounterReseed;
use betterlite_auth::spend_reseed::rows::{
    SpendAggregateRow, SpendCounterRows, WindowEntity, WindowSpendRow,
};
use betterlite_auth::spend_writes::source::SourceSpendCache;
use betterlite_cache::backend::memory::MemoryCacheOps as _;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_failures::gate::{
    DbLookupStallTracker, LoopBoundSemaphore, SystemClock,
};
use betterlite_db::spend_rows::rows::{
    SpendCounterRows as DbSpendCounterRows, SpendRow as DbSpendRow, SpendRowLookup,
};
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::fields::payload::StandardLoggingPayload;
use betterlite_models::decisions::Json;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_cache::connect::{RedisCacheOptions, connect};
use betterlite_redis::redis_client_reuse::breaker::{BreakerAdmission, BreakerOpen};
use betterlite_redis::redis_client_reuse::breaker_gate::BreakerGate;
use betterlite_redis::redis_client_reuse::service_event::ServiceEvent;
use betterlite_redis::redis_client_reuse::service_hooks::ServiceHooks;
use betterlite_redis::redis_client_reuse::store::RedisClientStore;
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_redis::redis_connection_settings::model::settings::RedisOverrides;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_redis_fixture::server::RedisFixture;
use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use rust_decimal::Decimal;
use tokio_util::task::TaskTracker;

use crate::budget_services::cache::values::spend_from_cached_value;
use crate::budget_services::{BudgetServices, LimiterParts, SettlementParts};

pub(super) const KEY_TOKEN: &str =
    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
pub(super) const USER_ID: &str = "u1";
pub(super) const TEAM_ID: &str = "t1";
pub(super) const END_USER_ID: &str = "eu1";
pub(super) const MODEL: &str = "gpt-4o";
pub(super) const OTHER_MODEL: &str = "gpt-4o-audio";
pub(super) const FALLBACK_MODEL: &str = "gpt-4o-mini";
pub(super) const DAY_SECONDS: i64 = 86_400;

pub(super) const ZERO_CAP: &str = r#"{"gpt-4o": {"max_budget": 0, "budget_duration": "1d"}}"#;
pub(super) const CAP_TWO: &str = r#"{"gpt-4o": {"max_budget": 2, "budget_duration": "1d"}}"#;
pub(super) const CAP_THREE: &str = r#"{"gpt-4o": {"max_budget": 3, "budget_duration": "1d"}}"#;
pub(super) const FALLBACK_CAPS: &str = r#"{"gpt-4o": {"max_budget": 2, "budget_duration": "1d"}, "gpt-4o-mini": {"max_budget": 5, "budget_duration": "1d"}}"#;
pub(super) const FALLBACK_CHAIN: &str = r#"{"gpt-4o": ["gpt-4o-mini"]}"#;

pub(super) fn cache() -> Arc<DualCache<LocalMemoryOps>> {
    let memory = LocalMemoryOps::new(1_024, Arc::new(|| 0.0_f64)).expect("the memory cache");
    Arc::new(DualCache::new(
        Arc::new(memory),
        None,
        DualCacheSettings {
            default_in_memory_ttl: None,
            default_redis_ttl: None,
            batch_cache_expiry: None,
            max_redis_batch_cache_size: 1_000,
            redis_delete_chunk_size: 1_000,
        },
    ))
}

pub(super) async fn redis_cache(fixture: &RedisFixture) -> Arc<RedisCache> {
    let url = serde_json::to_string(fixture.as_ref()).expect("the fixture url");
    let overrides: RedisOverrides =
        serde_json::from_str(&format!(r#"{{"url":{url}}}"#)).expect("the redis overrides");
    let options = RedisCacheOptions {
        overrides,
        family: RedisCacheFamily::Standalone,
        namespace: None,
        default_ttl: 60,
        redis_flush_size: None,
        default_major_version: 7,
        factory: Arc::new(LiveClientFactory::new(None)),
        store: Arc::new(RedisClientStore::new()),
        hooks: Arc::new(NoHooks),
        gate: Arc::new(OpenGate),
    };
    let cache = connect(options, &BTreeMap::new())
        .await
        .expect("a connected cache");
    Arc::new(cache)
}

// redis stores the spend as a bare JSON number, which the cache decoder hands back as the arbitrary-precision marker
pub(super) async fn redis_number(redis: &RedisCache, key: &str) -> Option<Decimal> {
    let value = redis.async_get_cache(key).await.expect("the redis read")?;
    match spend_from_cached_value(value)? {
        CachedSpend::Number(amount) => Some(amount),
        CachedSpend::Text(text) => amount_from_text(text.trim()),
        CachedSpend::Unreadable => None,
    }
}

struct NoHooks;

impl ServiceHooks for NoHooks {
    fn success(&self, _event: &ServiceEvent) {}

    fn failure(&self, _event: &ServiceEvent, _error: &(dyn Error + Send + Sync)) {}
}

struct OpenGate;

impl BreakerGate for OpenGate {
    fn enter(&self, _name: &'static str) -> Result<BreakerAdmission, BreakerOpen> {
        Ok(BreakerAdmission::from(0_u64))
    }

    fn exit(&self, _admission: BreakerAdmission) {}

    fn record_failure(&self, _error: &(dyn Error + Send + Sync)) {}

    fn swallowed(&self, _admission: &BreakerAdmission, _error: &(dyn Error + Send + Sync)) {}
}

pub(super) fn limiter_parts() -> LimiterParts {
    LimiterParts {
        durations: Box::new(FixedDurations),
        catalog: Box::new(PlainModels),
        clock: Box::new(FixedClock),
        spend_clock: Arc::new(|| 1_700_000_000.0_f64),
        budget_exceeded_status: 422,
        tasks: TaskTracker::new(),
    }
}

pub(super) fn settlement_parts() -> SettlementParts<FakeRows> {
    SettlementParts {
        batch: Arc::new(SpendCounterScope::default()),
        reseed: Arc::new(SpendCounterReseed {
            rows: None,
            locks: LockRegistry::from(1_000_i64),
            clock: Box::new(UptimeClock {
                started: Instant::now(),
            }),
            durations: Arc::new(FixedDurations),
            tasks: TaskTracker::new(),
            gate: Arc::new(LoopBoundSemaphore {
                value: 25,
                slot: Mutex::new(None),
            }),
            stall_tracker: Arc::new(DbLookupStallTracker {
                clock: SystemClock,
                last_hit: Mutex::new(None),
            }),
            deadline_seconds: 5.0_f64,
        }),
        sources: Arc::new(NoSources),
    }
}

pub(super) fn services(
    cache: &Arc<DualCache<LocalMemoryOps>>,
    reservations_enabled: bool,
) -> BudgetServices {
    BudgetServices::new(
        Arc::clone(cache),
        Some(settlement_parts()),
        limiter_parts(),
        reservations_enabled,
    )
    .expect("the budget services")
}

pub(super) fn disabled_services(cache: &Arc<DualCache<LocalMemoryOps>>) -> BudgetServices {
    BudgetServices::new::<_, FakeRows>(Arc::clone(cache), None, limiter_parts(), false)
        .expect("the disabled budget services")
}

pub(super) async fn charged_services() -> BudgetServices {
    let cache = cache();
    let services = services(&cache, true);
    let callback = services.callback();
    let key_user_end = budget_metadata(Some(CAP_TWO), None, Some(CAP_TWO), Some(CAP_TWO));
    callback
        .async_log_success_event(event(key_user_end, Some(MODEL), "3", Some(END_USER_ID)))
        .await
        .unwrap();
    let team_only = budget_metadata(None, Some(CAP_THREE), None, None);
    callback
        .async_log_success_event(event(team_only, Some(MODEL), "4", None))
        .await
        .unwrap();
    services
}

pub(super) fn auth_with(
    key_cap: Option<&str>,
    user_cap: Option<&str>,
    team_cap: Option<&str>,
    end_user_cap: Option<&str>,
    fallbacks: Option<&str>,
) -> UserAPIKeyAuth {
    let mut fields = BTreeMap::new();
    fields.insert("token".to_owned(), JsonData::String(KEY_TOKEN.to_owned()));
    fields.insert(
        "key_alias".to_owned(),
        JsonData::String("key-alias".to_owned()),
    );
    fields.insert("user_id".to_owned(), JsonData::String(USER_ID.to_owned()));
    fields.insert("team_id".to_owned(), JsonData::String(TEAM_ID.to_owned()));
    fields.insert(
        "end_user_id".to_owned(),
        JsonData::String(END_USER_ID.to_owned()),
    );
    for (name, cap) in [
        ("model_max_budget", key_cap),
        ("user_model_max_budget", user_cap),
        ("team_model_max_budget", team_cap),
        ("end_user_model_max_budget", end_user_cap),
    ] {
        if let Some(text) = cap {
            fields.insert(name.to_owned(), JsonData::Object(budget_map(text)));
        }
    }
    if let Some(text) = fallbacks {
        let chain: JsonData = serde_json::from_str(text).expect("the fallback chain");
        fields.insert("budget_fallbacks".to_owned(), chain);
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the virtual key")
}

pub(super) fn capped_auth() -> UserAPIKeyAuth {
    auth_with(
        Some(CAP_TWO),
        Some(CAP_TWO),
        Some(CAP_THREE),
        Some(CAP_TWO),
        Some(FALLBACK_CHAIN),
    )
}

pub(super) fn zero_auth() -> UserAPIKeyAuth {
    let zero = Some(ZERO_CAP);
    auth_with(zero, zero, zero, zero, None)
}

pub(super) fn fallback_auth() -> UserAPIKeyAuth {
    auth_with(Some(FALLBACK_CAPS), None, None, None, Some(FALLBACK_CHAIN))
}

pub(super) fn budget_map(text: &str) -> BTreeMap<String, JsonData> {
    serde_json::from_str(text).expect("the budget map")
}

pub(super) fn budget_metadata(
    key: Option<&str>,
    team: Option<&str>,
    user: Option<&str>,
    end_user: Option<&str>,
) -> IndexMap<String, Json> {
    let mut fields = IndexMap::new();
    for (name, map) in [
        ("user_api_key_model_max_budget", key),
        ("user_api_key_team_model_max_budget", team),
        ("user_api_key_user_model_max_budget", user),
        ("user_api_key_end_user_model_max_budget", end_user),
    ] {
        if let Some(text) = map {
            let value: Json = serde_json::from_str(text).expect("the budget metadata");
            fields.insert(name.to_owned(), value);
        }
    }
    fields
}

pub(super) fn event(
    metadata: IndexMap<String, Json>,
    model_group: Option<&str>,
    response_cost: &str,
    end_user: Option<&str>,
) -> Arc<LoggerEvent> {
    Arc::new(LoggerEvent {
        payload: Arc::new(payload(model_group, response_cost, end_user)),
        dynamic_params: Arc::new(Json::Object(IndexMap::new())),
        litellm_metadata: Arc::new(metadata),
        stream: false,
        guardrail_snapshot: None,
    })
}

pub(super) fn batch_event(
    metadata: IndexMap<String, Json>,
    batch_id: &str,
    response: Option<Json>,
) -> Arc<LoggerEvent> {
    let mut logged = payload(Some(MODEL), "1", None);
    logged.id = batch_id.to_owned();
    logged.call_type = "aretrieve_batch".to_owned();
    logged.response = response;
    Arc::new(LoggerEvent {
        payload: Arc::new(logged),
        dynamic_params: Arc::new(Json::Object(IndexMap::new())),
        litellm_metadata: Arc::new(metadata),
        stream: false,
        guardrail_snapshot: None,
    })
}

pub(super) fn logged_response(id: &str) -> Json {
    Json::Object(IndexMap::from([(
        "id".to_owned(),
        Json::Text(id.to_owned()),
    )]))
}

fn payload(
    model_group: Option<&str>,
    response_cost: &str,
    end_user: Option<&str>,
) -> StandardLoggingPayload {
    let text = format!(
        r#"{{"id": "payload", "trace_id": "trace", "session_id": "session", "call_type": "completion",
        "response_cost": {response_cost}, "status": "success",
        "status_fields": {{"llm_api_status": "success", "guardrail_status": "not_run"}},
        "total_tokens": 0, "prompt_tokens": 0, "completion_tokens": 0,
        "startTime": 0, "endTime": 0, "completionStartTime": 0, "response_time": 0,
        "model_map_information": {{}}, "model": "{MODEL}", "api_base": "",
        "metadata": {{"user_api_key_hash": "{KEY_TOKEN}", "user_api_key_team_id": "{TEAM_ID}",
        "user_api_key_user_id": "{USER_ID}", "user_api_key_end_user_id": "{END_USER_ID}"}},
        "saved_cache_cost": 0, "request_tags": [], "model_parameters": {{}}, "hidden_params": {{}}}}"#
    );
    let mut payload: StandardLoggingPayload =
        serde_json::from_str(&text).expect("the logging payload");
    payload.model_group = model_group.map(str::to_owned);
    payload.end_user = end_user.map(str::to_owned);
    payload
}

pub(super) fn seed_spend(cache: &DualCache<LocalMemoryOps>, key: &str, amount: f64) {
    let _counted = cache
        .in_memory_cache
        .increment_cache(key, amount, None)
        .expect("the seeded spend");
}

pub(super) async fn counter(cache: &DualCache<LocalMemoryOps>, key: &str) -> Option<Decimal> {
    let stored = cache.async_get_cache(key, true).await?;
    match stored {
        Json::Number(number) => amount_from_text(&number.to_string()),
        Json::Text(text) => amount_from_text(text.trim()),
        Json::Null | Json::Bool(_) | Json::List(_) | Json::Object(_) => None,
    }
}

pub(super) fn key_spend_key(model: &str) -> String {
    model_budget_spend_cache_key(BudgetScope::Key, KEY_TOKEN, model, "1d")
}

pub(super) struct FakeRows;

impl SpendCounterRows for FakeRows {
    type Error = Infallible;

    fn window_row(
        &self,
        _entity: WindowEntity,
        _entity_id: &str,
        _window_duration: &str,
    ) -> impl Future<Output = Result<Option<WindowSpendRow>, Infallible>> {
        ready(Ok(None))
    }

    fn window_log_rows(
        &self,
        _entity: WindowEntity,
        _entity_id: &str,
        _window_start: DateTime<Utc>,
    ) -> impl Future<Output = Result<Vec<SpendAggregateRow>, Infallible>> {
        ready(Ok(Vec::new()))
    }
}

impl DbSpendCounterRows for FakeRows {
    type Error = Infallible;

    fn spend_row(
        &self,
        _lookup: SpendRowLookup<'_>,
    ) -> impl Future<Output = Result<Option<DbSpendRow>, Infallible>> {
        ready(Ok(None))
    }
}

pub(super) struct NoSources;

#[async_trait::async_trait]
impl SourceSpendCache for NoSources {
    async fn cached(&self, _cache_key: &str) -> Option<Json> {
        None
    }
}

pub(super) struct FixedDurations;

impl DurationParser for FixedDurations {
    fn seconds(&self, _spec: &str, _now: DateTime<Utc>) -> Option<i64> {
        Some(DAY_SECONDS)
    }
}

pub(super) struct PlainModels;

impl BedrockCatalog for PlainModels {
    fn base_model(&self, model: &str) -> String {
        model.to_owned()
    }

    fn prices_as_bedrock(&self, _base_model: &str) -> bool {
        false
    }
}

pub(super) struct FixedClock;

impl BudgetClock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        DateTime::from_timestamp(1_700_000_000, 0).expect("the fixed clock")
    }

    fn uptime(&self) -> Duration {
        Duration::ZERO
    }
}
