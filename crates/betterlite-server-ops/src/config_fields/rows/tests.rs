#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{
    CacheOptions, DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE,
};
use betterlite_config::sections::settings::{JsonValue, Section};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_models::decisions::Json;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces};
use betterlite_server_mcp::proxy_config_state::database::postgres::{
    READ_CONFIG_SQL, decode_section_values,
};
use betterlite_server_mcp::proxy_config_state::database::{
    ConfigStateDatabase as _, DatabaseConfigState, SectionWrite,
};
use clap::Parser as _;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

use super::{OwnedConfigDatabase, RedisParamChangePublisher, TableConfigFieldRows};
use crate::config_fields::ports::{ConfigFieldRowError, ConfigFieldRows as _};
use crate::config_param_cache::store::ConfigParamCacheInvalidator;
use crate::config_param_cache::{CONFIG_CACHE_PREFIX, ConfigParamCache};

const CONFIG_SCHEMA: &str = r#"
CREATE TABLE "LiteLLM_Config" (
    "param_name" TEXT NOT NULL,
    "param_value" JSONB,
    CONSTRAINT "LiteLLM_Config_pkey" PRIMARY KEY ("param_name")
);
"#;

const SEED_TEXT_SQL: &str = "INSERT INTO \"LiteLLM_Config\" (\"param_name\", \"param_value\") \
     VALUES ($1, to_jsonb($2::text)) \
     ON CONFLICT (\"param_name\") DO UPDATE SET \"param_value\" = EXCLUDED.\"param_value\"";

#[derive(clap::Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Database {
    fixture: PostgresFixture,
    pool: Pool,
    store: Arc<PostgresStore>,
    cipher: Arc<DbCipher>,
}

impl Database {
    async fn start() -> Self {
        let configured = Environment::parse_from(["config-fields-rows-tests"])
            .url
            .map(SecretString::from);
        let fixture = PostgresFixture::provision_with_statements(
            configured.as_ref(),
            vec![CONFIG_SCHEMA.to_owned()],
        )
        .resolve()
        .await
        .expect("a Postgres database fixture");
        let config = fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("the fixture URL parses");
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(4)
            .build()
            .expect("the fixture pool builds");
        let store = Arc::new(PostgresStore {
            pool: Some(pool.clone()),
        });
        let cipher = Arc::new(DbCipher {
            settings: CipherSettings {
                signing_key: Some(SecretString::from("sk-config-fields-test".to_owned())),
                algorithm: Algorithm::XSalsa20Poly1305,
            },
            nonces: OsNonces,
            diagnostics: TracingDiagnostics,
        });
        Self {
            fixture,
            pool,
            store,
            cipher,
        }
    }

    async fn seed_text(&self, name: &str, text: &str) {
        let client = self.pool.get().await.expect("a fixture connection");
        client
            .execute(SEED_TEXT_SQL, &[&name, &text])
            .await
            .expect("the seed row commits");
    }

    async fn stored_named(&self, name: &str) -> Option<BTreeMap<String, JsonValue>> {
        let client = self.pool.get().await.expect("a fixture connection");
        let row = client
            .query_opt(READ_CONFIG_SQL, &[&name])
            .await
            .expect("the stored row reads");
        row.map(|stored_row| {
            let text: Option<String> = stored_row.get(0);
            decode_section_values(Section::GeneralSettings, &text.expect("the row holds text"))
                .expect("the stored row decodes")
        })
    }

    async fn stored(&self, section: Section) -> Option<BTreeMap<String, JsonValue>> {
        self.stored_named(section.name()).await
    }

    async fn close(self) {
        self.pool.close();
        self.fixture
            .close_async()
            .await
            .expect("the fixture closes");
    }
}

fn object(text: &str) -> BTreeMap<String, JsonValue> {
    serde_json::from_str(text).expect("a JSON object")
}

fn value(text: &str) -> JsonValue {
    serde_json::from_str(text).expect("a JSON value")
}

fn cache() -> Arc<DualCache<LocalMemoryOps>> {
    let memory =
        LocalMemoryOps::new(1024_i64, Arc::new(|| 1_000.0_f64)).expect("the memory tier builds");
    Arc::new(DualCache::new(
        Arc::new(memory),
        None,
        DualCacheSettings {
            default_in_memory_ttl: None,
            default_redis_ttl: None,
            batch_cache_expiry: None,
            max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
            redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
        },
    ))
}

#[tokio::test]
async fn rows_table_field_rows_answers_a_stored_row_and_none_for_a_missing_one() {
    let database = Database::start().await;
    let stored = r#"{"flag":true,"count":3,"name":"sk","items":[1,"x"],"nested":{"inner":false},"nothing":null}"#;
    database.seed_text("general_settings", stored).await;
    let rows = TableConfigFieldRows {
        stores: RoutedStores::writer_only(Arc::clone(&database.store)),
    };
    assert_eq!(
        rows.config_param("general_settings")
            .await
            .expect("the stored row reads"),
        Some(value(stored))
    );
    assert_eq!(
        rows.config_param("missing")
            .await
            .expect("the missing row reads"),
        None
    );
    database.close().await;
}

#[tokio::test]
async fn rows_table_field_rows_reports_a_missing_database_as_unavailable() {
    let rows = TableConfigFieldRows {
        stores: RoutedStores::writer_only(Arc::new(PostgresStore { pool: None })),
    };
    let error = rows
        .config_param("general_settings")
        .await
        .expect_err("no database is connected");
    assert!(matches!(error, ConfigFieldRowError::Unavailable));
}

fn owned_database(
    database: &Database,
    cache: &Arc<DualCache<LocalMemoryOps>>,
) -> OwnedConfigDatabase {
    OwnedConfigDatabase {
        store: Arc::clone(&database.store),
        cipher: Arc::clone(&database.cipher),
        config_cache: Arc::clone(cache),
        config_ttl_seconds: 600.0_f64,
        publisher: RedisParamChangePublisher { cache: None },
    }
}

async fn set_stale(cache: &Arc<DualCache<LocalMemoryOps>>, key: &str) {
    cache
        .async_set_cache(
            key,
            &Json::Text("stale".to_owned()),
            CacheOptions {
                ttl: Some(600.0_f64),
                local_only: false,
                refresh_ttl: false,
            },
        )
        .await;
    assert!(cache.async_get_cache(key, false).await.is_some());
}

async fn assert_evicted(cache: &Arc<DualCache<LocalMemoryOps>>, key: &str) {
    assert!(cache.async_get_cache(key, false).await.is_none());
}

async fn write_through_borrowed(
    database: &Database,
    cache: &Arc<DualCache<LocalMemoryOps>>,
    key: &str,
    write: &SectionWrite,
) -> (
    Option<BTreeMap<String, JsonValue>>,
    Option<BTreeMap<String, JsonValue>>,
) {
    database
        .seed_text("general_settings", r#"{"kept":1}"#)
        .await;
    set_stale(cache, key).await;
    let publisher = RedisParamChangePublisher { cache: None };
    let cache_view = ConfigParamCache {
        cache: cache.as_ref(),
        ttl_seconds: 600.0_f64,
    };
    let invalidator = ConfigParamCacheInvalidator {
        cache: &cache_view,
        publisher: &publisher,
    };
    let borrowed = DatabaseConfigState {
        store: database.store.as_ref(),
        cipher: database.cipher.as_ref(),
        invalidator: &invalidator,
    };
    let written = borrowed
        .merge_section(write)
        .await
        .expect("the borrowed section merges");
    (written, database.stored(Section::GeneralSettings).await)
}

#[tokio::test]
async fn rows_owned_database_writes_a_sealed_section_and_evicts_the_cached_param() {
    let database = Database::start().await;
    database
        .seed_text("general_settings", r#"{"kept":1}"#)
        .await;
    let cache = cache();
    let owned = owned_database(&database, &cache);
    let key = format!("{CONFIG_CACHE_PREFIX}general_settings");
    set_stale(&cache, &key).await;
    let write = SectionWrite {
        section: Section::GeneralSettings,
        changed: object(r#"{"added":2}"#),
        removed: BTreeSet::new(),
    };
    let merged = object(r#"{"added":2,"kept":1}"#);
    let owned_written = owned
        .merge_section(&write)
        .await
        .expect("the owned section merges");
    assert_eq!(owned_written, Some(merged.clone()));
    assert_eq!(
        database.stored(Section::GeneralSettings).await,
        Some(merged)
    );
    assert_evicted(&cache, &key).await;

    let (borrowed_written, borrowed_stored) =
        write_through_borrowed(&database, &cache, &key, &write).await;
    assert_eq!(borrowed_written, owned_written);
    assert_eq!(borrowed_stored, Some(object(r#"{"added":2,"kept":1}"#)));
    assert_evicted(&cache, &key).await;
    database.close().await;
}

fn sealed_environment(owned: &OwnedConfigDatabase) -> BTreeMap<String, JsonValue> {
    let plaintext = object(r#"{"OPENAI_API_KEY":"sk-plain"}"#);
    let sealed = owned
        .seal_environment(&plaintext)
        .expect("the environment values seal");
    assert_eq!(sealed.len(), 1_usize);
    let sealed_key = sealed
        .get("OPENAI_API_KEY")
        .expect("the sealed environment keeps its key");
    let plain_key = plaintext
        .get("OPENAI_API_KEY")
        .expect("the plaintext environment holds its key");
    assert_ne!(sealed_key, plain_key);
    sealed
}

async fn merge_environment_row(
    database: &Database,
    cache: &Arc<DualCache<LocalMemoryOps>>,
    owned: &OwnedConfigDatabase,
    sealed: &BTreeMap<String, JsonValue>,
) {
    let key = format!("{CONFIG_CACHE_PREFIX}environment_variables");
    set_stale(cache, &key).await;
    owned
        .merge_environment_variables(sealed, &BTreeSet::new())
        .await
        .expect("the environment row merges");
    assert_eq!(
        database.stored(Section::EnvironmentVariables).await,
        Some(sealed.clone())
    );
    assert_evicted(cache, &key).await;
}

async fn insert_custom_config_row(
    database: &Database,
    cache: &Arc<DualCache<LocalMemoryOps>>,
    owned: &OwnedConfigDatabase,
) {
    let key = format!("{CONFIG_CACHE_PREFIX}custom_row");
    set_stale(cache, &key).await;
    owned
        .insert_config(&[("custom_row".to_owned(), value(r#"{"x":1}"#))])
        .await
        .expect("the config row inserts");
    assert_eq!(
        database.stored_named("custom_row").await,
        Some(object(r#"{"x":1}"#))
    );
    assert_evicted(cache, &key).await;
}

#[tokio::test]
async fn rows_owned_database_delegates_environment_and_config_row_writes() {
    let database = Database::start().await;
    let cache = cache();
    let owned = owned_database(&database, &cache);
    let sealed = sealed_environment(&owned);
    merge_environment_row(&database, &cache, &owned, &sealed).await;
    insert_custom_config_row(&database, &cache, &owned).await;
    database.close().await;
}
