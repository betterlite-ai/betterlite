use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::future::ready;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::collector::TracebackPolicy;
use betterlite_config::spend_queue::SpendQueueSettings;
use betterlite_db::daily_spend_sql::entities::SpendRow;
use betterlite_db::daily_spend_sql::values::SpendColumnValue;
use betterlite_db::key_user_writes::retry::SystemWriteClock;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::migration_ledger::lock::SystemJitter;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::queues::pod_lock::cache::RedisLockCache;
use betterlite_db::queues::pod_lock::owner::PodId;
use betterlite_db::queues::pod_lock::{NoPodLockEventSink, PodLockManager};
use betterlite_db::redis_spend::events::NoRedisBufferEventSink;
use betterlite_db::spend_batches::StatementLimits;
use betterlite_db::spend_commit::daily::postgres::PostgresDailyChunks;
use betterlite_db::spend_flush::daily::DailyCommitParts;
use betterlite_db::spend_flush::monitor::SpendMonitorSettings;
use betterlite_db::spend_log_storage::rows::writer::{SpendLogFailureEvent, SpendLogFailureSink};
use betterlite_db::spend_queues::daily::DailySpendUpdate;
use betterlite_db::spend_queues::events::NoSpendQueueEventSink;
use betterlite_db::spend_writer::NoSpendWriterFailureSink;
use betterlite_db::spend_writer::settings::SpendWriterSettings;
use betterlite_db::tool_policy_store::deadline::TlsCanceller;
use betterlite_db::tool_spend::TokioPause;
use betterlite_db::window_spend::sql::SqlWindowSpendLogs;
use betterlite_db::window_spend::store::WindowSpendStore;
use betterlite_models::price_lookup::{PriceLookup, PriceRecord, PricedModel};
use betterlite_models::savings_pricing::context::ModelIdentity;
use betterlite_postgres_fixture::connection::PostgresFixture;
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
use betterlite_server::spend::runtime::parts::{SpendFlushParts, SpendRuntimeParts};
use betterlite_server::spend::runtime::pricing::{PriceFuture, SpendPricingSource};
use betterlite_server::spend::runtime::{SpendRuntime, SpendRuntimeSettings};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::watch;
use tokio::task::yield_now;
use tokio_postgres::NoTls;
use uuid::Uuid;

use crate::background_jobs::adapters::reset_caches::tests::memory_caches;

// Rows every spend flush test commits against: a key, a user, a team with one member.
pub(crate) const SEED_SQL: &str = r#"
INSERT INTO "LiteLLM_VerificationToken" (token, spend, total_spend) VALUES ('k1', 1, 3);
INSERT INTO "LiteLLM_UserTable" (user_id, spend) VALUES ('u1', 1);
INSERT INTO "LiteLLM_TeamTable" (team_id, spend, members_with_roles) VALUES ('t1', 1, '[{"user_id": "u1", "role": "user"}]');
INSERT INTO "LiteLLM_TeamMembership" (user_id, team_id, spend, total_spend) VALUES ('u1', 't1', 1, 3);
"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(crate) struct Database {
    pub(crate) fixture: PostgresFixture,
    pub(crate) store: Arc<PostgresStore>,
}

impl Database {
    pub(crate) async fn open() -> Self {
        let url = Environment::parse_from(["spend-flush-adapter-tests"])
            .url
            .map(SecretString::from);
        let fixture = PostgresFixture::provision_with_statements(
            url.as_ref(),
            catalog_statements(&PACKAGED_CATALOGS).unwrap(),
        )
        .resolve()
        .await
        .unwrap();
        let config = fixture.options.url.expose_secret().parse().unwrap();
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(4)
            .build()
            .unwrap();
        Self {
            fixture,
            store: Arc::new(PostgresStore { pool: Some(pool) }),
        }
    }

    pub(crate) async fn execute(&self, sql: &str) {
        let client = self.store.session().await.unwrap();
        client.batch_execute(sql).await.unwrap();
    }

    // One text cell, or None when the row is missing.
    pub(crate) async fn text(&self, sql: &str) -> Option<String> {
        let client = self.store.session().await.unwrap();
        client
            .query_opt(sql, &[])
            .await
            .unwrap()
            .map(|row| row.get(0))
    }

    pub(crate) async fn close(self) {
        if let Some(pool) = &self.store.pool {
            pool.close();
        }
        yield_now().await;
        self.fixture.close_async().await.unwrap();
    }
}

// A pricing source over no public rates: the flush tests queue their rows directly and never price one.
struct TestPricing {
    lookup: NoPrices,
    zone: TimeZoneDatabase,
}

struct NoPrices;

impl PriceLookup for NoPrices {
    fn effective_model_info(
        &self,
        _model: &str,
        _custom_llm_provider: Option<&str>,
    ) -> Option<PriceRecord> {
        None
    }

    fn raw_cost_map_entry(&self, _key: &str) -> Option<PriceRecord> {
        None
    }

    fn effective_priced_model(
        &self,
        _model: &str,
        _custom_llm_provider: Option<&str>,
    ) -> Option<PricedModel> {
        None
    }
}

impl SpendPricingSource for TestPricing {
    fn resolve_model(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Option<ModelIdentity> {
        Some(ModelIdentity {
            model: model.to_owned(),
            provider: custom_llm_provider.unwrap_or_default().to_owned(),
        })
    }

    fn deployment_price(&self, _deployment_id: Option<&str>, _model: &str) -> PriceFuture<'_> {
        Box::pin(ready(None::<PricedModel>))
    }

    fn public_lookup(&self) -> &dyn PriceLookup {
        &self.lookup
    }

    fn zone(&self) -> &TimeZoneDatabase {
        &self.zone
    }
}

const STATEMENT_LIMITS: StatementLimits = StatementLimits {
    max_bytes: 2_000_000,
    max_rows: 100,
};

// The runtime every spend flush test commits from, built through SpendRuntime::new; a cache turns the Redis transaction buffer on.
pub(crate) fn spend_runtime(redis: Option<Arc<RedisCache>>) -> Arc<SpendRuntime> {
    let settings = SpendRuntimeSettings {
        writer: SpendWriterSettings::default(),
        queue: SpendQueueSettings {
            queue_capacity: 1000,
            aggregation_threshold: 800,
            flush_count: 1000,
            default_lock_ttl_seconds: 60,
        },
        monitor: SpendMonitorSettings::DEFAULT,
        log_queue_bytes: 1024,
        accounting_capacity: 4,
        use_redis_transaction_buffer: redis.is_some(),
        dequeue_count: 100,
        statement_limits: STATEMENT_LIMITS,
        spend_logs_url: None,
    };
    let leases = Arc::new(PodLockManager::new(
        redis.as_ref().map(|cache| {
            Arc::new(RedisLockCache {
                cache: Arc::clone(cache),
            })
        }),
        60,
        Arc::new(NoPodLockEventSink),
        PodId::try_from(Uuid::new_v4()).unwrap(),
    ));
    let parts = SpendRuntimeParts {
        spend_logs: None,
        redis,
        pricing: Arc::new(TestPricing {
            lookup: NoPrices,
            zone: TimeZoneDatabase::none(),
        }),
        leases,
        failures: Arc::new(NoSpendWriterFailureSink),
        queue_events: Arc::new(NoSpendQueueEventSink),
        redis_events: Arc::new(NoRedisBufferEventSink),
        tracebacks: watch::channel(TracebackPolicy::default()).1,
    };
    SpendRuntime::new(settings, parts).unwrap()
}

// The production writers and caches over the case's database, with the failure sink the test reads.
pub(crate) fn flush_parts(
    store: &Arc<PostgresStore>,
    failures: Arc<dyn SpendLogFailureSink>,
) -> Arc<SpendFlushParts> {
    let caches = memory_caches();
    Arc::new(SpendFlushParts {
        store: Arc::clone(store),
        user_api_keys: caches.user_api_keys,
        spend_counters: caches.spend_counters,
        daily: Arc::new(DailyCommitParts {
            writer: Arc::new(PostgresDailyChunks {
                store: PostgresStore::clone(store),
            }),
            retries: 0,
            clock: Arc::new(SystemWriteClock),
            jitter: Arc::new(SystemJitter::try_new().unwrap()),
            pause: Arc::new(TokioPause),
            failures,
        }),
        canceller: Arc::new(TlsCanceller { tls: NoTls }),
        window_store: WindowSpendStore::from_store(PostgresStore::clone(store)),
        window_logs: SqlWindowSpendLogs {
            store: PostgresStore::clone(store),
        },
    })
}

#[derive(Default)]
pub(crate) struct RecordingFailures {
    events: Mutex<Vec<SpendLogFailureEvent>>,
}

impl RecordingFailures {
    pub(crate) fn events(&self) -> Vec<SpendLogFailureEvent> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl SpendLogFailureSink for RecordingFailures {
    fn emit(&self, event: SpendLogFailureEvent) {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event);
    }
}

// One daily user row, keyed the way the daily queue keys it.
pub(crate) fn daily_user_row() -> DailySpendUpdate {
    let row = SpendRow::from([
        (
            "date".to_owned(),
            SpendColumnValue::Text("2026-01-02".to_owned()),
        ),
        (
            "user_id".to_owned(),
            SpendColumnValue::Text("u1".to_owned()),
        ),
        (
            "api_key".to_owned(),
            SpendColumnValue::Text("k1".to_owned()),
        ),
        (
            "model".to_owned(),
            SpendColumnValue::Text("model-1".to_owned()),
        ),
        (
            "custom_llm_provider".to_owned(),
            SpendColumnValue::Text("openai".to_owned()),
        ),
        ("spend".to_owned(), SpendColumnValue::Decimal(Decimal::ONE)),
    ]);
    DailySpendUpdate::from([("u1_k1_2026-01-02_model-1_openai".to_owned(), row)])
}

struct QuietHooks;

impl ServiceHooks for QuietHooks {
    fn success(&self, _event: &ServiceEvent) {}

    fn failure(&self, _event: &ServiceEvent, _error: &(dyn StdError + Send + Sync)) {}
}

struct ClosedBreaker;

impl BreakerGate for ClosedBreaker {
    fn enter(&self, _name: &'static str) -> Result<BreakerAdmission, BreakerOpen> {
        Ok(BreakerAdmission::from(0_u64))
    }

    fn exit(&self, _admission: BreakerAdmission) {}

    fn record_failure(&self, _error: &(dyn StdError + Send + Sync)) {}

    fn swallowed(&self, _admission: &BreakerAdmission, _error: &(dyn StdError + Send + Sync)) {}
}

// A cache over the case's own Redis, through the production settings path.
pub(crate) async fn redis_cache(fixture: &RedisFixture) -> Arc<RedisCache> {
    let url = serde_json::to_string(fixture.as_ref()).unwrap();
    let overrides: RedisOverrides = serde_json::from_str(&format!(r#"{{"url":{url}}}"#)).unwrap();
    let options = RedisCacheOptions {
        family: RedisCacheFamily::Standalone,
        overrides,
        namespace: None,
        redis_flush_size: None,
        default_ttl: 60_i64,
        default_major_version: 7_u32,
        store: Arc::new(RedisClientStore::new()),
        factory: Arc::new(LiveClientFactory::new(None)),
        gate: Arc::new(ClosedBreaker),
        hooks: Arc::new(QuietHooks),
    };
    let environment = BTreeMap::<String, String>::new();
    Arc::new(connect(options, &environment).await.unwrap())
}
