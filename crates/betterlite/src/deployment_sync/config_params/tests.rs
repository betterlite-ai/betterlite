#![cfg(test)]
#![allow(
    clippy::too_many_lines,
    reason = "the database accessor scenario drives every store read through the real table path and asserts each error shape"
)]

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::{Future, ready};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings};
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::migration_ledger::lock::JitterSource as _;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::table_ops::rows::ConfigParamRow;
use betterlite_db::table_ops::{ConfigParamInvalidator, TableOpsError};
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_server_ops::config_param_cache::ConfigParamCacheError;
use betterlite_server_ops::config_param_cache::store::ConfigParamStore;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

use super::{CachedConfigParams, DatabaseConfigParamStore, NoopInvalidation, ZeroJitter};
use crate::deployment_sync::ports::{ConfigParamError, ConfigParams as _, DatabaseHandle};

#[derive(Default)]
struct FakeState {
    rows: Mutex<BTreeMap<String, ConfigParamRow>>,
    param_reads: AtomicUsize,
    batch_reads: AtomicUsize,
    batch_fails: AtomicBool,
    param_fails: AtomicBool,
    last_batch: Mutex<Vec<String>>,
}

#[derive(Clone, Default)]
struct FakeStore {
    state: Arc<FakeState>,
}

impl FakeStore {
    fn add(&self, name: &str, value: JsonData) {
        self.state
            .rows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                name.to_owned(),
                ConfigParamRow {
                    param_name: name.to_owned(),
                    param_value: value,
                },
            );
    }

    fn replace(&self, name: &str, value: JsonData) {
        self.add(name, value);
    }

    fn param_reads(&self) -> usize {
        self.state.param_reads.load(Ordering::SeqCst)
    }

    fn batch_reads(&self) -> usize {
        self.state.batch_reads.load(Ordering::SeqCst)
    }

    fn fail_batches(&self) {
        self.state.batch_fails.store(true, Ordering::SeqCst);
    }

    fn fail_params(&self) {
        self.state.param_fails.store(true, Ordering::SeqCst);
    }

    fn heal_params(&self) {
        self.state.param_fails.store(false, Ordering::SeqCst);
    }
}

impl ConfigParamStore for FakeStore {
    type ClientError = Infallible;

    fn find_param(
        &self,
        param_name: &str,
    ) -> impl Future<Output = Result<Option<ConfigParamRow>, TableOpsError<Infallible>>> + Send
    {
        self.state.param_reads.fetch_add(1, Ordering::SeqCst);
        if self.state.param_fails.load(Ordering::SeqCst) {
            return ready(Err(TableOpsError::NoDbConnected));
        }
        let found = self
            .state
            .rows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(param_name)
            .cloned();
        ready(Ok(found))
    }

    fn find_params(
        &self,
        param_names: &[String],
    ) -> impl Future<Output = Result<Vec<ConfigParamRow>, TableOpsError<Infallible>>> + Send {
        self.state.batch_reads.fetch_add(1, Ordering::SeqCst);
        *self
            .state
            .last_batch
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = param_names.to_vec();
        if self.state.batch_fails.load(Ordering::SeqCst) {
            return ready(Err(TableOpsError::NoDbConnected));
        }
        let rows = self
            .state
            .rows
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let found = param_names
            .iter()
            .filter_map(|name| rows.get(name).cloned())
            .collect();
        ready(Ok(found))
    }

    fn user_row(
        &self,
        _user_id: &str,
    ) -> impl Future<Output = Result<Option<LiteLLMUserTable>, TableOpsError<Infallible>>> + Send
    {
        ready(Ok(None))
    }
}

struct Harness {
    now: Arc<AtomicU32>,
    cache: Arc<DualCache<LocalMemoryOps>>,
}

impl Harness {
    fn new() -> Self {
        let now = Arc::new(AtomicU32::new(1_000));
        let clock_state = Arc::clone(&now);
        let clock: Arc<dyn Fn() -> f64 + Send + Sync> =
            Arc::new(move || f64::from(clock_state.load(Ordering::SeqCst)));
        let memory = Arc::new(LocalMemoryOps::new(1024, clock).unwrap());
        let cache = Arc::new(DualCache::new(
            memory,
            None,
            DualCacheSettings {
                default_in_memory_ttl: None,
                default_redis_ttl: None,
                batch_cache_expiry: None,
                max_redis_batch_cache_size: 1000,
                redis_delete_chunk_size: 1000,
            },
        ));
        Self { now, cache }
    }

    fn params(&self, store: &FakeStore) -> CachedConfigParams<FakeStore> {
        CachedConfigParams::new(Arc::clone(&self.cache), 60.0, store.clone())
    }

    fn advance(&self, seconds: u32) {
        self.now.fetch_add(seconds, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn read_answers_stored_row_once_and_then_from_cache() {
    let harness = Harness::new();
    let store = FakeStore::default();
    store.add(
        "general_settings",
        JsonData::Object(BTreeMap::from([(
            "master_key".to_owned(),
            JsonData::String("sk-test".to_owned()),
        )])),
    );
    let params = harness.params(&store);

    let first = params.read("general_settings").await.unwrap().unwrap();
    assert_eq!(first["master_key"], JsonValue::String("sk-test".to_owned()));
    assert_eq!(store.param_reads(), 1);

    let second = params.read("general_settings").await.unwrap().unwrap();
    assert_eq!(second, first);
    assert_eq!(store.param_reads(), 1);

    let through_store = params
        .get_config_param("general_settings")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(through_store, first);
    assert_eq!(store.param_reads(), 1);

    let missing = params.read("absent_setting").await.unwrap();
    assert!(missing.is_none());
    let store_reads = store.param_reads();
    let cached_missing = params.get_config_param("absent_setting").await.unwrap();
    assert!(cached_missing.is_none());
    assert_eq!(store.param_reads(), store_reads);
}

#[tokio::test]
async fn prefetch_warms_stored_and_missing_names() {
    let harness = Harness::new();
    let store = FakeStore::default();
    store.add("stored_name", JsonData::String("value".to_owned()));
    let params = harness.params(&store);

    params.prefetch(&["stored_name", "missing_name"]).await;
    assert_eq!(store.batch_reads(), 1);
    let batch = store
        .state
        .last_batch
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    assert_eq!(batch, ["stored_name", "missing_name"]);

    let stored = params.read("stored_name").await.unwrap().unwrap();
    assert_eq!(stored, JsonValue::String("value".to_owned()));
    assert!(params.read("missing_name").await.unwrap().is_none());
    assert_eq!(store.param_reads(), 0);
}

#[tokio::test]
async fn prefetch_failure_falls_back_to_the_per_name_read() {
    let harness = Harness::new();
    let store = FakeStore::default();
    store.add("stored_name", JsonData::Bool(true));
    store.fail_batches();
    let params = harness.params(&store);

    params.prefetch(&["stored_name"]).await;
    assert_eq!(store.batch_reads(), 1);
    let stored = params.read("stored_name").await.unwrap().unwrap();
    assert_eq!(stored, JsonValue::Bool(true));
    assert_eq!(store.param_reads(), 1);
}

#[tokio::test]
async fn empty_prefetch_skips_the_batch_query() {
    let harness = Harness::new();
    let store = FakeStore::default();
    let params = harness.params(&store);
    params.prefetch(&[]).await;
    assert_eq!(store.batch_reads(), 0);
}

#[tokio::test]
async fn read_error_carries_the_name_and_database_cause() {
    let harness = Harness::new();
    let store = FakeStore::default();
    store.fail_params();
    let params = harness.params(&store);

    let error: ConfigParamError = match params.read("beta_headers").await {
        Ok(_) => panic!("the read must fail"),
        Err(error) => error,
    };
    assert_eq!(error.name, "beta_headers");
    assert_eq!(
        error.to_string(),
        "the beta_headers config param could not be read: the config param read failed"
    );
    let cause = error
        .source
        .downcast_ref::<ConfigParamCacheError<Infallible>>()
        .unwrap();
    assert!(cause.database_source().is_some());
    let failure = params.get_config_param("beta_headers").await.unwrap_err();
    assert!(
        failure
            .source
            .downcast_ref::<ConfigParamCacheError<Infallible>>()
            .is_some()
    );

    store.heal_params();
    store.add("beta_headers", JsonData::String("healed".to_owned()));
    let healed = params.read("beta_headers").await.unwrap().unwrap();
    assert_eq!(healed, JsonValue::String("healed".to_owned()));
}

#[tokio::test]
async fn eviction_through_the_shared_cache_forces_a_fresh_read() {
    let harness = Harness::new();
    let store = FakeStore::default();
    store.add("cached_name", JsonData::String("before".to_owned()));
    let params = harness.params(&store);

    let before = params.read("cached_name").await.unwrap().unwrap();
    assert_eq!(before, JsonValue::String("before".to_owned()));
    assert_eq!(store.param_reads(), 1);
    assert!(Arc::ptr_eq(&params.cache, &harness.cache));

    store.replace("cached_name", JsonData::String("after".to_owned()));
    params.view().evict("cached_name").await.unwrap();
    let after = params.read("cached_name").await.unwrap().unwrap();
    assert_eq!(after, JsonValue::String("after".to_owned()));
    assert_eq!(store.param_reads(), 2);
}

#[tokio::test]
async fn configured_ttl_expires_the_cached_entry() {
    let harness = Harness::new();
    let store = FakeStore::default();
    store.add(
        "ttl_name",
        JsonData::Number(serde_json::Number::from(1_i32)),
    );
    let params = harness.params(&store);

    let first = params.read("ttl_name").await.unwrap().unwrap();
    assert_eq!(first, JsonValue::Number(serde_json::Number::from(1_i32)));
    harness.advance(30);
    store.replace(
        "ttl_name",
        JsonData::Number(serde_json::Number::from(2_i32)),
    );
    let still_cached = params.read("ttl_name").await.unwrap().unwrap();
    assert_eq!(
        still_cached,
        JsonValue::Number(serde_json::Number::from(1_i32))
    );
    assert_eq!(store.param_reads(), 1);

    harness.advance(40);
    let refreshed = params.read("ttl_name").await.unwrap().unwrap();
    assert_eq!(
        refreshed,
        JsonValue::Number(serde_json::Number::from(2_i32))
    );
    assert_eq!(store.param_reads(), 2);
}

#[tokio::test]
async fn stored_json_converts_every_variant() {
    let harness = Harness::new();
    let store = FakeStore::default();
    let decimal = serde_json::Number::from_f64(1.5).unwrap();
    let value = JsonData::Object(BTreeMap::from([
        (
            "array".to_owned(),
            JsonData::Array(vec![JsonData::Null, JsonData::Bool(false)]),
        ),
        ("bool".to_owned(), JsonData::Bool(true)),
        ("decimal".to_owned(), JsonData::Number(decimal)),
        (
            "integer".to_owned(),
            JsonData::Number(serde_json::Number::from(7_i32)),
        ),
        (
            "object".to_owned(),
            JsonData::Object(BTreeMap::from([(
                "inner".to_owned(),
                JsonData::String("text".to_owned()),
            )])),
        ),
        ("text".to_owned(), JsonData::String("hello".to_owned())),
    ]));
    store.add("shapes", value);
    let params = harness.params(&store);

    let converted = params.read("shapes").await.unwrap().unwrap();
    let expected: JsonValue = serde_json::from_str(
        r#"{"array":[null,false],"bool":true,"decimal":1.5,"integer":7,"object":{"inner":"text"},"text":"hello"}"#,
    )
    .unwrap();
    assert_eq!(converted, expected);
    let cached = params.get_config_param("shapes").await.unwrap();
    assert_eq!(cached, Some(expected));
    assert_eq!(store.param_reads(), 1);

    store.add("null_value", JsonData::Null);
    let null_result = params.read("null_value").await.unwrap();
    assert_eq!(null_result, Some(JsonValue::Null));
}

#[test]
fn zero_jitter_never_delays() {
    assert_eq!(ZeroJitter.uniform_nanos(10), 0);
}

#[tokio::test]
async fn database_store_reports_the_missing_config_accessor() {
    let harness = Harness::new();
    let handle = DatabaseHandle {
        store: Arc::new(PostgresStore { pool: None }),
        reader: Arc::new(PostgresStore { pool: None }),
        availability: Arc::new(Availability::default()),
        reconnect: None,
    };
    let direct = DatabaseConfigParamStore::new(handle.clone());
    assert!(matches!(
        direct.find_param("general_settings").await,
        Err(TableOpsError::MissingAttribute { .. })
    ));
    assert!(matches!(
        direct.find_params(&["general_settings".to_owned()]).await,
        Err(TableOpsError::MissingAttribute { .. })
    ));
    assert!(matches!(
        direct.user_row("user-one").await,
        Err(TableOpsError::MissingAttribute { .. })
    ));
    let params = CachedConfigParams::new(
        Arc::clone(&harness.cache),
        60.0,
        DatabaseConfigParamStore::new(handle),
    );
    let Err(error) = params.read("general_settings").await else {
        panic!("the read must fail without a database pool");
    };
    assert_eq!(error.name, "general_settings");
    let cause = error
        .source
        .downcast_ref::<ConfigParamCacheError<Infallible>>()
        .unwrap();
    match cause {
        ConfigParamCacheError::Table { source } => {
            assert!(
                matches!(source, TableOpsError::MissingAttribute { name } if name == "litellm_config")
            );
        }
        ConfigParamCacheError::Database { .. }
        | ConfigParamCacheError::Cache { .. }
        | ConfigParamCacheError::Decode { .. } => panic!("expected a table error"),
    }
    let invalidator = NoopInvalidation;
    ConfigParamInvalidator::invalidate_param(&invalidator, "general_settings").await;
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

fn side(name: &str) -> JsonData {
    JsonData::Object(BTreeMap::from([(
        "side".to_owned(),
        JsonData::String(name.to_owned()),
    )]))
}

// one database per side, each holding its own general_settings row, so a read names the side that answered it
async fn side_database(name: &str) -> (PostgresFixture, Arc<PostgresStore>) {
    let configured = Environment::parse_from(["config-params-replica"])
        .url
        .map(SecretString::from);
    let fixture = PostgresFixture::provision_with_statements(
        configured.as_ref(),
        catalog_statements(&PACKAGED_CATALOGS).unwrap(),
    )
    .resolve()
    .await
    .unwrap();
    let config = fixture.options.url.expose_secret().parse().unwrap();
    let pool = Pool::builder(Manager::new(config, NoTls))
        .max_size(2)
        .build()
        .unwrap();
    let value = serde_json::to_string(&side(name)).unwrap();
    pool.get()
        .await
        .unwrap()
        .execute(
            "INSERT INTO \"LiteLLM_Config\" (\"param_name\", \"param_value\") VALUES ('general_settings', $1::text::jsonb)",
            &[&value],
        )
        .await
        .unwrap();
    (fixture, Arc::new(PostgresStore { pool: Some(pool) }))
}

async fn close_side(fixture: PostgresFixture, store: &PostgresStore) {
    if let Some(pool) = &store.pool {
        pool.close();
    }
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn config_params_read_the_replica() {
    let (writer_fixture, writer) = side_database("writer").await;
    let (reader_fixture, reader) = side_database("reader").await;
    let handle = DatabaseHandle {
        store: Arc::clone(&writer),
        reader: Arc::clone(&reader),
        availability: Arc::new(Availability::default()),
        reconnect: None,
    };
    let store = DatabaseConfigParamStore::new(handle.clone());
    let routed = store.find_param("general_settings").await.unwrap();
    assert_eq!(routed.unwrap().param_value, side("reader"));
    let batch = store
        .find_params(&["general_settings".to_owned()])
        .await
        .unwrap();
    let values: Vec<JsonData> = batch.into_iter().map(|row| row.param_value).collect();
    assert_eq!(values, [side("reader")]);
    handle
        .availability
        .reader_unavailable
        .store(true, Ordering::SeqCst);
    let degraded = store.find_param("general_settings").await.unwrap();
    assert_eq!(degraded.unwrap().param_value, side("writer"));
    close_side(writer_fixture, &writer).await;
    close_side(reader_fixture, &reader).await;
}
