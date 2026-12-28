#![cfg(test)]

use crate::db_object_sync::settings_reloads::secret_manager::SelectingSecretManager;
use crate::db_object_sync::settings_reloads::semantic_filter::SemanticFilterSlotReload;
use crate::db_object_sync::settings_reloads::websearch::WebsearchCallbacks;
use betterlite_config::collector::TracebackPolicy;
use betterlite_config::sections::Section as _;
use betterlite_config::sections::key_management_settings::Raw as RawKeySettings;
use betterlite_config::tls::VerifySetting;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use std::collections::{BTreeMap, BTreeSet};
use std::future::pending;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::watch;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::sso_mappings::repository::SSO_CONFIG_ROW_ID;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::anthropic_beta_config::matrix::{BetaMatrix, BetaNode};
use betterlite_db::auth_reconnect::clock::SystemClock;
use betterlite_db::auth_reconnect::serving::{ServingEngine, ServingReconnect};
use betterlite_db::auth_reconnect::settings::ReconnectSettings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_refresh::handle::{PoolProvider as _, PoolTransport};
use betterlite_db::database_refresh::native::NativePoolProvider;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::gateway_request_tracking::GatewayRequestClock;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::config::ConfigRepository;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_models::fetch_policy::outcome::Unavailable;
use betterlite_models::reload::ReloadOutcome;
use betterlite_models::source::CatalogProvenance;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_secrets::secret_codec::{Algorithm, CipherSettings, OsNonces, StoredValue};
use betterlite_server::proxy_logging::state::ProxyLogging;
use betterlite_server::proxy_logging::testing::proxy_logging as test_proxy_logging;
use betterlite_server_management::db_row_decrypt::warnings::Warnings;
use betterlite_server_ops::cache_settings_read::stored::CACHE_CONFIG_ROW_ID;
use betterlite_server_ops::cache_settings_update::manager::{
    CacheParams, CacheReinit, CacheReinitError, CacheSettingsManager,
};
use betterlite_server_ops::hooks::mcp_semantic_filter::{
    SemanticFilterError, SemanticFilterRuntime, SemanticToolFilterSettings, SemanticToolIndex,
};
use betterlite_server_ops::periodic_reloads::sources::{
    BetaHeadersSource, BetaMatrixFuture, CostMapFuture, ModelCostMapSource, ReloadSources,
};
use betterlite_server_ops::periodic_reloads::state::PeriodicReloads;
use chrono::{DateTime, TimeZone as _, Utc};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::task::yield_now;
use tokio_postgres::NoTls;
use tokio_postgres::types::ToSql;

use crate::db_config_overlay::runtime_sink::ProxyLoggingFailureSink;
use crate::db_config_overlay::runtime_sink::redaction::AlertRedactor;
use crate::db_object_sync::settings_reloads::{
    DatabaseSettingsReloads, DatabaseSettingsReloadsParts,
};
use crate::deployment_sync::ports::DatabaseHandle;
use betterlite_db::key_user_writes::retry::SystemWriteClock;
use betterlite_db::tool_spend::TokioPause;

pub(crate) const BETA_HEADERS_PARAM: &str = "anthropic_beta_headers_reload_config";
const CIPHER_KEY: &str = "b10287-test-signing-key";

const SEED_SETTING_SQL: &str = r#"INSERT INTO "LiteLLM_Config" ("param_name", "param_value") VALUES ($1, $2::text::jsonb) ON CONFLICT ("param_name") DO UPDATE SET "param_value" = EXCLUDED."param_value""#;
const SEED_OVERRIDE_SQL: &str = r#"INSERT INTO "LiteLLM_ConfigOverrides" ("config_type", "config_value", "updated_at") VALUES ($1, $2::text::jsonb, now()) ON CONFLICT ("config_type") DO UPDATE SET "config_value" = EXCLUDED."config_value", "updated_at" = now()"#;
const SEED_SSO_SQL: &str = r#"INSERT INTO "LiteLLM_SSOConfig" ("id", "sso_settings", "updated_at") VALUES ($1, $2::text::jsonb, now()) ON CONFLICT ("id") DO UPDATE SET "sso_settings" = EXCLUDED."sso_settings", "updated_at" = now()"#;
const SEED_CACHE_SQL: &str = r#"INSERT INTO "LiteLLM_CacheConfig" ("id", "cache_settings", "updated_at") VALUES ($1, $2::text::jsonb, now()) ON CONFLICT ("id") DO UPDATE SET "cache_settings" = EXCLUDED."cache_settings", "updated_at" = now()"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(crate) struct Database {
    fixture: PostgresFixture,
    pub(crate) handle: DatabaseHandle,
}

fn fixture_pool(fixture: &PostgresFixture, capacity: usize) -> Pool {
    let config = fixture
        .options
        .url
        .expose_secret()
        .parse()
        .expect("the URL parses");
    Pool::builder(Manager::new(config, NoTls))
        .max_size(capacity)
        .build()
        .expect("the pool builds")
}

impl Database {
    async fn new() -> Self {
        let url = Environment::parse_from(["settings-reloads-tests"])
            .url
            .map(SecretString::from);
        let statements = catalog_statements(&PACKAGED_CATALOGS).expect("the catalogs are UTF-8");
        let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .expect("the fixture provisions");
        let raw = fixture.options.url.expose_secret();
        let separator = if raw.contains('?') { '&' } else { '?' };
        let native_url = SecretString::from(format!("{raw}{separator}sslmode=disable"));
        let transport = PoolTransport { max_size: Some(4) };
        let pool = Arc::new(
            NativePoolProvider
                .build(&native_url, Some(&transport))
                .expect("the native pool builds"),
        );
        let availability = Arc::new(Availability::default());
        // the retry tests reach the pool the reconnect probes, and the fixture URL lets the attempt run
        let engine = ServingEngine {
            pool: Arc::clone(&pool),
            availability: Arc::clone(&availability),
            reader: None,
        };
        let reconnect = ServingReconnect::new(
            engine,
            ReconnectSettings::default(),
            Arc::new(SystemClock),
            Some(native_url),
        );
        let handle = DatabaseHandle {
            store: Arc::new(pool.store()),
            reader: Arc::new(pool.store()),
            availability,
            reconnect: Some(Arc::new(reconnect)),
        };
        Self { fixture, handle }
    }

    pub(crate) fn single_connection_store(&self) -> Arc<PostgresStore> {
        let pool = fixture_pool(&self.fixture, 1);
        Arc::new(PostgresStore { pool: Some(pool) })
    }

    async fn execute(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) {
        let session = self
            .handle
            .store
            .session()
            .await
            .expect("the session opens");
        session
            .execute(sql, params)
            .await
            .expect("the statement runs");
    }

    pub(crate) async fn seed_setting(&self, param_name: &str, value: &str) {
        let parameters: &[&(dyn ToSql + Sync)] = &[&param_name, &value];
        self.execute(SEED_SETTING_SQL, parameters).await;
    }

    pub(crate) async fn seed_override(&self, kind: &str, config: &str) {
        let parameters: &[&(dyn ToSql + Sync)] = &[&kind, &config];
        self.execute(SEED_OVERRIDE_SQL, parameters).await;
    }

    pub(crate) async fn seed_sso(&self, settings: &str) {
        let parameters: &[&(dyn ToSql + Sync)] = &[&SSO_CONFIG_ROW_ID, &settings];
        self.execute(SEED_SSO_SQL, parameters).await;
    }

    pub(crate) async fn seed_cache(&self, settings: &str) {
        let parameters: &[&(dyn ToSql + Sync)] = &[&CACHE_CONFIG_ROW_ID, &settings];
        self.execute(SEED_CACHE_SQL, parameters).await;
    }

    pub(crate) async fn seed_litellm(&self, settings: &str) {
        self.seed_setting("litellm_settings", settings).await;
    }

    async fn close(self) {
        if let Some(pool) = &self.handle.store.pool {
            pool.close();
        }
        yield_now().await;
        self.fixture
            .close_async()
            .await
            .expect("the fixture closes");
    }
}

pub(crate) struct Harness {
    database: Option<Box<Database>>,
    pub(crate) periodic_reloads: Arc<PeriodicReloads>,
    reload_sources: ReloadSources,
    pub(crate) beta: FakeBetaHeaders,
    pub(crate) cache_settings: Arc<CacheSettingsManager>,
    pub(crate) cache_reinit: Arc<RecordingReinit>,
    pub(crate) cipher: Arc<DbCipher>,
    pub(crate) warnings: Arc<Warnings>,
    pub(crate) logging: Arc<ProxyLogging>,
    pub(crate) websearch: Arc<WebsearchCallbacks>,
    pub(crate) semantic_filter: Arc<SemanticFilterSlotReload>,
    pub(crate) environment: Arc<AsyncMutex<BTreeMap<String, String>>>,
    pub(crate) tracebacks: watch::Sender<TracebackPolicy>,
    pub(crate) lookup: SecretLookup,
    router: Option<Arc<dyn SemanticFilterRuntime>>,
}

impl Harness {
    pub(crate) async fn start(router: Option<Arc<dyn SemanticFilterRuntime>>) -> Self {
        let database = Box::new(Database::new().await);
        Self::build(Some(database), router)
    }

    pub(crate) fn unconnected(router: Option<Arc<dyn SemanticFilterRuntime>>) -> Self {
        Self::build(None, router)
    }

    fn build(
        database: Option<Box<Database>>,
        router: Option<Arc<dyn SemanticFilterRuntime>>,
    ) -> Self {
        let beta = FakeBetaHeaders::new();
        let reload_sources = ReloadSources {
            clock: Arc::new(FixedClock { now: moment(1) }),
            cost_map: Arc::new(NoCostMap),
            beta_headers: Arc::new(beta.clone()),
        };
        let proxy = test_proxy_logging().expect("the proxy logging builds");
        let logging = proxy.logging;
        Self {
            database,
            periodic_reloads: Arc::new(PeriodicReloads::new(
                &CatalogProvenance::default(),
                moment(1),
            )),
            reload_sources,
            beta,
            cache_settings: Arc::new(CacheSettingsManager::default()),
            cache_reinit: Arc::new(RecordingReinit::default()),
            cipher: cipher(),
            warnings: Arc::new(Warnings::default()),
            websearch: Arc::new(WebsearchCallbacks::new(logging.as_ref())),
            semantic_filter: Arc::new(SemanticFilterSlotReload::new(logging.as_ref())),
            logging,
            environment: Arc::new(AsyncMutex::new(BTreeMap::new())),
            tracebacks: watch::Sender::new(TracebackPolicy::default()),
            lookup: SecretLookup::environment_only(),
            router,
        }
    }

    pub(crate) fn database(&self) -> &Database {
        self.database
            .as_deref()
            .expect("the test provisioned a database")
    }

    pub(crate) async fn close(self) {
        if let Some(database) = self.database {
            (*database).close().await;
        }
    }

    pub(crate) fn reloads(
        &self,
        dual: &Arc<DualCache<LocalMemoryOps>>,
    ) -> DatabaseSettingsReloads<LocalMemoryOps> {
        let handle = self.database.as_deref().map_or_else(
            || DatabaseHandle {
                store: Arc::new(PostgresStore { pool: None }),
                reader: Arc::new(PostgresStore { pool: None }),
                availability: Arc::new(Availability::default()),
                reconnect: None,
            },
            |database| database.handle.clone(),
        );
        let raw: RawKeySettings = serde_json::from_str(
            r#"{"general_settings":{"key_management_settings":{"hosted_keys":["REMOTE"],"access_mode":"read_and_write"}}}"#,
        ).unwrap();
        DatabaseSettingsReloads::new(DatabaseSettingsReloadsParts {
            environment: Arc::clone(&self.environment),
            selection: SelectingSecretManager {
                manager: Arc::clone(&self.lookup.manager),
                settings: raw.convert(&BTreeMap::new()).unwrap(),
                ssl_verify: Some(VerifySetting::Bool(false)),
            },
            handle,
            periodic_reloads: Arc::clone(&self.periodic_reloads),
            reload_sources: self.reload_sources.clone(),
            cache_settings: Arc::clone(&self.cache_settings),
            cache_reinit: Arc::<RecordingReinit>::clone(&self.cache_reinit),
            cipher: Arc::clone(&self.cipher),
            warnings: Arc::clone(&self.warnings),
            config_cache: Arc::clone(dual),
            config_ttl_seconds: 60.0_f64,
            clock: Arc::new(SystemWriteClock),
            pause: Arc::new(TokioPause),
            failures: Arc::new(ProxyLoggingFailureSink {
                logging: Arc::clone(&self.logging),
                redactor: Arc::new(AlertRedactor::default()),
            }),
            websearch: Arc::clone(&self.websearch),
            semantic_filter: Arc::clone(&self.semantic_filter),
            semantic_filter_router: self.router.clone(),
            tracebacks: self.tracebacks.clone(),
        })
    }
}

pub(crate) async fn beta_config(database: &Database) -> Option<JsonData> {
    let repository = ConfigRepository::new(Some(database.handle.client()), false);
    repository
        .get_param(BETA_HEADERS_PARAM)
        .await
        .expect("the beta config row reads")
        .map(|param| param.param_value)
}

pub(crate) fn dual_cache() -> Arc<DualCache<LocalMemoryOps>> {
    let clock: Arc<dyn Fn() -> f64 + Send + Sync> = Arc::new(|| 1_000.0_f64);
    let memory = Arc::new(LocalMemoryOps::new(1024, clock).expect("the memory tier builds"));
    Arc::new(DualCache::new(
        memory,
        None,
        DualCacheSettings {
            default_in_memory_ttl: None,
            default_redis_ttl: None,
            batch_cache_expiry: None,
            max_redis_batch_cache_size: 1000,
            redis_delete_chunk_size: 1000,
        },
    ))
}

pub(crate) fn cipher() -> Arc<DbCipher> {
    Arc::new(DbCipher {
        settings: CipherSettings {
            signing_key: Some(SecretString::from(CIPHER_KEY.to_owned())),
            algorithm: Algorithm::XSalsa20Poly1305,
        },
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    })
}

pub(crate) fn sealed(cipher: &DbCipher, text: &str) -> String {
    let stored = cipher
        .encrypt_value(
            StoredValue::<()>::Text(SecretString::from(text.to_owned())),
            None,
        )
        .expect("the test value seals");
    let StoredValue::Text(value) = stored else {
        panic!("a text value seals as text");
    };
    value.expose_secret().to_owned()
}

pub(crate) fn json(text: &str) -> JsonValue {
    serde_json::from_str(text).expect("the test fixture is JSON")
}

pub(crate) fn json_data(text: &str) -> JsonData {
    serde_json::from_str(text).expect("the test fixture is config data")
}

pub(crate) fn moment(hour: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 5, 6, hour, 0, 0)
        .single()
        .expect("the test moment is valid")
}

struct FixedClock {
    now: DateTime<Utc>,
}

impl GatewayRequestClock for FixedClock {
    fn utc_now(&self) -> DateTime<Utc> {
        self.now
    }
}

struct NoCostMap;

impl ModelCostMapSource for NoCostMap {
    fn refetch_cost_map(&self) -> CostMapFuture<'_> {
        Box::pin(async {
            ReloadOutcome::Unavailable(Unavailable {
                reason: "the settings reload test never fetches the cost map".to_owned(),
            })
        })
    }
}

#[derive(Clone)]
pub(crate) struct FakeBetaHeaders {
    matrix: Arc<BetaMatrix>,
    calls: Arc<AtomicUsize>,
}

impl FakeBetaHeaders {
    fn new() -> Self {
        let map = IndexMap::from([
            ("anthropic".to_owned(), BetaNode::Map(IndexMap::new())),
            ("bedrock".to_owned(), BetaNode::Map(IndexMap::new())),
            ("vertex_ai".to_owned(), BetaNode::Map(IndexMap::new())),
            (
                "provider_aliases".to_owned(),
                BetaNode::Map(IndexMap::new()),
            ),
            (
                "description".to_owned(),
                BetaNode::Text("providers".to_owned()),
            ),
        ]);
        Self {
            matrix: Arc::new(BetaMatrix(map)),
            calls: Arc::new(AtomicUsize::new(0)),
        }
    }

    pub(crate) fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl BetaHeadersSource for FakeBetaHeaders {
    fn reload(&self) -> BetaMatrixFuture<'_> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let matrix = Arc::clone(&self.matrix);
        Box::pin(async move { matrix })
    }
}

#[derive(Default)]
pub(crate) struct RecordingReinit {
    calls: Mutex<Vec<String>>,
    params: Mutex<Vec<CacheParams>>,
}

impl RecordingReinit {
    pub(crate) fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn params(&self) -> Vec<CacheParams> {
        self.params
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn record_call(&self, name: &str) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(name.to_owned());
    }
}

impl CacheReinit for RecordingReinit {
    fn init_cache(&self, params: &CacheParams) -> Result<(), CacheReinitError> {
        self.record_call("init_cache");
        self.params
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(params.clone());
        Ok(())
    }

    fn switch_on_response_caching(&self) {
        self.record_call("switch_on_response_caching");
    }
}

pub(crate) struct FakeRuntime {
    settings: Mutex<Vec<SemanticToolFilterSettings>>,
    active: AtomicUsize,
    max_active: AtomicUsize,
    pub(crate) ready: Arc<AtomicBool>,
    pub(crate) stalled: Arc<AtomicBool>,
    fail: bool,
}

impl FakeRuntime {
    pub(crate) fn new(fail: bool) -> Self {
        Self {
            settings: Mutex::new(Vec::new()),
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
            ready: Arc::new(AtomicBool::new(true)),
            stalled: Arc::new(AtomicBool::new(false)),
            fail,
        }
    }

    pub(crate) fn settings(&self) -> Vec<SemanticToolFilterSettings> {
        self.settings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn builds(&self) -> usize {
        self.settings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    pub(crate) fn max_active(&self) -> usize {
        self.max_active.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl SemanticFilterRuntime for FakeRuntime {
    async fn build_index(
        &self,
        settings: &SemanticToolFilterSettings,
    ) -> Result<Arc<dyn SemanticToolIndex>, SemanticFilterError> {
        let active_now = self.active.fetch_add(1, Ordering::SeqCst).saturating_add(1);
        if active_now > self.max_active.load(Ordering::SeqCst) {
            self.max_active.store(active_now, Ordering::SeqCst);
        }
        self.settings
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(settings.clone());
        yield_now().await;
        self.active.fetch_sub(1, Ordering::SeqCst);
        if self.fail {
            return Err(SemanticFilterError::Failed(
                "the test runtime failed to build its index".to_owned(),
            ));
        }
        let index: Arc<dyn SemanticToolIndex> = Arc::new(FakeIndex {
            ready: Arc::clone(&self.ready),
            stalled: Arc::clone(&self.stalled),
        });
        Ok(index)
    }

    async fn expand_mcp_tools(
        &self,
        _tools: &[JsonValue],
        _user_api_key_dict: &UserAPIKeyAuth,
    ) -> Result<Vec<JsonValue>, SemanticFilterError> {
        self.ready.store(true, Ordering::SeqCst);
        Ok(vec![json(
            r#"{"type":"function","function":{"name":"weather"}}"#,
        )])
    }

    async fn served_mcp_names(&self, names: BTreeSet<String>) -> BTreeSet<String> {
        names
    }
}

struct FakeIndex {
    ready: Arc<AtomicBool>,
    stalled: Arc<AtomicBool>,
}

#[async_trait]
impl SemanticToolIndex for FakeIndex {
    fn extract_user_query(&self, _messages: &[JsonValue]) -> String {
        String::new()
    }

    async fn filter_tool_names(
        &self,
        _query: &str,
        _available: &[JsonValue],
    ) -> Result<Vec<String>, SemanticFilterError> {
        Ok(Vec::new())
    }

    async fn indexes_tool(&self, _name: &str) -> bool {
        false
    }

    async fn is_ready(&self) -> bool {
        if self.stalled.load(Ordering::SeqCst) {
            pending::<()>().await;
        }
        self.ready.load(Ordering::SeqCst)
    }
}
