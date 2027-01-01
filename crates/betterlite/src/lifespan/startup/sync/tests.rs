#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::{Arc, PoisonError};

use betterlite_auth::agent_registry::AgentRegistryApi as _;
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_cache::disk::Clock;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_core::model_catalog_fetch::HttpFetch;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_mcp::registry::public_list::PublicMcpServers as _;
use betterlite_redis::redis_live_client::LiveClientFactory;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_server::proxy_logging::state::ProxyLogging;
use betterlite_server::proxy_logging::testing::proxy_logging as test_proxy_logging;
use betterlite_server::server::chat_setup::chat_executor;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_ops::config_overlay_port::ConfigOverlayPortError;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;
use betterlite_server_ops::periodic_reloads::sources::catalog_service;
use betterlite_server_ops::server_registries::PassThroughState;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::task::TaskTracker;

use super::super::loading::ConfigRead;
use super::super::non_llm;
use super::super::shared::Resolved;
use super::{FileOverlay, file_overlay};
use crate::db_config_overlay::source::{ConfigSource, parse_config_file};
use crate::db_config_overlay::state::RuntimeEffect;
use crate::deployment_sync::ports::DatabaseHandle;
use crate::lifespan::config_load::non_llm::LoadedNonLlm;
use crate::lifespan::error::{LifespanError, StepError};
use crate::lifespan::router_boot::tests::support::config_from;
use crate::lifespan::sync_wiring::values::{SyncValues, sync_values};
use crate::lifespan::tests::handoff_support::{Extra, HandoffSetup, PLAIN, address, start_handoff};

const BASE_CONFIG: &str = "general_settings:\n  master_key: sk-test\n";

const AGENT_CONFIG: &str = "general_settings:\n  master_key: sk-test\nagents:\n  - agent_name: alpha\n    agent_card_params:\n      model: gpt-4o\n";

const NON_LLM_CONFIG: &str = "general_settings:\n  master_key: sk-test\nagents:\n  - agent_name: alpha\n    agent_card_params:\n      model: gpt-4o\ndefault_vertex_config:\n  vertex_project: os.environ/VERTEX_PROJECT\n  vertex_location: us-central1\n";

const PASS_THROUGH_CONFIG: &str = "general_settings:\n  master_key: sk-test\n  pass_through_endpoints:\n    - path: /custom-route\n      target: https://example.test\ndefault_vertex_config:\n  vertex_project: file-project\n  vertex_location: us-central1\n";

const PATHLESS_ROUTE_CONFIG: &str = "general_settings:\n  master_key: sk-test\n  pass_through_endpoints:\n    - target: https://example.test\n";

fn resolved(config: &Config, environment: BTreeMap<String, String>) -> Resolved {
    let chat = chat_executor(config, &environment, StdRng::seed_from_u64(7_u64)).unwrap();
    let secrets = Arc::new(SecretLookup::environment_only());
    let client = &chat.client;
    let aws =
        AwsCredentialChain::from_environment(environment.clone(), client, Arc::clone(&secrets))
            .unwrap();
    // one cost map service over the executor's store, as resolve builds it
    let cost_map = catalog_service(
        &config.sections.catalog_source,
        Arc::clone(&chat.model_cost),
    );
    let fetch =
        Arc::new(HttpFetch::new(config.litellm_settings.proxy_trust, &environment).unwrap());
    let live_environment = Arc::new(AsyncMutex::new(environment.clone()));
    let live_secrets = LiveSecrets {
        lookup: Arc::clone(&secrets),
        environment: Arc::clone(&live_environment),
    };
    Resolved {
        secrets,
        environment: live_environment,
        live_secrets,
        references: environment,
        chat,
        legacy_providers: Arc::default(),
        redis_factory: Arc::new(LiveClientFactory::new(None)),
        aws,
        cost_map,
        fetch,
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
        config: AGENT_CONFIG,
        extras: &[Extra::Database],
        ..PLAIN
    };
    let handoff = start_handoff(with_database).await;
    let started = handoff.started();
    let registry = address(&started.agents);
    assert!(started.config_sync.object_sync.database.is_some());
    assert_eq!(handoff.pointer("grant_registry"), registry);
    assert_eq!(handoff.pointer("jwt_registry"), registry);
    assert_eq!(address(&started.config_sync.object_sync.agents), registry);
    assert!(started.agents.get_agent_by_name("alpha").is_some());
    let held = started.agents.get_agent_list(None).len();
    assert_eq!(held, 1);
    assert_eq!(handoff.pointer("grant_agent_count"), 1);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_sync_public_mcp_servers_share_the_store() {
    let handoff = start_handoff(PLAIN).await;
    let started = handoff.started();
    let overrides = &started.config_sync.shared.runtime_overrides;
    let servers = &started.mcp_registry.servers;
    assert!(servers.read().await.public_mcp_servers().is_empty());
    overrides.set("public_mcp_servers", JsonValue::from(vec!["docs"]));
    assert_eq!(servers.read().await.public_mcp_servers(), ["docs"]);
    let make_public = vec![String::from("github")];
    servers.write().await.set_public_mcp_servers(make_public);
    assert_eq!(
        overrides.get("public_mcp_servers"),
        Some(JsonValue::from(vec!["github"]))
    );
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_sync_non_llm_step_loads_the_configured_values() {
    let config = config_from(NON_LLM_CONFIG);
    let environment = BTreeMap::from([("VERTEX_PROJECT".to_owned(), "my-project".to_owned())]);
    let parts = resolved(&config, environment);
    let hooks = Arc::new(PythonHooks::new(None));
    let loaded = non_llm::load(
        &config,
        None,
        &parts,
        &hooks,
        (&TaskTracker::new(), &Arc::default()),
    )
    .await
    .unwrap();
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
    assert_eq!(sync.shared.runtime_overrides.user_url_validation(), None);
    let runtime = Arc::clone(&sync.overlay.lock().await.runtime);
    runtime.apply(RuntimeEffect::UserUrlValidation(true));
    assert_eq!(
        sync.shared.runtime_overrides.user_url_validation(),
        Some(true)
    );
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
    let path = config_file(&folder, PASS_THROUGH_CONFIG);
    let environment = [("CONFIG_FILE_PATH", path.as_str())];
    let with_file = HandoffSetup {
        environment: &environment,
        ..PLAIN
    };
    let handoff = start_handoff(with_file).await;
    let pass_through = &handoff.started().config_sync.shared.pass_through;
    let (default, provider) = {
        let credentials = pass_through
            .credentials
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        let vertex = credentials.default_vertex_config.clone().unwrap();
        (vertex, (credentials.resolve_provider)("gpt-4o", None))
    };
    assert_eq!(default.vertex_project.as_deref(), Some("file-project"));
    assert_eq!(default.vertex_location.as_deref(), Some("us-central1"));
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
    logging: Arc<ProxyLogging>,
    python_hooks: Arc<PythonHooks>,
    handle: DatabaseHandle,
    read: ConfigRead,
}

async fn rows_fixture(path: String) -> RowsFixture {
    let config = config_from(BASE_CONFIG);
    let clock: Clock = Arc::new(|| 0.0_f64);
    let param_cache = config.sections.config_param_cache;
    let values = sync_values(&config.general_settings, param_cache, clock).unwrap();
    let parts = resolved(&config, BTreeMap::new());
    let python_hooks = Arc::new(PythonHooks::new(None));
    let loaded = non_llm::load(
        &config,
        None,
        &parts,
        &python_hooks,
        (&TaskTracker::new(), &Arc::default()),
    )
    .await
    .unwrap();
    let logging = test_proxy_logging().unwrap().logging;
    let handle = DatabaseHandle {
        store: Arc::new(PostgresStore { pool: None }),
        reader: Arc::new(PostgresStore { pool: None }),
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
        logging,
        python_hooks,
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
    let feed = FileOverlay {
        values: &fixture.values,
        read: fixture.read,
        store_model_in_db: true,
        secrets: &fixture.parts.secrets,
        python_hooks: &fixture.python_hooks,
        logging: &fixture.logging,
        environment: &fixture.parts.environment,
        database: with_database.then_some(&fixture.handle),
    };
    let overrides = Arc::new(RuntimeOverrides::default());
    let overlay = file_overlay(feed, &fixture.loaded.pass_through, &overrides).unwrap();
    let reload = overlay.port.reload_config().await;
    if with_database {
        assert_eq!(
            reload.err(),
            Some(ConfigOverlayPortError::DatabaseUnavailable)
        );
    } else {
        reload.unwrap();
    }
}
