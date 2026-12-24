use std::str::FromStr as _;
use std::sync::Arc;

use betterlite_auth::auth_cache::{AuthCache, WriteOptions, gateway_cache};
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::clock::InvalidationClock;
use betterlite_auth::auth_invalidation::ports::{AuthInvalidationCache, SpendCounterCache};
use betterlite_auth::auth_invalidation::registry::MembershipInflight;
use betterlite_auth::auth_invalidation::transport::PubSubTransport;
use betterlite_auth::auth_pubsub::endpoint::RedisAuthPubSub;
use betterlite_auth::auth_pubsub::publish::PublishTasks;
use betterlite_auth::auth_user_lookup::ports::{BudgetResetCalculator, PortError};
use betterlite_auth::membership_load::load::MembershipLoad;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::disk::Clock;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_config::sections::auth_cache::Settings as AuthCacheSettings;
use betterlite_db::budget_permission_rows::Timestamp;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::decisions::Json;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_server_management::team_member_budgets::ports::BudgetIdGenerator;
use chrono::{DateTime, NaiveDate, Utc};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::yield_now;
use tokio_postgres::NoTls;

use crate::deployment_sync::ports::DatabaseHandle;

pub(super) const FIXED_EPOCH_SECONDS: f64 = 1_893_456_000.0_f64;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

fn test_url() -> Option<SecretString> {
    Environment::parse_from(["startup-stores"])
        .url
        .map(SecretString::from)
}

pub(super) struct Case {
    fixture: PostgresFixture,
    pub(super) store: Arc<PostgresStore>,
}

impl Case {
    pub(super) async fn new() -> Self {
        let fixture = PostgresFixture::provision_with_statements(
            test_url().as_ref(),
            catalog_statements(&PACKAGED_CATALOGS).unwrap(),
        )
        .resolve()
        .await
        .unwrap();
        let config = fixture.options.url.expose_secret().parse().unwrap();
        let manager = Manager::new(config, NoTls);
        let pool = Pool::builder(manager).max_size(2).build().unwrap();
        Self {
            fixture,
            store: Arc::new(PostgresStore { pool: Some(pool) }),
        }
    }

    pub(super) fn handle(&self) -> DatabaseHandle {
        DatabaseHandle {
            store: Arc::clone(&self.store),
            reader: Arc::clone(&self.store),
            availability: Arc::new(Availability::default()),
            reconnect: None,
        }
    }

    pub(super) fn separate_store(&self, max_size: usize) -> Arc<PostgresStore> {
        let config = self.fixture.options.url.expose_secret().parse().unwrap();
        let manager = Manager::new(config, NoTls);
        let pool = Pool::builder(manager).max_size(max_size).build().unwrap();
        Arc::new(PostgresStore { pool: Some(pool) })
    }

    pub(super) async fn execute(&self, sql: &str) {
        self.store
            .session()
            .await
            .unwrap()
            .batch_execute(sql)
            .await
            .unwrap();
    }

    pub(super) async fn close(self) {
        if let Some(pool) = &self.store.pool {
            pool.close();
        }
        yield_now().await;
        self.fixture.close_async().await.unwrap();
    }
}

pub(super) async fn query_text(store: &PostgresStore, sql: &str) -> Option<String> {
    let client = store.session().await.unwrap();
    let row = client.query_opt(sql, &[]).await.unwrap()?;
    row.get::<_, Option<String>>(0)
}

pub(super) async fn query_decimal(store: &PostgresStore, sql: &str) -> Option<Decimal> {
    let text = query_text(store, sql).await?;
    Some(Decimal::from_str(&text).unwrap())
}

pub(super) async fn query_i64(store: &PostgresStore, sql: &str) -> i64 {
    let client = store.session().await.unwrap();
    client.query_one(sql, &[]).await.unwrap().get::<_, i64>(0)
}

pub(super) async fn query_bool(store: &PostgresStore, sql: &str) -> bool {
    let client = store.session().await.unwrap();
    client.query_one(sql, &[]).await.unwrap().get::<_, bool>(0)
}

pub(super) fn fixed_now() -> DateTime<Utc> {
    NaiveDate::from_ymd_opt(2030, 1, 1)
        .unwrap()
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc()
}

pub(super) fn fixed_reset() -> Timestamp {
    Timestamp::Naive(
        NaiveDate::from_ymd_opt(2030, 1, 2)
            .unwrap()
            .and_hms_opt(3, 4, 5)
            .unwrap(),
    )
}

pub(super) fn admin_token() -> SecretString {
    SecretString::from("admin-hash".to_owned())
}

pub(super) struct FixedClock(pub(super) DateTime<Utc>);

impl InvalidationClock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        self.0
    }
}

pub(super) struct FixedIds {
    pub(super) hex: &'static str,
}

impl BudgetIdGenerator for FixedIds {
    fn hex(&self) -> String {
        self.hex.to_owned()
    }
}

pub(super) struct FixedReset {
    pub(super) reset: Timestamp,
}

impl BudgetResetCalculator for FixedReset {
    fn reset_time(&self, budget_duration: &str) -> Result<Timestamp, PortError> {
        if budget_duration == "30d" {
            return Ok(self.reset);
        }
        Err(PortError::new("invalid budget duration"))
    }
}

pub(super) struct Caches {
    pub(super) cache: Arc<AuthCache<DualCache<LocalMemoryOps>>>,
    pub(super) invalidation: Arc<AuthInvalidation>,
    pub(super) inflight: Arc<MembershipInflight<MembershipLoad>>,
}

fn dual_settings(settings: &AuthCacheSettings) -> DualCacheSettings {
    DualCacheSettings {
        default_in_memory_ttl: Some(settings.gateway_memory_ttl),
        default_redis_ttl: None,
        batch_cache_expiry: None,
        max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
        redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
    }
}

pub(super) fn memory_caches() -> Caches {
    let settings = AuthCacheSettings::default();
    let clock: Clock = Arc::new(|| FIXED_EPOCH_SECONDS);
    let ordinary = Arc::new(LocalMemoryOps::new(1024_i64, Arc::clone(&clock)).unwrap());
    let key_objects = Arc::new(LocalMemoryOps::new(1024_i64, Arc::clone(&clock)).unwrap());
    let spend_memory = LocalMemoryOps::new(1024_i64, Arc::clone(&clock)).unwrap();
    let cache = Arc::new(gateway_cache(
        ordinary,
        key_objects,
        None,
        dual_settings(&settings),
        settings.management_object_ttl,
    ));
    let concrete = Arc::clone(&cache);
    let auth: Arc<dyn AuthInvalidationCache> = concrete;
    let spend: Arc<dyn SpendCounterCache> = Arc::new(DualCache::new(
        Arc::new(spend_memory),
        None,
        dual_settings(&settings),
    ));
    let invalidation = Arc::new(AuthInvalidation {
        auth,
        usage: None,
        spend,
        transport: Arc::new(PubSubTransport::<RedisAuthPubSub> {
            tasks: PublishTasks::default(),
            endpoint: None,
        }),
        clock: Arc::new(FixedClock(fixed_now())),
        access_group_ttl: settings.management_object_ttl,
    });
    Caches {
        cache,
        invalidation,
        inflight: Arc::new(MembershipInflight::default()),
    }
}

pub(super) async fn seed_stale(caches: &Caches, key: &str) {
    let stale = Json::Text("stale".to_owned());
    caches
        .cache
        .async_set(Some(key), &stale, WriteOptions::default())
        .await
        .unwrap();
}

pub(super) async fn cache_contains(caches: &Caches, key: &str) -> bool {
    caches.cache.async_get(key, true).await.is_some()
}
