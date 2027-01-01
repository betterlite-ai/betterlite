#![cfg(test)]

use super::access_group_read;
use crate::app::inference::router_calls::router_calls;
use crate::pre_call::rewrites::CliOverrides;
use crate::routes::chat::call_hooks::tests::{drain_tasks, posted};
use crate::routes::embeddings::tests::router_logging_calls::ensure_router;
use crate::server::application;
use crate::server::chat_setup::chat_executor;
use crate::server::inputs::StartupOutputs;
use crate::server::shared_state::shared_from_startup;
use crate::server::shared_state::tests::{DatabaseFixture, shared_for};
use crate::state::ServerState;
use crate::state::auth_key_lookup::Slot;
use crate::state::sdk_callbacks::code_interpreter::sandbox::ToolRegistry;
use crate::state::shared::{Shared, SharedCli};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_context::agentic_callback::AgenticLoopCall;
use betterlite_context::agentic_loop_plan::{AgenticLoopPlan, JsonMap};
use betterlite_db::auth_reconnect::clock::SystemClock;
use betterlite_db::auth_reconnect::serving::{
    ReaderRecreate, ReaderRecreateFailure, ServingEngine, ServingReconnect,
};
use betterlite_db::database_refresh::handle::{
    PoolFuture, PoolHandle as _, PoolProvider as _, PoolTransport,
};
use betterlite_db::database_refresh::native::{NativePool, NativePoolProvider};
use betterlite_db::database_refresh::native_recreate::NativePoolRecreate as _;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::db_lifecycle::read_only::ReconnectControl as _;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as FixtureRequest;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::source::CatalogSnapshot;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::sandbox_lifecycle::resolution::resolve_sandbox_tool;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use betterlite_server_base::auth_context::testing::master_caller;
use betterlite_server_management::access_group_read::types::AccessGroupResource;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::task::JoinSet;
use tokio_postgres::NoTls;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

pub(crate) mod xai_failure;

#[must_use]
pub(crate) fn empty_config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("")
    .unwrap()
}

// the snapshot a swap test stores, over a cost map given as JSON text
#[must_use]
pub(crate) fn snapshot_over(json: &str) -> Arc<CatalogSnapshot> {
    let catalog = ModelCatalog::parse(json.as_bytes(), UnknownFields::Warn).unwrap();
    Arc::new(CatalogSnapshot::from(Arc::new(catalog)))
}

#[must_use]
pub(crate) fn state_for(config: &Config) -> Arc<ServerState> {
    // Route tests supply literal database URLs without running the binary's startup.
    let stores = config
        .sections
        .database_urls
        .config_url
        .as_ref()
        .and_then(|url| NativePoolProvider.build(url, None).ok())
        .map(|pool| RoutedStores::writer_only(Arc::new(pool.store())));
    state_over(config, stores)
}

#[must_use]
pub(crate) fn auth_state(config: &Config) -> Arc<ServerState> {
    ServingDatabase::configured(config, None).map_or_else(
        || state_over(config, None),
        |database| state_over(config, database),
    )
}

// routes::router over the RouterCalls application() builds from the same state once at startup
pub(crate) fn router(state: Arc<ServerState>, chat: Router, embeddings: Router) -> Router {
    let calls = router_calls(&state).unwrap();
    super::router(state, chat, embeddings, &calls)
}

// a server whose startup handed over routed stores, as a lifespan with a read replica does; the writer is the database the audit rows and every shared store reach
#[must_use]
pub(crate) fn state_over<Database>(config: &Config, database: Database) -> Arc<ServerState>
where
    Database: DatabaseFixture,
{
    assembled(config, database, BTreeMap::new())
}

// a server whose process environment holds these variables, which the callback builders read at startup
#[must_use]
pub(crate) fn state_in(config: &Config, environment: BTreeMap<String, String>) -> Arc<ServerState> {
    assembled(config, None, environment)
}

fn assembled<Database>(
    config: &Config,
    database: Database,
    environment: BTreeMap<String, String>,
) -> Arc<ServerState>
where
    Database: DatabaseFixture,
{
    let (executor, shared) = executor_and_shared(config, environment, database);
    Arc::new(ServerState::new(
        config,
        Arc::new(executor),
        Arc::new(shared),
    ))
}

// the executor and the in-memory Shared state_over builds over the process environment and routed stores, so a test can set a Shared field before the state exists
#[must_use]
pub(crate) fn executor_and_shared<Database>(
    config: &Config,
    environment: BTreeMap<String, String>,
    database: Database,
) -> (ChatExecutor, Shared)
where
    Database: DatabaseFixture,
{
    let executor = chat_executor(config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let values = shared_for(
        config,
        Arc::clone(&executor.model_cost),
        executor.client.clone(),
        environment,
        database,
    )
    .unwrap();
    (executor, values)
}

pub(crate) struct ServingDatabase {
    pub(crate) stores: RoutedStores,
    pub(crate) reconnect: Arc<ServingReconnect>,
}

impl ServingDatabase {
    pub(crate) fn configured(config: &Config, transport: Option<&PoolTransport>) -> Option<Self> {
        let url = config.sections.database_urls.config_url.as_ref()?;
        let pool = NativePoolProvider.build(url, transport).ok()?;
        Some(Self::new(config, Arc::new(pool), url))
    }

    // The test may have seeded a different writer from the URL advertised in its proxy settings.
    pub(crate) fn new(config: &Config, pool: Arc<NativePool>, url: &SecretString) -> Self {
        let stores = RoutedStores::writer_only(Arc::new(pool.store()));
        Self::routed(config, pool, stores, None, url)
    }

    fn routed(
        config: &Config,
        pool: Arc<NativePool>,
        stores: RoutedStores,
        reader: Option<Arc<dyn ReaderRecreate>>,
        url: &SecretString,
    ) -> Self {
        let engine = ServingEngine {
            pool,
            availability: Arc::clone(&stores.availability),
            reader,
        };
        let reconnect = ServingReconnect::new(
            engine,
            config.sections.auth_reconnect,
            Arc::new(SystemClock),
            Some(url.clone()),
        );
        Self {
            stores,
            reconnect: Arc::new(reconnect),
        }
    }
}

impl DatabaseFixture for ServingDatabase {
    fn install(self, startup: &mut StartupOutputs) {
        startup.db = Some(Arc::clone(&self.stores.writer));
        startup.routed_db = Some(self.stores);
        startup.db_reconnect = Some(self.reconnect);
    }
}

#[tokio::test]
async fn serving_fixture_uses_the_injected_writer_without_a_master_key() {
    let catalog = CatalogDatabase::open(2).await;
    let mut config = empty_config();
    config.sections.database_urls.config_url =
        Some(SecretString::from("postgresql://localhost:1/unused"));
    catalog
        .execute("CREATE TABLE seeded_writer (id INT); INSERT INTO seeded_writer VALUES (42)")
        .await;
    let database = ServingDatabase::new(
        &config,
        Arc::clone(&catalog.pool),
        &catalog.fixture.options.url,
    );
    let writer = Arc::clone(&database.stores.writer);
    let reconnect = Arc::clone(&database.reconnect);
    let state = state_over(&config, database);
    assert!(Arc::ptr_eq(state.shared.db.as_ref().unwrap(), &writer));
    assert!(Arc::ptr_eq(
        state.shared.db_reconnect.as_ref().unwrap(),
        &reconnect
    ));
    assert!(Slot::install(&state).await.is_some());
    let session = writer.session().await.unwrap();
    let row = session
        .query_one("SELECT id FROM seeded_writer", &[])
        .await
        .unwrap();
    assert_eq!(row.get::<_, i32>(0), 42);
    drop(session);
    drop(state);
    catalog.close().await;
}

#[tokio::test]
async fn serving_fixture_installs_the_same_writer_and_reconnect_in_startup_outputs() {
    let mut config = empty_config();
    config.sections.database_urls.config_url =
        Some(SecretString::from("postgresql://localhost:1/unused"));
    let database = ServingDatabase::configured(&config, None).unwrap();
    let writer = Arc::clone(&database.stores.writer);
    let reconnect = Arc::clone(&database.reconnect);
    let executor = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let mut startup = StartupOutputs::in_memory(&executor.model_cost).unwrap();
    database.install(&mut startup);
    assert!(Arc::ptr_eq(startup.db.as_ref().unwrap(), &writer));
    assert!(Arc::ptr_eq(
        &startup.routed_db.as_ref().unwrap().writer,
        &writer
    ));
    let shared = shared_from_startup(&config, &executor, startup, &TaskTracker::new(), false)
        .await
        .unwrap();
    assert!(Arc::ptr_eq(
        shared.db_reconnect.as_ref().unwrap(),
        &reconnect
    ));
    let state = Arc::new(ServerState::new(&config, Arc::new(executor), shared));
    assert!(Slot::install(&state).await.is_some());
}

#[tokio::test]
async fn configured_authentication_fixture_does_not_require_a_master_key() {
    let mut config = empty_config();
    config.sections.database_urls.config_url =
        Some(SecretString::from("postgresql://localhost:1/unused"));
    let state = auth_state(&config);
    assert!(state.shared.db.is_some());
    assert!(state.shared.db_reconnect.is_some());
    assert!(Slot::install(&state).await.is_some());
}

#[tokio::test]
async fn replica_pair_reconnect_recreates_the_pools_behind_its_stores() {
    let pair = ReplicaPair::open().await;
    pair.degrade();
    let database = pair.serving(&empty_config());
    assert!(Arc::ptr_eq(
        &database.stores.availability,
        &pair.stores.availability
    ));
    assert!(
        database
            .reconnect
            .force_recreate("replica pair", None)
            .await
    );
    assert_eq!(pair.writer_pool.observe().generation, 1);
    assert_eq!(pair.reader_pool.observe().generation, 1);
    let flags = &pair.stores.availability;
    assert!(!flags.reader_unavailable.load(Ordering::SeqCst));
    drop(database);
    pair.close().await;
}

#[tokio::test]
async fn a_url_alone_does_not_replace_an_in_memory_fixture_with_a_serving_pool() {
    let mut config = empty_config();
    config.sections.database_urls.config_url =
        Some(SecretString::from("postgresql://localhost:1/unused"));
    let state = state_over(&config, None);
    assert!(state.shared.db.is_none());
    assert!(state.shared.routed_db.is_none());
    assert!(state.shared.db_reconnect.is_none());
    let writer_only = state_for(&config);
    assert!(writer_only.shared.db.is_some());
    assert!(writer_only.shared.db_reconnect.is_none());
    assert!(Slot::install(&writer_only).await.is_none());
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

// two fixture databases on the nextest server, the second standing in for the read replica
pub(crate) struct ReplicaPair {
    pub(crate) writer: PostgresFixture,
    pub(crate) reader: PostgresFixture,
    writer_pool: Arc<NativePool>,
    reader_pool: Arc<NativePool>,
    pub(crate) stores: RoutedStores,
}

// The lifespan's reader refresh recreates the replica pool after the writer; here that is the pair's own replica pool.
struct ReplicaRecreate(Arc<NativePool>);

impl ReaderRecreate for ReplicaRecreate {
    fn recreate(&self) -> PoolFuture<'_, (), ReaderRecreateFailure> {
        Box::pin(async move {
            let hold = self.0.acquire_recreate_gate(None).await;
            let recreated = self.0.recreate_locked(None).await;
            drop(hold);
            recreated
                .map(|_replaced| ())
                .map_err(|error| ReaderRecreateFailure {
                    source: Arc::new(error),
                })
        })
    }
}

async fn catalog_database() -> PostgresFixture {
    let url = Environment::parse_from(["routes-replica-tests"])
        .url
        .map(SecretString::from);
    let statements =
        catalog_statements(&PACKAGED_CATALOGS).expect("the packaged catalogs provide statements");
    PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .expect("a Postgres database fixture")
}

async fn pooled_catalog(transport: Option<&PoolTransport>) -> (PostgresFixture, Arc<NativePool>) {
    let fixture = catalog_database().await;
    let pool = NativePoolProvider
        .build(&fixture.options.url, transport)
        .expect("the fixture pool builds");
    (fixture, Arc::new(pool))
}

// Seed, serve and simulate outages on the same pool, even when the proxy config names another URL.
pub(crate) struct CatalogDatabase {
    fixture: PostgresFixture,
    pub(crate) pool: Arc<NativePool>,
}

impl CatalogDatabase {
    pub(crate) async fn open(max_size: usize) -> Self {
        let transport = PoolTransport {
            max_size: Some(max_size),
        };
        let (fixture, pool) = pooled_catalog(Some(&transport)).await;
        Self { fixture, pool }
    }

    pub(crate) fn state(&self, config: &Config) -> Arc<ServerState> {
        let database =
            ServingDatabase::new(config, Arc::clone(&self.pool), &self.fixture.options.url);
        state_over(config, database)
    }

    pub(crate) fn url(&self) -> &str {
        self.fixture.options.url.expose_secret()
    }

    pub(crate) async fn execute(&self, sql: &str) {
        let client = self.pool.session().await.unwrap();
        client.batch_execute(sql).await.unwrap();
    }

    pub(crate) async fn close(self) {
        self.pool.close();
        self.fixture.close_async().await.unwrap();
    }
}

fn store_over(fixture: &PostgresFixture) -> Arc<PostgresStore> {
    let url = fixture.options.url.expose_secret();
    let manager = Manager::new(url.parse().expect("the fixture URL parses"), NoTls);
    let pool = Pool::builder(manager)
        .build()
        .expect("the fixture pool builds");
    Arc::new(PostgresStore { pool: Some(pool) })
}

impl ReplicaPair {
    pub(crate) async fn open() -> Self {
        let (writer, writer_pool) = pooled_catalog(None).await;
        let (reader, reader_pool) = pooled_catalog(None).await;
        let stores = RoutedStores {
            writer: Arc::new(writer_pool.store()),
            reader: Arc::new(reader_pool.store()),
            availability: Arc::new(Availability::default()),
        };
        Self {
            writer,
            reader,
            writer_pool,
            reader_pool,
            stores,
        }
    }

    // the same rows on both sides, each carrying its side's name where the template says SIDE
    pub(crate) async fn seed(&self, template: &str) {
        let sides = [
            (&self.stores.writer, "writer"),
            (&self.stores.reader, "replica"),
        ];
        for (store, side) in sides {
            let client = store.session().await.expect("a fixture session");
            client
                .batch_execute(&template.replace("SIDE", side))
                .await
                .expect("the seed rows insert");
        }
    }

    // the pair's stores with a reconnect over the same pools and availability flags
    pub(crate) fn serving(&self, config: &Config) -> ServingDatabase {
        let replica: Arc<dyn ReaderRecreate> =
            Arc::new(ReplicaRecreate(Arc::clone(&self.reader_pool)));
        ServingDatabase::routed(
            config,
            Arc::clone(&self.writer_pool),
            self.stores.clone(),
            Some(replica),
            &self.writer.options.url,
        )
    }

    // what the replica probe records when the reader stops answering
    pub(crate) fn degrade(&self) {
        self.stores
            .availability
            .reader_unavailable
            .store(true, Ordering::SeqCst);
    }

    pub(crate) async fn close(self) {
        self.writer
            .close_async()
            .await
            .expect("the writer fixture closes");
        self.reader
            .close_async()
            .await
            .expect("the replica fixture closes");
    }
}

// a state over outputs a test filled first (its hooks, database or audit service), built as the server's start builds it
pub(crate) async fn state_from(config: &Config, startup: StartupOutputs) -> Arc<ServerState> {
    let executor = chat_executor(config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let shared = shared_from_startup(config, &executor, startup, &TaskTracker::new(), false)
        .await
        .unwrap();
    Arc::new(ServerState::new(config, Arc::new(executor), shared))
}

#[derive(Deserialize)]
struct ListedGroup {
    access_group_id: String,
    access_mcp_servers: [AccessGroupResource; 2],
}

async fn access_group_state(fixture: &PostgresFixture) -> Arc<ServerState> {
    let url = fixture.options.url.expose_secret();
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!("general_settings:\n  database_url: '{url}'\n"))
    .unwrap();
    let state = state_for(&config);
    let servers = serde_json::from_str(
        r#"{
            "docs": {"server_id": "m1", "url": "https://docs.example.org/mcp", "transport": "http"},
            "issues": {"server_id": "m2", "url": "https://issues.example.org/mcp", "transport": "http"}
        }"#,
    )
    .unwrap();
    let aliases = serde_json::from_str(r#"{"help": "docs"}"#).unwrap();
    state
        .shared
        .mcp_registry
        .load_servers_from_config(&servers, Some(&aliases))
        .await
        .unwrap();
    let session = store_over(fixture).session().await.unwrap();
    session.batch_execute(
        r#"INSERT INTO "LiteLLM_AccessGroupTable" (access_group_id, access_group_name, access_mcp_server_ids)
           VALUES ('g1', 'Readers', ARRAY['m1', 'm2'])"#,
    ).await.unwrap();
    state
}

#[tokio::test]
async fn access_group_lists_configured_mcp_names() {
    let fixture = catalog_database().await;
    let state = access_group_state(&fixture).await;
    // B821's outer route admission refuses this path, so exercise the read router directly.
    let request = Request::get("/v1/access_group")
        .extension(master_caller())
        .body(Body::empty())
        .unwrap();
    let response = access_group_read::routes(&state)
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let [group]: [ListedGroup; 1] = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(group.access_group_id, "g1");
    let [docs, issues] = group.access_mcp_servers;
    assert_eq!(docs.id, "m1");
    assert_eq!(docs.name.as_deref(), Some("help"));
    assert_eq!(issues.id, "m2");
    assert_eq!(issues.name.as_deref(), Some("issues"));
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn stub_routes_answer_not_found() {
    let config = empty_config();
    let application = router(state_for(&config), Router::new(), Router::new());
    let health = application
        .clone()
        .oneshot(
            Request::get("/health/liveness")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    let unserved = application
        .oneshot(
            Request::get("/v1/chat/completions")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unserved.status(), StatusCode::NOT_FOUND);
    let body = to_bytes(unserved.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&*body, br#"{"detail":"Not Found"}"#);
}

#[rstest]
#[case::liveliness("/health/liveliness", r#""I'm alive!""#)]
#[case::liveness("/health/liveness", r#""I'm alive!""#)]
#[case::readiness("/health/readiness", r#"{"status":"healthy"}"#)]
#[tokio::test]
async fn health_area_answers_without_a_key(#[case] path: &str, #[case] expected: &str) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: sk-test-master\n")
    .unwrap();
    let application = router(state_for(&config), Router::new(), Router::new());
    let health = application
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::OK);
    let body = to_bytes(health.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&*body, expected.as_bytes());
}

#[rstest]
#[case::liveliness("/health/liveliness", r#""I'm alive!""#)]
#[case::liveness("/health/liveness", r#""I'm alive!""#)]
#[case::readiness("/health/readiness", r#"{"status":"healthy"}"#)]
#[tokio::test]
async fn health_area_started_shutdown_answers_503(#[case] path: &str, #[case] healthy: &str) {
    let config = empty_config();
    let state = state_for(&config);
    let application = router(Arc::clone(&state), Router::new(), Router::new());
    let healthy_response = application
        .clone()
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(healthy_response.status(), StatusCode::OK);
    let healthy_body = to_bytes(healthy_response.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(&*healthy_body, healthy.as_bytes());
    state.shared.shutdown.start_shutdown();
    let health = application
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = to_bytes(health.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&*body, br#"{"status":"shutting_down"}"#);
}

#[tokio::test]
async fn health_area_unknown_path_answers_not_found() {
    let config = empty_config();
    let application = router(state_for(&config), Router::new(), Router::new());
    let health = application
        .oneshot(
            Request::get("/health/unlisted")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(health.status(), StatusCode::NOT_FOUND);
    let body = to_bytes(health.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&*body, br#"{"detail":"Not Found"}"#);
}

#[tokio::test]
async fn the_state_builds_its_chat_calls_once() {
    let state = state_for(&empty_config());
    let first = state.chat_calls().unwrap();
    let second = state.chat_calls().unwrap();
    assert!(Arc::ptr_eq(&first, &second));
    assert!(Arc::ptr_eq(&first.executor, &state.executor));
    assert!(Arc::ptr_eq(
        &first.subscription,
        &state.subscription_runtime
    ));
}

fn sandbox_state() -> (Arc<ServerState>, Arc<RecordingReader>) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("litellm_settings:\n  callbacks: [code_interpreter_interception]\nsandbox_tools:\n  - sandbox_tool_name: local\n    litellm_params: {sandbox_provider: test, api_key: os.environ/TOOL_KEY}\n")
    .unwrap();
    let state = state_for(&config);
    let reader = Arc::new(RecordingReader::default());
    let live = live_with_reader(Arc::clone(&reader), None, Arc::default());
    *state.shared.secrets.manager.write().unwrap() = live.lookup.manager.write().unwrap().take();
    state.sdk_callbacks.install(&config, &state.shared).unwrap();
    (state, reader)
}

#[tokio::test]
async fn the_server_reads_rotated_sandbox_credentials_after_installation() {
    let (state, reader) = sandbox_state();
    let registry = ToolRegistry {
        entries: state.config.sections.sandbox_dispatch.sandbox_tools.clone(),
        secrets: Arc::clone(&state.shared.secrets),
        environment: state.shared.environment.clone(),
    };
    let assert_read = async |key: &str| {
        reader
            .answers
            .lock()
            .unwrap()
            .insert("TOOL_KEY".to_owned(), key.to_owned());
        let tools = registry.resolved().await;
        let found = resolve_sandbox_tool(Some("local"), &tools).unwrap();
        assert_eq!(found.api_key.unwrap().expose_secret(), key);
        assert!(resolve_sandbox_tool(Some("unknown"), &tools).is_none());
    };
    assert_read("original").await;
    assert_read("rotated").await;
}

#[tokio::test]
async fn installed_sandbox_hooks_consult_the_manager_at_each_phase() {
    let (state, reader) = sandbox_state();
    let callbacks = state.sdk_callbacks.snapshot().unwrap();
    let hook = callbacks.agentic_callbacks().pop().unwrap();
    let empty = JsonMap::new();
    let response = RawValue::from_string("{}".to_owned()).unwrap();
    let call = AgenticLoopCall {
        tools: &empty,
        model: "test",
        messages: &[],
        response: &response,
        optional_params: &empty,
        logging: None,
        stream: false,
        kwargs: &empty,
    };
    // Without a selected provider the plan fails before any container is created.
    hook.build_agentic_loop_plan(&call).await.unwrap_err();
    let plan = AgenticLoopPlan::default();
    let reply = hook
        .post_agentic_loop_response(response, &plan, &empty)
        .await
        .unwrap();
    assert_eq!(reply.get(), "{}");
    hook.agentic_loop_cleanup(&plan, &empty).await.unwrap();
    assert_eq!(reader.reads.lock().unwrap().as_slice(), ["TOOL_KEY"; 3]);
}

#[tokio::test]
async fn sandbox_response_inserts_the_execution_before_the_message() {
    let (state, reader) = sandbox_state();
    let callbacks = state.sdk_callbacks.snapshot().unwrap();
    let hook = callbacks.agentic_callbacks().pop().unwrap();
    let response = RawValue::from_string(r#"{"output":[{"type":"message"}]}"#.to_owned()).unwrap();
    let plan: AgenticLoopPlan = serde_json::from_str(
        r#"{"metadata":{"code_interpreter_calls":[{"type":"code_interpreter_call"}]}}"#,
    )
    .unwrap();
    let reply = hook
        .post_agentic_loop_response(response, &plan, &JsonMap::new())
        .await
        .unwrap();
    assert_eq!(
        reply.get(),
        r#"{"output":[{"type":"code_interpreter_call"},{"type":"message"}]}"#
    );
    assert_eq!(reader.reads.lock().unwrap().as_slice(), ["TOOL_KEY"]);
}

#[tokio::test]
async fn sandbox_cleanup_captures_the_container_before_remote_deletion() {
    use crate::state::sdk_callbacks::code_interpreter::sandbox::{
        DispatchRegistry, InterceptionSandboxError,
    };
    use betterlite_openai::sandbox_lifecycle::lifecycle::{Container, SandboxRegistry as _};
    use betterlite_openai::sandbox_lifecycle::resolution::SandboxToolParams;

    let (state, _reader) = sandbox_state();
    let registry = DispatchRegistry::new(&state.shared.http, &state.shared.environment);
    let cleanup = registry.defer_delete();
    let params = SandboxToolParams {
        sandbox_provider: "test".to_owned(),
        api_base: None,
        api_key: None,
    };
    let container = Container::String("uncached".to_owned());
    cleanup.delete(&params, &container).await.unwrap();
    let (owned, handle) = cleanup.deletion.unwrap().into_inner().unwrap().unwrap();
    assert_eq!(owned.sandbox_provider, "test");
    assert_eq!(handle, container);
    assert!(matches!(
        registry.delete(&owned, &handle).await,
        Err(InterceptionSandboxError::UnknownContainer)
    ));
}

const CLI_CHAT: &str = r#"{"model":"openai/gpt-cli","messages":[{"role":"user","content":"hi"}]}"#;
const CLI_CHAT_ANSWER: &str = r#"{"id":"c1","object":"chat.completion","created":7,"model":"gpt-cli","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}]}"#;
const CLI_TEXT_ANSWER: &str = r#"{"id":"cmpl-1","object":"text_completion","created":7,"model":"gpt-3.5-turbo-instruct","choices":[{"text":" hello","index":0,"logprobs":null,"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;
const CLI_EMBEDDING_ANSWER: &str = r#"{"object":"list","data":[{"object":"embedding","index":0,"embedding":[0.1,0.2]}],"model":"text-embedding-3-small","usage":{"prompt_tokens":1,"total_tokens":1}}"#;
const CLI_JSON: [(&str, &str); 1] = [("content-type", "application/json")];
const CLI_MESSAGES: &str =
    r#"{"model":"openai/gpt-cli","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#;
const CLI_MESSAGE_ANSWER: &str = r#"{"id":"msg_1","type":"message","role":"assistant","model":"claude-cli","content":[{"type":"text","text":"hi"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":2,"output_tokens":1}}"#;
const CLI_ROUTED: &str = "model_list:\n  - {model_name: known, litellm_params: {model: openai/known-model, api_base: 'http://127.0.0.1:9/v1', api_key: sk-known}}\n";
const CLI_EMBEDDING: &str = r#"{"model":"client-model","input":"hi"}"#;
const CLI_PROMPT: &str = r#"{"model":"client-model","prompt":"hi"}"#;
const CLI_TEXT_MODEL: &str = "text-completion-openai/gpt-3.5-turbo-instruct";
const CLI_SSE: [(&str, &str); 1] = [("content-type", "text/event-stream")];
const CLI_CHUNKS: &str = "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"created\":7,\"model\":\"gpt-cli\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

#[derive(Deserialize)]
struct SentBody {
    model: String,
    temperature: Option<f64>,
    max_tokens: Option<i64>,
    max_completion_tokens: Option<i64>,
}

// the proxy as a `litellm --model` start hands it over: the source's model_list, and the CLI values in Shared
async fn cli_app(
    source: &str,
    cli: SharedCli,
    environment: BTreeMap<String, String>,
) -> (Router, Arc<ServerState>) {
    // the loader reads REQUEST_TIMEOUT and the other settings from the same environment the process starts with
    let loader = ConfigLoader {
        lookup: environment,
    };
    let config = loader.load(source).unwrap();
    let (executor, mut shared) = executor_and_shared(&config, loader.lookup.clone(), None);
    // the direct branch reads provider keys through the live secrets, not the startup environment
    let secrets = &shared.live_secrets.environment;
    secrets.lock().await.extend(loader.lookup);
    shared.cli = cli;
    application(&config, executor, Arc::new(shared), &TaskTracker::new())
        .await
        .unwrap()
}

fn cli_values(model: Option<&str>, base: Option<String>, temperature: Option<f64>) -> SharedCli {
    SharedCli {
        user_model: model.map(str::to_owned),
        cli_overrides: CliOverrides {
            temperature,
            request_timeout: None,
            max_tokens: None,
            api_base: base,
            headers: None,
        },
    }
}

fn cli_environment(base: Option<String>) -> BTreeMap<String, String> {
    let mut environment = BTreeMap::from([
        ("OPENAI_API_KEY".to_owned(), "sk-cli".to_owned()),
        ("ANTHROPIC_API_KEY".to_owned(), "sk-ant-cli".to_owned()),
    ]);
    if let Some(address) = base {
        environment.insert("ANTHROPIC_API_BASE".to_owned(), address.clone());
        environment.insert("OPENAI_API_BASE".to_owned(), address);
    }
    environment
}

async fn cli_answer(app: Router, path: &str, body: &str) -> (StatusCode, String) {
    let response = app.oneshot(posted(path, body)).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

// Serving::finish blocks on a TCP connect and a thread join, so it runs off the runtime's workers
async fn cli_sent(upstream: Serving) -> Result<FixtureRequest, FixtureError> {
    let mut finishing = JoinSet::new();
    finishing.spawn_blocking(move || upstream.finish());
    finishing.join_next().await.unwrap().unwrap()
}

#[rstest]
#[case::chat(("/v1/chat/completions", CLI_CHAT), "openai/gpt-cli", CLI_CHAT_ANSWER, (Some(0.25_f64), None, None))]
#[case::o_series(("/v1/chat/completions", r#"{"model":"client-model","max_tokens":64,"messages":[{"role":"user","content":"hi"}]}"#), "openai/o3", CLI_CHAT_ANSWER, (None, None, Some(64_i64)))]
#[case::completions(("/v1/completions", CLI_PROMPT), CLI_TEXT_MODEL, CLI_TEXT_ANSWER, (None, None, None))]
#[case::embeddings(("/v1/embeddings", CLI_EMBEDDING), "openai/text-embedding-3-small", CLI_EMBEDDING_ANSWER, (None, None, None))]
#[case::messages(("/v1/messages", CLI_MESSAGES), "anthropic/claude-cli", CLI_MESSAGE_ANSWER, (None, Some(16_i64), None))]
#[tokio::test]
async fn cli_model_requests_take_the_direct_branch(
    #[case] route: (&str, &str),
    #[case] cli_model: &str,
    #[case] answer: &str,
    #[case] expected: (Option<f64>, Option<i64>, Option<i64>),
    #[values(true, false)] cli_base: bool,
) {
    let (path, request) = route;
    let upstream = serve(reply("200 OK", &CLI_JSON, answer), Duration::ZERO).unwrap();
    let base = format!("http://{}/v1", upstream.address);
    // with a CLI api_base the plan takes the api_base branch, without one the user_model branch
    let (cli_api_base, environment_base) = if cli_base {
        (Some(base), None)
    } else {
        (None, Some(base))
    };
    let cli = cli_values(Some(cli_model), cli_api_base, expected.0);
    let (app, state) = cli_app("", cli, cli_environment(environment_base)).await;
    assert!(state.shared.router.get().is_none());
    let (status, body) = cli_answer(app, path, request).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let got: SentBody = serde_json::from_str(&cli_sent(upstream).await.unwrap().body).unwrap();
    let upstream_model = cli_model.split_once('/').map(|(_, name)| name);
    assert_eq!(Some(got.model.as_str()), upstream_model);
    let fields = (got.temperature, got.max_tokens, got.max_completion_tokens);
    assert_eq!(fields, expected);
    drain_tasks(&state).await;
}

#[rstest]
#[case::chat_deadline(("/v1/chat/completions", CLI_CHAT), "openai/gpt-cli", CLI_CHAT_ANSWER, Some(0.5_f64), None, StatusCode::REQUEST_TIMEOUT)]
#[case::chat_override_beats_cli(("/v1/chat/completions", r#"{"model":"client-model","router_settings_override":{"timeout":1},"messages":[{"role":"user","content":"hi"}]}"#), "openai/gpt-cli", CLI_CHAT_ANSWER, Some(5.0_f64), None, StatusCode::REQUEST_TIMEOUT)]
#[case::chat_without_a_deadline(("/v1/chat/completions", CLI_CHAT), "openai/gpt-cli", CLI_CHAT_ANSWER, None, None, StatusCode::OK)]
#[case::chat_environment_deadline(("/v1/chat/completions", CLI_CHAT), "openai/gpt-cli", CLI_CHAT_ANSWER, None, Some("0.5"), StatusCode::REQUEST_TIMEOUT)]
#[case::stream_ignores_stream_timeout(("/v1/chat/completions", r#"{"model":"client-model","stream":true,"stream_timeout":5,"messages":[{"role":"user","content":"hi"}]}"#), "openai/gpt-cli", CLI_CHAT_ANSWER, Some(0.5_f64), None, StatusCode::REQUEST_TIMEOUT)]
#[case::text_deadline(("/v1/completions", CLI_PROMPT), CLI_TEXT_MODEL, CLI_TEXT_ANSWER, Some(0.5_f64), None, StatusCode::REQUEST_TIMEOUT)]
#[case::text_environment_deadline(("/v1/completions", CLI_PROMPT), CLI_TEXT_MODEL, CLI_TEXT_ANSWER, None, Some("0.5"), StatusCode::REQUEST_TIMEOUT)]
#[case::embedding_keeps_its_own_timeout(("/v1/embeddings", CLI_EMBEDDING), "openai/text-embedding-3-small", CLI_EMBEDDING_ANSWER, Some(0.5_f64), Some("0.5"), StatusCode::OK)]
#[tokio::test]
async fn cli_model_request_timeout_bounds_the_direct_calls(
    #[case] route: (&str, &str),
    #[case] cli_model: &str,
    #[case] answer: &str,
    #[case] request_timeout: Option<f64>,
    #[case] environment_timeout: Option<&str>,
    #[case] expected: StatusCode,
) {
    let (path, request) = route;
    let upstream = serve(reply("200 OK", &CLI_JSON, answer), Duration::from_secs(3)).unwrap();
    let mut environment = cli_environment(Some(format!("http://{}/v1", upstream.address)));
    if let Some(seconds) = environment_timeout {
        environment.insert("REQUEST_TIMEOUT".to_owned(), seconds.to_owned());
    }
    let mut cli = cli_values(Some(cli_model), None, None);
    cli.cli_overrides.request_timeout = request_timeout;
    let (app, state) = cli_app("", cli, environment).await;
    let (status, body) = cli_answer(app, path, request).await;
    assert_eq!(status, expected, "{body}");
    let sent: SentBody = serde_json::from_str(&cli_sent(upstream).await.unwrap().body).unwrap();
    let upstream_model = cli_model.split_once('/').map(|(_, name)| name);
    assert_eq!(Some(sent.model.as_str()), upstream_model);
    drain_tasks(&state).await;
}

#[rstest]
#[case::openai("openai/gpt-cli", false, &CLI_JSON, CLI_CHAT_ANSWER)]
#[case::openai_stream("openai/gpt-cli", true, &CLI_SSE, CLI_CHUNKS)]
#[case::anthropic("anthropic/claude-cli", false, &CLI_JSON, CLI_MESSAGE_ANSWER)]
#[case::text_completion(CLI_TEXT_MODEL, false, &CLI_JSON, CLI_TEXT_ANSWER)]
#[tokio::test]
async fn cli_model_headers_reach_the_direct_chat_upstream(
    #[case] cli_model: &str,
    #[case] stream: bool,
    #[case] content: &[(&str, &str)],
    #[case] answer: &str,
) {
    let upstream = serve(reply("200 OK", content, answer), Duration::ZERO).unwrap();
    let environment = cli_environment(Some(format!("http://{}/v1", upstream.address)));
    let mut cli = cli_values(Some(cli_model), None, None);
    cli.cli_overrides.headers = Some(BTreeMap::from([
        ("x-cli".to_owned(), "from-cli".to_owned()),
        ("x-shared".to_owned(), "cli-value".to_owned()),
    ]));
    let (app, state) = cli_app("", cli, environment).await;
    let request = format!(
        r#"{{"model":"client-model","stream":{stream},"messages":[{{"role":"user","content":"hi"}}],"headers":{{"X-Shared":"client-value"}},"extra_headers":{{"x-client":"kept"}}}}"#
    );
    let (status, body) = cli_answer(app, "/v1/chat/completions", &request).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let head = cli_sent(upstream).await.unwrap().head.to_ascii_lowercase();
    let names = ["x-cli:", "x-client:", "x-shared:"];
    let mut sent: Vec<&str> = head
        .lines()
        .map(str::trim)
        .filter(|line| names.iter().any(|name| line.starts_with(name)))
        .collect();
    sent.sort_unstable();
    let expected = ["x-cli: from-cli", "x-client: kept", "x-shared: cli-value"];
    assert_eq!(sent, expected, "{head}");
    drain_tasks(&state).await;
}

#[rstest]
#[case::chat_without_a_cli_model("", None, "/v1/chat/completions", CLI_CHAT)]
#[case::chat_with_a_router(CLI_ROUTED, Some("openai/gpt-cli"), "/v1/chat/completions", CLI_CHAT)]
#[case::messages_without_a_cli_model("", None, "/v1/messages", CLI_MESSAGES)]
#[tokio::test]
async fn cli_model_answers_not_found_without_the_user_model_branch(
    #[case] source: &str,
    #[case] cli_model: Option<&str>,
    #[case] path: &str,
    #[case] request: &str,
) {
    let upstream = serve(reply("200 OK", &CLI_JSON, CLI_CHAT_ANSWER), Duration::ZERO).unwrap();
    let base = format!("http://{}/v1", upstream.address);
    let cli = cli_values(cli_model, None, None);
    let (app, state) = cli_app(source, cli, cli_environment(Some(base))).await;
    if !source.is_empty() {
        ensure_router(&state);
    }
    assert_eq!(state.shared.router.get().is_some(), !source.is_empty());
    let (status, body) = cli_answer(app, path, request).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(cli_sent(upstream).await.ok().map(|sent| sent.body), None);
    drain_tasks(&state).await;
}
