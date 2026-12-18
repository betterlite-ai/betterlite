#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::{Arc, PoisonError};

use betterlite_auth::agent_registry::AgentRegistryApi as _;
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_cache::disk::Clock;
use betterlite_config::types::Config;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_logging::registry::CallbackRegistry;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::proxy_logging::state::ProxyLogging;
use betterlite_server::proxy_logging::testing::proxy_logging as test_proxy_logging;
use betterlite_server::server::chat_setup::chat_executor;
use betterlite_server::server_registries::PassThroughState;
use betterlite_server_management::model_reconcile_lock::ModelReconcileLock;
use betterlite_server_ops::config_overlay_port::ConfigOverlayPortError;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use tokio::sync::{Mutex as AsyncMutex, RwLock as AsyncRwLock};

use super::super::loading::ConfigRead;
use super::super::non_llm;
use super::super::shared::Resolved;
use super::{FileOverlay, SyncInputs, build_sync};
use crate::db_config_overlay::source::{ConfigSource, parse_config_file};
use crate::db_config_overlay::state::RuntimeEffect;
use crate::db_object_sync::prompts::Prompts;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::lifespan::config_load::non_llm::LoadedNonLlm;
use crate::lifespan::config_load::prompts::load_prompts;
use crate::lifespan::error::{LifespanError, StepError};
use crate::lifespan::router_boot::tests::support::{config_from, inject, list, object, text};
use crate::lifespan::sync_wiring::values::{SyncValues, sync_values};
use crate::lifespan::tests::handoff_support::{Extra, HandoffSetup, PLAIN, address, start_handoff};

const BASE_CONFIG: &str = "general_settings:\n  master_key: sk-test\n";

const ROUTE_CONFIG: &str = "general_settings:\n  master_key: sk-test\n  pass_through_endpoints:\n    - path: /custom-route\n      target: https://example.test\n";

const PATHLESS_ROUTE_CONFIG: &str = "general_settings:\n  master_key: sk-test\n  pass_through_endpoints:\n    - target: https://example.test\n";

fn resolved(config: &Config, environment: BTreeMap<String, String>) -> Resolved {
    let chat = chat_executor(config, &environment, StdRng::seed_from_u64(7_u64)).unwrap();
    let secrets = Arc::new(SecretLookup::environment_only());
    let client = &chat.client;
    let aws =
        AwsCredentialChain::from_environment(environment.clone(), client, Arc::clone(&secrets))
            .unwrap();
    Resolved {
        secrets,
        environment: Arc::new(AsyncMutex::new(environment)),
        chat,
        redis_factory: Arc::new(LiveClientFactory::new(None)),
        aws,
    }
}

fn config_file(folder: &tempfile::TempDir, text: &str) -> String {
    let file = folder.path().join("config.yaml");
    fs::write(&file, text).unwrap();
    file.to_str().unwrap().to_owned()
}

#[tokio::test]
async fn handoff_sync_one_registry() {
    let with_database = HandoffSetup {
        extras: &[Extra::Database],
        ..PLAIN
    };
    let handoff = start_handoff(with_database).await;
    let started = handoff.started();
    let registry = address(&started.agents);
    assert_eq!(handoff.pointer("grant_registry"), registry);
    assert_eq!(handoff.pointer("jwt_registry"), registry);
    assert_eq!(address(&started.config_sync.object_sync.agents), registry);
    let held = started.agents.get_agent_list(None).len();
    assert_eq!(handoff.pointer("grant_agent_count"), held);
    handoff.stop().await;
}

// the config loader refuses a top-level agents or default_vertex_config key, so the step reads them injected
#[tokio::test]
async fn handoff_sync_non_llm_step_loads_the_configured_values() {
    let mut config = config_from(BASE_CONFIG);
    let card = object(vec![("model", text("gpt-4o"))]);
    let alpha = object(vec![
        ("agent_name", text("alpha")),
        ("agent_card_params", card),
    ]);
    inject(&mut config, "agents", list(vec![alpha]));
    let vertex = object(vec![
        ("vertex_project", text("os.environ/VERTEX_PROJECT")),
        ("vertex_location", text("us-central1")),
    ]);
    inject(&mut config, "default_vertex_config", vertex);
    let environment = BTreeMap::from([("VERTEX_PROJECT".to_owned(), "my-project".to_owned())]);
    let parts = resolved(&config, environment);
    let loaded = non_llm::load(&config, None, &parts).await.unwrap();
    assert!(loaded.agents.get_agent_by_name("alpha").is_some());
    let router = loaded
        .pass_through
        .credentials
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    let default = router.default_vertex_config.clone().unwrap();
    let provider = (router.resolve_provider)("gpt-4o", None);
    drop(router);
    assert_eq!(default.vertex_project.as_deref(), Some("my-project"));
    assert_eq!(default.vertex_location.as_deref(), Some("us-central1"));
    assert_eq!(provider.as_deref(), Some("openai"));
}

#[tokio::test]
async fn handoff_sync_shared_overlay() {
    let handoff = start_handoff(PLAIN).await;
    let started = handoff.started();
    let sync = &started.config_sync;
    let object_sync = &sync.object_sync;
    assert_eq!(address(&object_sync.overlay), address(&sync.overlay));
    assert_eq!(
        address(&object_sync.environment),
        address(&started.environment)
    );
    assert!(object_sync.database.is_none());
    let router = started.router.get().unwrap();
    let tools = object_sync.search_tool_router.as_ref().unwrap();
    assert_eq!(address(tools), address(&router.search_tools));
    assert_eq!(sync.runtime_overrides.user_url_validation(), None);
    let runtime = Arc::clone(&sync.overlay.lock().await.runtime);
    runtime.apply(RuntimeEffect::UserUrlValidation(true));
    assert_eq!(sync.runtime_overrides.user_url_validation(), Some(true));
    handoff.stop().await;
}

fn custom_route(pass_through: &PassThroughState) -> (bool, Vec<Option<String>>) {
    let methods = BTreeSet::from(["GET".to_owned()]);
    let table = pass_through
        .routes
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let found = table.table.is_path_registered("/custom-route", &methods);
    let stored = table
        .endpoints
        .values()
        .filter(|params| params.target == "https://example.test")
        .map(|params| params.config_file_path.clone())
        .collect();
    drop(table);
    (found, stored)
}

#[tokio::test]
async fn handoff_sync_pass_through() {
    let folder = tempfile::tempdir().unwrap();
    let path = config_file(&folder, ROUTE_CONFIG);
    let environment = [
        ("CONFIG_FILE_PATH", path.as_str()),
        ("DEFAULT_VERTEXAI_PROJECT", "env-project"),
        ("DEFAULT_VERTEXAI_LOCATION", "europe-west1"),
    ];
    let with_file = HandoffSetup {
        environment: &environment,
        ..PLAIN
    };
    let handoff = start_handoff(with_file).await;
    let pass_through = &handoff.started().config_sync.pass_through;
    let (default, provider) = {
        let credentials = pass_through
            .credentials
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let vertex = credentials.default_vertex_config.clone().unwrap();
        (vertex, (credentials.resolve_provider)("gpt-4o", None))
    };
    assert_eq!(default.vertex_project.as_deref(), Some("env-project"));
    assert_eq!(default.vertex_location.as_deref(), Some("europe-west1"));
    assert_eq!(provider.as_deref(), Some("openai"));
    let (registered, file_paths) = custom_route(pass_through);
    assert!(registered);
    assert_eq!(file_paths, vec![Some(path)]);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_sync_bad_file_route_stops_startup() {
    let folder = tempfile::tempdir().unwrap();
    let path = config_file(&folder, PATHLESS_ROUTE_CONFIG);
    let environment = [("CONFIG_FILE_PATH", path.as_str())];
    let with_file = HandoffSetup {
        environment: &environment,
        ..PLAIN
    };
    let handoff = start_handoff(with_file).await;
    let refused = handoff.startup.as_ref().err();
    assert!(matches!(
        refused,
        Some(LifespanError::Step(StepError {
            step: "pass_through_endpoints",
            ..
        }))
    ));
    handoff.close().await;
}

struct RowsFixture {
    values: SyncValues,
    parts: Resolved,
    loaded: LoadedNonLlm,
    prompts: Prompts,
    logging: Arc<ProxyLogging>,
    handle: DatabaseHandle,
    read: ConfigRead,
}

async fn rows_fixture(path: String) -> RowsFixture {
    let config = config_from(BASE_CONFIG);
    let clock: Clock = Arc::new(|| 0.0_f64);
    let param_cache = config.sections.config_param_cache;
    let values = sync_values(&config.general_settings, param_cache, clock).unwrap();
    let parts = resolved(&config, BTreeMap::new());
    let loaded = non_llm::load(&config, None, &parts).await.unwrap();
    let callbacks = Arc::new(AsyncRwLock::new(CallbackRegistry::new(8_usize)));
    let prompts = load_prompts(&config, None, callbacks).await.unwrap();
    let logging = test_proxy_logging().unwrap().logging;
    let handle = DatabaseHandle {
        store: Arc::new(PostgresStore { pool: None }),
        availability: Arc::new(Availability::default()),
        reconnect: None,
    };
    let read = ConfigRead {
        file: parse_config_file(Path::new(&path), BASE_CONFIG).unwrap(),
        source: ConfigSource {
            config_file_path: Some(Path::new(&path).to_path_buf()),
            bucket_reader: None,
        },
        config_file_path: Some(path),
    };
    RowsFixture {
        values,
        parts,
        loaded,
        prompts,
        logging,
        handle,
        read,
    }
}

#[rstest]
#[case::with_a_database(true)]
#[case::without_a_database(false)]
#[tokio::test]
async fn handoff_sync_rows_follow_db(#[case] with_database: bool) {
    let folder = tempfile::tempdir().unwrap();
    let path = config_file(&folder, BASE_CONFIG);
    let fixture = rows_fixture(path).await;
    let lock = ModelReconcileLock::default();
    let sync = build_sync(SyncInputs {
        overlay: FileOverlay {
            values: &fixture.values,
            read: fixture.read,
            store_model_in_db: true,
            secrets: &fixture.parts.secrets,
            logging: &fixture.logging,
            environment: &fixture.parts.environment,
            database: with_database.then_some(&fixture.handle),
        },
        pass_through: fixture.loaded.pass_through,
        agents: &fixture.loaded.agents,
        prompts: fixture.prompts,
        search_tools: None,
        reconcile_lock: &lock,
    })
    .await
    .unwrap();
    let reload = sync.config_overlay.reload_config().await;
    if with_database {
        assert_eq!(
            reload.err(),
            Some(ConfigOverlayPortError::DatabaseUnavailable)
        );
    } else {
        reload.unwrap();
    }
}
