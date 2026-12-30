#![cfg(test)]

mod publication;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::header::{ALLOW, AUTHORIZATION, CONTENT_TYPE};
use axum::http::{Method, Request, StatusCode};
use betterlite_auth::agent_policy::AgentResponse as PolicyAgent;
use betterlite_auth::agent_registry::AgentRegistryApi as _;
use betterlite_auth::identity::FailureCode;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::includes::{ConfigMap, MAX_CONFIG_BYTES};
use betterlite_config::sections::settings::{DbRow, JsonValue, Section, SettingsStore};
use betterlite_config::types::Config;
use betterlite_core::agents::json::AgentJson;
use betterlite_core::agents::{AgentKillSwitchAuth, AgentKillSwitchMethod};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_server_base::auth_context::testing::master_caller;
use betterlite_server_base::management_admins::scope::AdminCaller;
use betterlite_server_base::management_rbac::guard::AdminPrivileges as _;
use betterlite_server_mcp::agent_endpoints::admin_actions::ports::AgentRowLookup as _;
use betterlite_server_mcp::agent_endpoints::admin_actions::ports::PortFailure;
use betterlite_server_mcp::agent_endpoints::admin_actions::ports::PublicGroupConfigWriter as _;
use betterlite_server_mcp::agent_endpoints::admin_actions::ports::PublicGroupStore as _;
use betterlite_server_mcp::agent_endpoints::agent_reads::AgentListSettings as _;
use betterlite_server_mcp::agent_endpoints::agent_reads::postgres::PgAgentReads;
use betterlite_server_mcp::agent_endpoints::identity_admin::routes::IdentityStatusReads as _;
use betterlite_server_mcp::agent_endpoints::search::AgentEmbedders as _;
use betterlite_server_mcp::proxy_config_state::error::ConfigStateError;
use betterlite_server_mcp::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_ops::callback_config::ports::ConfigSaver;
use betterlite_server_ops::config_fields::ports::object_entries;
use betterlite_server_ops::config_overlay_port::{ConfigOverlayPort, ConfigOverlayPortError};
use betterlite_server_ops::signup_defaults_routes::state::SettingsSource as _;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tempfile::tempdir;
use tokio::fs;
use tokio::sync::Mutex as AsyncMutex;
use tokio_postgres::NoTls;
use tower::ServiceExt as _;

use super::ActivityPrivileges;
use super::embedder::InferenceAgentEmbedders;
use super::group_writer::{GroupWriteError, SettingsGroupWriter, checked_yaml, database_edit};
use super::public_groups::{PublicAgentGroups, ServerAgentListSettings};
use super::settings::{identity_settings, jwt_agent_settings};
use super::stores::{DatabaseAgentRows, StoreIdentityStatus};
use crate::app::inference::router_calls::embedder::router_embedder;
use crate::proxy_logging::ports::ProxyHooks;
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::proxy_logging::testing::RecordingProxyHooks;
use crate::routes::agent_daily_activity::resolver;
use crate::routes::tests::{executor_and_shared, router, state_for, state_over};
use crate::state::ServerState;

const JWT_CONFIG: &str = "general_settings:\n  enable_jwt_auth: true\n  litellm_jwtauth:\n    agent_id_jwt_field: agent\n    issuers:\n      - issuer: https://login.example/tenant/v2.0\n        audience: api://agents\n      - issuer: https://other.example\n        disable_audience_validation: true\n";
const FIELD_ONLY: &str = "general_settings:\n  litellm_jwtauth:\n    agent_id_jwt_field: agent\n";
const SWITCH_ONLY: &str = "general_settings:\n  enable_jwt_auth: true\n";
const GROUPS_CONFIG: &str =
    "litellm_settings:\n  public_agent_groups: [research]\n  agent_search_embedding_model: embed\n";
const EMBED_CONFIG: &str = "model_list:\n  - model_name: embed\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_base: http://127.0.0.1:1/v1\n      api_key: deployment-key\nrouter_settings:\n  num_retries: 0\n";

fn config(source: &str, environment: &[(&str, &str)]) -> Config {
    let lookup = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    ConfigLoader { lookup }.load(source).unwrap()
}

fn names(groups: &[&str]) -> Vec<String> {
    groups.iter().map(|group| (*group).to_owned()).collect()
}

fn seeded(loaded: &Config) -> PublicAgentGroups {
    PublicAgentGroups {
        current: Arc::new(RwLock::new(
            loaded.sections.agent_routes.public_agent_groups.clone(),
        )),
    }
}

fn embedders(state: &Arc<ServerState>) -> InferenceAgentEmbedders {
    InferenceAgentEmbedders {
        router: Arc::clone(&state.shared.router),
        embedder: router_embedder(state).unwrap(),
    }
}

#[test]
fn identity_settings_read_the_jwt_sections_and_the_four_variables() {
    let loaded = config(
        JWT_CONFIG,
        &[
            ("JWT_ISSUER", "https://issuer.example"),
            ("JWT_AUDIENCE", "api://gateway"),
            ("MICROSOFT_TENANT", "tenant-1"),
            ("MICROSOFT_CLIENT_ID", "client-1"),
        ],
    );
    let settings = identity_settings(&loaded);
    assert!(settings.enable_jwt_auth);
    let issuers: Vec<&str> = settings
        .issuers
        .iter()
        .map(|entry| entry.issuer.as_str())
        .collect();
    assert_eq!(
        issuers,
        ["https://login.example/tenant/v2.0", "https://other.example"]
    );
    assert_eq!(
        settings.jwt_issuer.as_deref(),
        Some("https://issuer.example")
    );
    assert_eq!(settings.jwt_audience.as_deref(), Some("api://gateway"));
    assert_eq!(settings.microsoft_tenant.as_deref(), Some("tenant-1"));
    assert_eq!(settings.microsoft_client_id.as_deref(), Some("client-1"));
}

#[test]
fn identity_settings_default_to_off_with_nothing_set() {
    let settings = identity_settings(&config("", &[]));
    assert!(!settings.enable_jwt_auth);
    assert!(settings.issuers.is_empty());
    assert_eq!(settings.jwt_issuer, None);
    assert_eq!(settings.jwt_audience, None);
    assert_eq!(settings.microsoft_tenant, None);
    assert_eq!(settings.microsoft_client_id, None);
}

#[test]
fn identity_settings_keep_empty_variables_as_given() {
    let loaded = config(
        "",
        &[
            ("JWT_ISSUER", ""),
            ("JWT_AUDIENCE", ""),
            ("MICROSOFT_TENANT", ""),
            ("MICROSOFT_CLIENT_ID", ""),
        ],
    );
    let settings = identity_settings(&loaded);
    assert_eq!(settings.jwt_issuer.as_deref(), Some(""));
    assert_eq!(settings.jwt_audience.as_deref(), Some(""));
    assert_eq!(settings.microsoft_tenant.as_deref(), Some(""));
    assert_eq!(settings.microsoft_client_id.as_deref(), Some(""));
}

#[test]
fn identity_settings_keep_issuers_while_the_switch_is_off() {
    let loaded = config(
        "general_settings:\n  litellm_jwtauth:\n    issuers:\n      - issuer: https://login.example\n        audience: api://agents\n",
        &[],
    );
    let settings = identity_settings(&loaded);
    assert!(!settings.enable_jwt_auth);
    assert_eq!(settings.issuers.len(), 1);
}

#[rstest]
#[case::nothing_set("", [false, false])]
#[case::switch_only(SWITCH_ONLY, [true, false])]
#[case::field_only(FIELD_ONLY, [false, true])]
#[case::both(JWT_CONFIG, [true, true])]
fn jwt_agent_settings_read_the_switch_and_the_agent_field(
    #[case] source: &str,
    #[case] expected: [bool; 2],
) {
    let settings = jwt_agent_settings(&config(source, &[]));
    assert_eq!([settings.enabled, settings.agent_id_field_set], expected);
}

#[test]
fn a_make_public_write_is_seen_by_the_next_list_read() {
    let loaded = config(GROUPS_CONFIG, &[]);
    let groups = seeded(&loaded);
    let list = ServerAgentListSettings {
        groups: groups.clone(),
        jwt: jwt_agent_settings(&loaded),
        search: loaded.sections.agent_search.clone(),
    };
    assert_eq!(list.public_agent_groups(), Some(names(&["research"])));
    groups.set_groups(vec![String::from("research"), String::from("agent-2")]);
    assert_eq!(
        list.public_agent_groups(),
        Some(names(&["research", "agent-2"]))
    );
    assert_eq!(groups.groups(), Some(names(&["research", "agent-2"])));
}

#[test]
fn the_holder_starts_unset_without_configured_groups() {
    let groups = seeded(&config("", &[]));
    assert_eq!(groups.groups(), None);
    groups.set_groups(Vec::new());
    assert_eq!(groups.groups(), Some(Vec::new()));
}

#[test]
fn the_list_settings_answer_the_values_read_at_mount() {
    let loaded = config(&format!("{GROUPS_CONFIG}{JWT_CONFIG}"), &[]);
    let list = ServerAgentListSettings {
        groups: seeded(&loaded),
        jwt: jwt_agent_settings(&loaded),
        search: loaded.sections.agent_search.clone(),
    };
    let jwt = list.jwt_agent_settings();
    assert!(jwt.enabled);
    assert!(jwt.agent_id_field_set);
    assert_eq!(
        list.search_settings().embedding_model.as_deref(),
        Some("embed")
    );
}

#[tokio::test]
async fn without_a_router_there_is_no_embedder() {
    let state = state_for(&config(EMBED_CONFIG, &[]));
    assert!(state.shared.router.get().is_none());
    let found = embedders(&state).embedder_for("embed", &master_caller());
    assert!(found.is_none());
}

#[tokio::test]
async fn with_a_router_the_embedder_runs_the_router_embedder() {
    let state = state_for(&config(EMBED_CONFIG, &[]));
    let installed = state
        .shared
        .router
        .install_from_config(&state.config, false, RouterConstruction::default())
        .unwrap();
    assert!(installed);
    let hooks = Arc::new(RecordingProxyHooks::default());
    let shared_hooks = Arc::clone(&hooks);
    let recorded: Arc<dyn ProxyHooks> = shared_hooks;
    install_hooks_service(&state.shared.proxy_logging, recorded);
    let embedder = embedders(&state)
        .embedder_for("embed", &master_caller())
        .unwrap();
    let texts = [String::from("find a research agent")];
    // the router has no aembedding executor yet, so the pre-call hook is what shows the call reached router_embedder
    embedder.embed(&texts).await.unwrap_err();
    assert_eq!(hooks.calls().pre_calls, 1);
}

const MASTER: &str = "general_settings:\n  master_key: sk-master\n";
const PUBLIC_AGENT: &str = "litellm_settings:\n  public_agent_groups: [agent-1]\n";
const POLICY_AGENT: &str =
    r#"{"agent_id":"agent-1","agent_name":"Agent One","agent_card_params":{}}"#;
const STOPPABLE: &str = r#"{"agent_name":"stoppable","agent_card_params":{"protocolVersion":"1.0","name":"stoppable","description":"Can be stopped","url":"","version":"1.0.0","defaultInputModes":["text"],"defaultOutputModes":["text"],"capabilities":{"streaming":false},"skills":[]},"kill_switch":{"url":"http://127.0.0.1:9/stop","method":"DELETE","headers":{"x-api-secret":"sk-header-secret"},"query_params":{"key":"sk-query-secret"},"auth":{"type":"bearer","token":"sk-kill-secret"}}}"#;
const PLAIN: &str = r#"{"agent_name":"plain","agent_card_params":{"protocolVersion":"1.0","name":"plain","description":"Has no kill switch","url":"","version":"1.0.0","defaultInputModes":["text"],"defaultOutputModes":["text"],"capabilities":{"streaming":false},"skills":[]}}"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn database() -> (PostgresFixture, Pool) {
    let url = Environment::parse_from(["agents-api"])
        .url
        .map(SecretString::from);
    let statements = catalog_statements(&PACKAGED_CATALOGS).unwrap();
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    let options = fixture.options.url.expose_secret().parse().unwrap();
    let pool = Pool::builder(Manager::new(options, NoTls))
        .max_size(2)
        .build()
        .unwrap();
    (fixture, pool)
}

// a state whose registry holds agent-1, as boot loads a config.yaml agent
fn gateway_state(settings: &str, pool: Option<Pool>) -> Arc<ServerState> {
    let loaded = config(&format!("{MASTER}{settings}"), &[]);
    let stores = pool.map(|connection| {
        RoutedStores::writer_only(Arc::new(PostgresStore {
            pool: Some(connection),
        }))
    });
    let state = state_over(&loaded, stores);
    let agent: PolicyAgent = serde_json::from_str(POLICY_AGENT).unwrap();
    state.shared.agents.registry.register_agent(agent);
    state
}

// the booted keyed and public routes over that state
fn gateway(settings: &str, pool: Option<Pool>) -> Router {
    router(gateway_state(settings, pool), Router::new(), Router::new())
}

async fn call(
    application: &Router,
    method: Method,
    path: &str,
    body: Option<&str>,
) -> (StatusCode, AgentJson) {
    let builder = Request::builder()
        .method(method)
        .uri(path)
        .header(AUTHORIZATION, "Bearer sk-master")
        .header(CONTENT_TYPE, "application/json");
    let request = builder
        .body(body.map_or_else(Body::empty, |text| Body::from(text.to_owned())))
        .unwrap();
    let response = application.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 65_536_usize).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn anonymous(application: &Router, path: &str) -> StatusCode {
    let request = Request::get(path).body(Body::empty()).unwrap();
    application.clone().oneshot(request).await.unwrap().status()
}

#[tokio::test]
async fn the_status_read_without_a_database_is_policy_unavailable() {
    let status = StoreIdentityStatus { store: None };
    let failure = status.agent("agent-1").await.unwrap_err();
    assert_eq!(failure.code, FailureCode::PolicyUnavailable);
    assert_eq!(failure.message, "Agent policy could not be loaded");
}

#[tokio::test]
async fn the_mounted_identity_routes_answer_for_the_master_key() {
    let application = gateway("", None);
    let providers_path = "/v1/agents/identity/providers";
    let (providers, issuers) = call(&application, Method::GET, providers_path, None).await;
    assert_eq!(providers, StatusCode::OK);
    assert_eq!(issuers, AgentJson::Array(Vec::new()));
    let status_path = "/v1/agents/agent-1/identity";
    let (status, body) = call(&application, Method::GET, status_path, None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["detail"], "Agent policy could not be loaded");
}

#[rstest]
#[case::providers("/v1/agents/identity/providers")]
#[case::list_with_a_bad_top_k("/v1/agents?top_k=0")]
#[case::lookup("/v1/agents/agent-1")]
#[tokio::test]
async fn the_auth_layers_refuse_a_call_without_a_key(#[case] path: &str) {
    assert_eq!(
        anonymous(&gateway("", None), path).await,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn the_public_fields_route_needs_no_key() {
    assert_eq!(
        anonymous(&gateway("", None), "/public/agents/fields").await,
        StatusCode::OK
    );
}

#[rstest]
#[case::configured(PUBLIC_AGENT, true)]
#[case::unset("", false)]
#[tokio::test]
async fn the_list_marks_the_configured_public_groups(#[case] settings: &str, #[case] public: bool) {
    let application = gateway(settings, None);
    let (status, agents) = call(&application, Method::GET, "/v1/agents", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(agents[0]["agent_id"], "agent-1");
    assert_eq!(agents[0]["litellm_params"]["is_public"], public);
}

#[rstest]
#[case::delete(Method::DELETE, "/v1/agents/agent-1", None)]
#[case::create(
    Method::POST,
    "/v1/agents",
    Some(r#"{"agent_name":"two","agent_card_params":{}}"#)
)]
#[case::bulk_public(
    Method::POST,
    "/v1/agents/make_public",
    Some(r#"{"agent_ids":["agent-1"]}"#)
)]
#[case::single_public(Method::POST, "/v1/agents/agent-1/make_public", None)]
#[tokio::test]
async fn the_write_and_public_routes_need_a_database(
    #[case] method: Method,
    #[case] path: &str,
    #[case] body: Option<&str>,
) {
    let (status, _answer) = call(&gateway("", None), method, path, body).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn the_kill_switch_falls_back_to_the_registry_without_a_database() {
    let path = "/v1/agents/agent-1/kill_switch";
    let (status, body) = call(&gateway("", None), Method::POST, path, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body["detail"],
        "Agent with ID agent-1 has no kill_switch configured"
    );
}

#[tokio::test]
async fn a_make_public_call_is_seen_by_the_next_list() {
    let (fixture, pool) = database().await;
    let folder = tempdir().unwrap();
    let file = folder.path().join("proxy.yaml");
    fs::write(&file, MASTER).await.unwrap();
    let state = gateway_state("", Some(pool.clone()));
    // a database without store_model_in_db: LiteLLM rewrites the config file, and so does betterlite
    point_config(&state, file.clone(), false).await;
    let application = router(Arc::clone(&state), Router::new(), Router::new());
    let (listed, before) = call(&application, Method::GET, "/v1/agents", None).await;
    assert_eq!(listed, StatusCode::OK);
    assert_eq!(before[0]["litellm_params"]["is_public"], false);
    let path = "/v1/agents/agent-1/make_public";
    let (made, answer) = call(&application, Method::POST, path, None).await;
    assert_eq!(made, StatusCode::OK);
    assert_eq!(answer["public_agent_groups"][0], "agent-1");
    let (_status, after) = call(&application, Method::GET, "/v1/agents", None).await;
    assert_eq!(after[0]["litellm_params"]["is_public"], true);
    let (again, refused) = call(&application, Method::POST, path, None).await;
    assert_eq!(again, StatusCode::BAD_REQUEST);
    assert_eq!(
        refused["detail"],
        "Agent with name Agent One already in public agent groups"
    );
    let saved = config(&fs::read_to_string(&file).await.unwrap(), &[]);
    assert_eq!(
        saved.sections.agent_routes.public_agent_groups,
        Some(names(&["agent-1"]))
    );
    drop(application);
    drop(state);
    pool.close();
    fixture.close_async().await.unwrap();
}

const FILE_CONFIG: &str = "general_settings:\n  master_key: os.environ/PROXY_KEY\nlitellm_settings:\n  drop_params: true\n";

fn writer_over(state: &Arc<ServerState>) -> SettingsGroupWriter {
    SettingsGroupWriter {
        policy: Arc::clone(&state.settings.policy),
        turns: Arc::default(),
    }
}

// the live proxy config the writer and the config saver both read, pointed at a file and with storage set
async fn point_config(state: &Arc<ServerState>, path: PathBuf, storage: bool) {
    let mut live = state.settings.policy.store.state.config.lock().await;
    live.config_file_path = path;
    live.store_model_in_db = storage;
}

fn write_error(failure: &PortFailure) -> &GroupWriteError {
    failure.source.downcast_ref::<GroupWriteError>().unwrap()
}

#[tokio::test]
async fn without_store_model_in_db_the_groups_are_written_to_the_config_file() {
    let folder = tempdir().unwrap();
    let path = folder.path().join("proxy.yaml");
    fs::write(&path, FILE_CONFIG).await.unwrap();
    let state = state_for(&config(MASTER, &[]));
    point_config(&state, path.clone(), false).await;
    let groups = names(&["agent-1"]);
    writer_over(&state)
        .save_public_groups(&groups)
        .await
        .unwrap();
    let written = fs::read_to_string(&path).await.unwrap();
    assert!(written.contains("os.environ/PROXY_KEY"));
    let reloaded = config(&written, &[("PROXY_KEY", "sk-file")]);
    assert_eq!(
        reloaded.sections.agent_routes.public_agent_groups,
        Some(groups)
    );
    assert_eq!(
        reloaded
            .general_settings
            .master_key
            .as_ref()
            .map(|key| key.expose_secret().to_owned()),
        Some(String::from("sk-file"))
    );
}

#[tokio::test]
async fn a_config_file_that_cannot_be_read_fails_the_save() {
    let folder = tempdir().unwrap();
    let state = state_for(&config(MASTER, &[]));
    point_config(&state, folder.path().join("missing.yaml"), false).await;
    let writer = writer_over(&state);
    let missing = writer
        .save_public_groups(&names(&["agent-1"]))
        .await
        .unwrap_err();
    let refusal = missing.source.downcast_ref::<ConfigStateError>();
    assert!(matches!(
        refusal,
        Some(ConfigStateError::WriteConfigFile { .. })
    ));
    let root = folder.path().join("proxy.yaml");
    fs::write(&root, "include: [absent.yaml]\n").await.unwrap();
    point_config(&state, root, false).await;
    let unread = writer
        .save_public_groups(&names(&["agent-1"]))
        .await
        .unwrap_err();
    assert!(matches!(write_error(&unread), GroupWriteError::Read(_)));
}

#[tokio::test]
async fn a_settings_save_between_the_edit_and_the_save_survives() {
    let (fixture, pool) = database().await;
    let state = gateway_state("", Some(pool.clone()));
    point_config(&state, PathBuf::from("proxy.yaml"), true).await;
    let policy = state.settings.policy.as_ref();
    let staged = policy.store.state.config.settings_snapshot().await;
    let loaded = ConfigWithBaseline::from_values(staged.snapshot());
    let edit = database_edit(loaded, &names(&["agent-1"])).unwrap();
    let other = serde_json::from_str(r#"{"litellm_settings":{"drop_params":true}}"#).unwrap();
    ConfigSaver::save_config(policy, ConfigWithBaseline::from_values(other))
        .await
        .unwrap();
    ConfigSaver::save_config(policy, edit).await.unwrap();
    let live = policy.store.state.config.lock().await.snapshot();
    assert_eq!(live["litellm_settings"]["drop_params"], true);
    assert_eq!(
        live["litellm_settings"]["public_agent_groups"][0],
        "agent-1"
    );
    drop(state);
    pool.close();
    fixture.close_async().await.unwrap();
}

const OWNED_LIST: &str = r#"{"public_agent_groups":["agent-1"]}"#;
// a file value the routes' ["agent-1"] differs from, so the save changes a key the file owns
const OTHER_OWNED_LIST: &str = r#"{"public_agent_groups":["agent-9"]}"#;

// a reload that finds what the YAML file and the database hold now, as get_config does after either changed
struct ReloadedOwnership {
    live: Arc<AsyncMutex<ProxyConfigState>>,
    yaml: ConfigMap,
    general: ConfigMap,
    stored: ConfigMap,
}

#[async_trait]
impl ConfigOverlayPort for ReloadedOwnership {
    async fn reload_config(&self) -> Result<ConfigWithBaseline, ConfigOverlayPortError> {
        let mut live = self.live.lock().await;
        let mut settings = SettingsStore::from(Section::LitellmSettings);
        settings.load_yaml(self.yaml.clone());
        let stored = object_entries(self.stored.get("litellm_settings")).unwrap();
        settings.apply_db_row(DbRow::from(Section::LitellmSettings), stored);
        live.litellm_settings = settings;
        let mut general = SettingsStore::from(Section::GeneralSettings);
        general.load_yaml(self.general.clone());
        live.general_settings = general;
        let mut values = live.snapshot();
        values.extend(self.stored.clone());
        Ok(ConfigWithBaseline::with_baseline(values.clone(), values))
    }

    async fn serve_pass_through_endpoints(
        &self,
        _db_endpoints: &[JsonValue],
    ) -> Result<(), ConfigOverlayPortError> {
        Ok(())
    }
}

// what one reload finds: the litellm_settings and general_settings the YAML file sets and the values the database holds
struct Reload<'text> {
    yaml: &'text str,
    general: &'text str,
    stored: &'text str,
}

const OWNED_ONLY: Reload<'static> = Reload {
    yaml: OWNED_LIST,
    general: "{}",
    stored: "{}",
};

// a database-backed state with store_model_in_db on whose reload reads this YAML ownership
async fn reloading_state(pool: Pool, reload: Reload<'_>) -> Arc<ServerState> {
    let loaded = config(MASTER, &[]);
    let stores = RoutedStores::writer_only(Arc::new(PostgresStore { pool: Some(pool) }));
    let (executor, mut shared) = executor_and_shared(&loaded, BTreeMap::new(), Some(stores));
    let overlay = ReloadedOwnership {
        live: Arc::clone(&shared.config_sync.live_config),
        yaml: serde_json::from_str(reload.yaml).unwrap(),
        general: serde_json::from_str(reload.general).unwrap(),
        stored: serde_json::from_str(reload.stored).unwrap(),
    };
    Arc::get_mut(&mut shared.general_settings).unwrap().overlay = Arc::new(overlay);
    let state = Arc::new(ServerState::new(
        &loaded,
        Arc::new(executor),
        Arc::new(shared),
    ));
    point_config(&state, PathBuf::from("proxy.yaml"), true).await;
    state
}

#[tokio::test]
async fn ownership_the_file_gains_after_startup_refuses_the_database_save() {
    let (fixture, pool) = database().await;
    let state = reloading_state(pool.clone(), OWNED_ONLY).await;
    let failure = writer_over(&state)
        .save_public_groups(&names(&["agent-1", "agent-2"]))
        .await
        .unwrap_err();
    // the port carries the ConfigStateError itself, so B4786's error mapping can downcast to it
    let refusal = failure.source.downcast_ref::<ConfigStateError>();
    let Some(ConfigStateError::ConfigOwned(detail)) = refusal else {
        panic!("expected a config-owned refusal");
    };
    assert_eq!(detail.keys, names(&["public_agent_groups"]));
    drop(state);
    pool.close();
    fixture.close_async().await.unwrap();
}

// make_public re-raises save_config's HTTPException, so both mounted routes answer the structured 400
#[rstest]
#[case::single("/v1/agents/agent-1/make_public", None)]
#[case::bulk("/v1/agents/make_public", Some(r#"{"agent_ids":["agent-1"]}"#))]
#[tokio::test]
async fn both_make_public_routes_answer_400_for_a_list_the_file_owns(
    #[case] path: &str,
    #[case] body: Option<&str>,
) {
    let (fixture, pool) = database().await;
    let other = Reload {
        yaml: OTHER_OWNED_LIST,
        ..OWNED_ONLY
    };
    let state = reloading_state(pool.clone(), other).await;
    let agent: PolicyAgent = serde_json::from_str(POLICY_AGENT).unwrap();
    state.shared.agents.registry.register_agent(agent);
    let application = router(Arc::clone(&state), Router::new(), Router::new());
    let (status, refused) = call(&application, Method::POST, path, body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(refused["detail"]["keys"][0], "public_agent_groups");
    assert_eq!(refused["detail"]["section"], "litellm_settings");
    drop(application);
    drop(state);
    pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn ownership_the_file_drops_after_startup_lets_the_database_save() {
    let (fixture, pool) = database().await;
    let dropped = Reload {
        yaml: "{}",
        ..OWNED_ONLY
    };
    let state = reloading_state(pool.clone(), dropped).await;
    let startup = serde_json::from_str(OWNED_LIST).unwrap();
    let live_config = &state.settings.policy.store.state.config;
    live_config.lock().await.litellm_settings.load_yaml(startup);
    writer_over(&state)
        .save_public_groups(&names(&["agent-1", "agent-2"]))
        .await
        .unwrap();
    let live = live_config.lock().await.snapshot();
    assert_eq!(
        live["litellm_settings"]["public_agent_groups"][1],
        "agent-2"
    );
    drop(state);
    pool.close();
    fixture.close_async().await.unwrap();
}

// LiteLLM's get_config refreshes the list from the database before the append, so another replica's agent stays public
#[tokio::test]
async fn a_single_make_public_joins_the_list_another_replica_saved() {
    let (fixture, pool) = database().await;
    let replica = Reload {
        yaml: "{}",
        general: "{}",
        stored: r#"{"litellm_settings":{"public_agent_groups":["agent-2"]}}"#,
    };
    let state = reloading_state(pool.clone(), replica).await;
    let agent: PolicyAgent = serde_json::from_str(POLICY_AGENT).unwrap();
    state.shared.agents.registry.register_agent(agent);
    let application = router(Arc::clone(&state), Router::new(), Router::new());
    let path = "/v1/agents/agent-1/make_public";
    let (status, made) = call(&application, Method::POST, path, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(made["public_agent_groups"][0], "agent-2");
    assert_eq!(made["public_agent_groups"][1], "agent-1");
    drop(application);
    drop(state);
    pool.close();
    fixture.close_async().await.unwrap();
}

// only a database row refreshes litellm.public_agent_groups, so an agent the file lists since startup is not public yet
#[tokio::test]
async fn an_agent_the_file_lists_after_startup_can_still_be_made_public() {
    let (fixture, pool) = database().await;
    let state = reloading_state(pool.clone(), OWNED_ONLY).await;
    let agent: PolicyAgent = serde_json::from_str(POLICY_AGENT).unwrap();
    state.shared.agents.registry.register_agent(agent);
    let application = router(Arc::clone(&state), Router::new(), Router::new());
    let path = "/v1/agents/agent-1/make_public";
    let (status, made) = call(&application, Method::POST, path, None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        made["public_agent_groups"],
        JsonValue::from(vec!["agent-1"])
    );
    drop(application);
    drop(state);
    pool.close();
    fixture.close_async().await.unwrap();
}

// save_config reads general_settings.store_model_in_db from the reloaded file, so a running flag still off never sends the save to the file
#[tokio::test]
async fn store_model_in_db_the_file_turns_on_after_startup_sends_the_save_to_the_database() {
    let (fixture, pool) = database().await;
    let folder = tempdir().unwrap();
    let path = folder.path().join("proxy.yaml");
    fs::write(&path, FILE_CONFIG).await.unwrap();
    let enabled = Reload {
        yaml: "{}",
        general: r#"{"store_model_in_db":true}"#,
        stored: "{}",
    };
    let state = reloading_state(pool.clone(), enabled).await;
    point_config(&state, path.clone(), false).await;
    writer_over(&state)
        .save_public_groups(&names(&["agent-1"]))
        .await
        .unwrap();
    assert_eq!(fs::read_to_string(&path).await.unwrap(), FILE_CONFIG);
    let live = state.settings.policy.store.state.config.lock().await;
    assert_eq!(
        live.snapshot()["litellm_settings"]["public_agent_groups"][0],
        "agent-1"
    );
    // the saved row reaches the live settings the next settings read resolves
    assert_eq!(
        live.litellm_settings.get("public_agent_groups"),
        Some(&JsonValue::from(vec!["agent-1"]))
    );
    drop(live);
    drop(state);
    pool.close();
    fixture.close_async().await.unwrap();
}

// a reload that leaves a settings section null saves it as an empty mapping, as LiteLLM's config dict does
#[tokio::test]
async fn a_null_settings_section_saves_as_an_empty_mapping() {
    let (fixture, pool) = database().await;
    let stored = r#"{"litellm_settings":null,"general_settings":null,"router_settings":null}"#;
    let nulls: ConfigMap = serde_json::from_str(stored).unwrap();
    let loaded = ConfigWithBaseline::with_baseline(nulls.clone(), nulls);
    let edit = database_edit(loaded, &names(&["agent-1"])).unwrap();
    let empty: JsonValue = serde_json::from_str("{}").unwrap();
    let baseline = edit.baseline.unwrap();
    assert_eq!(baseline["litellm_settings"], empty);
    assert_eq!(baseline["general_settings"], empty);
    assert_eq!(baseline["router_settings"], empty);
    assert_eq!(edit.values["general_settings"], empty);
    assert_eq!(edit.values["router_settings"], empty);
    // the same null sections through the route's writer: reload, edit, then the database save
    let cleared = Reload {
        yaml: "{}",
        general: "{}",
        stored,
    };
    let state = reloading_state(pool.clone(), cleared).await;
    writer_over(&state)
        .save_public_groups(&names(&["agent-1"]))
        .await
        .unwrap();
    let live = state
        .settings
        .policy
        .store
        .state
        .config
        .lock()
        .await
        .snapshot();
    assert_eq!(
        live["litellm_settings"]["public_agent_groups"][0],
        "agent-1"
    );
    drop(state);
    pool.close();
    fixture.close_async().await.unwrap();
}

fn padded(extra: usize) -> ConfigMap {
    let mut values = ConfigMap::new();
    values.insert("padding".to_owned(), JsonValue::String("x".to_owned()));
    let size = serde_saphyr::to_string(&values).unwrap().len();
    let fill = usize::try_from(MAX_CONFIG_BYTES)
        .unwrap()
        .checked_sub(size)
        .and_then(|room| room.checked_add(extra))
        .unwrap();
    let padding = format!("x{}", "x".repeat(fill));
    values.insert("padding".to_owned(), JsonValue::String(padding));
    values
}

#[test]
fn a_config_at_the_size_limit_is_written_and_one_byte_more_is_not() {
    let written = checked_yaml(&padded(0)).unwrap();
    assert_eq!(u64::try_from(written.len()).unwrap(), MAX_CONFIG_BYTES);
    let refused = checked_yaml(&padded(1)).unwrap_err();
    let over = MAX_CONFIG_BYTES.checked_add(1);
    assert!(matches!(refused, GroupWriteError::TooLarge { size } if Some(size) == over));
}

#[tokio::test]
async fn a_save_over_the_size_limit_keeps_the_file() {
    let folder = tempdir().unwrap();
    let path = folder.path().join("proxy.yaml");
    let mut source = b"environment_variables:\n  PADDING: ".to_vec();
    source.resize(usize::try_from(MAX_CONFIG_BYTES).unwrap(), b'x');
    fs::write(&path, &source).await.unwrap();
    let state = state_for(&config(MASTER, &[]));
    point_config(&state, path.clone(), false).await;
    let failure = writer_over(&state)
        .save_public_groups(&names(&["agent-1"]))
        .await
        .unwrap_err();
    assert!(matches!(
        write_error(&failure),
        GroupWriteError::TooLarge { .. }
    ));
    assert_eq!(fs::read(&path).await.unwrap(), source);
}

#[tokio::test]
async fn the_feature_gate_reads_the_daily_activity_admin_privileges() {
    let state = state_for(&config(MASTER, &[]));
    let users = state.jwt_team_authorization.agents.callers.users.as_ref();
    let privileges = ActivityPrivileges {
        resolver: resolver(&state, users),
    };
    let admin = AdminCaller {
        user_id: None,
        proxy_admin: true,
    };
    let member = AdminCaller {
        user_id: Some("member"),
        proxy_admin: false,
    };
    assert!(privileges.has_admin_privileges(&admin).await.unwrap());
    assert!(!privileges.has_admin_privileges(&member).await.unwrap());
}

#[tokio::test]
async fn the_row_lookup_reads_an_agent_the_api_created() {
    let (fixture, pool) = database().await;
    let application = gateway("", Some(pool.clone()));
    let (created, agent) = call(&application, Method::POST, "/v1/agents", Some(STOPPABLE)).await;
    assert_eq!(created, StatusCode::OK);
    let rows = rows_over(&pool);
    let found = rows
        .agent_row(agent["agent_id"].as_str().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.agent_name, "stoppable");
    let printed = format!("{found:?}");
    assert!(!printed.contains("sk-kill-secret"));
    assert!(!printed.contains("sk-header-secret"));
    assert!(!printed.contains("sk-query-secret"));
    let switch = found.kill_switch.unwrap();
    assert_eq!(switch.method, AgentKillSwitchMethod::Delete);
    let Some(AgentKillSwitchAuth::Bearer { token }) = switch.auth else {
        panic!("the row's bearer auth reaches the trigger");
    };
    assert_eq!(token.expose_secret(), "sk-kill-secret");
    assert!(rows.agent_row("not-an-agent").await.unwrap().is_none());
    drop(application);
    drop(rows);
    pool.close();
    fixture.close_async().await.unwrap();
}

// the row's null kill_switch column reads as none configured, so the trigger answers 400 from the database row
#[tokio::test]
async fn a_row_without_a_kill_switch_answers_400() {
    let (fixture, pool) = database().await;
    let application = gateway("", Some(pool.clone()));
    let (_created, agent) = call(&application, Method::POST, "/v1/agents", Some(PLAIN)).await;
    let agent_id = agent["agent_id"].as_str().unwrap().to_owned();
    let rows = rows_over(&pool);
    let found = rows.agent_row(&agent_id).await.unwrap().unwrap();
    assert!(found.kill_switch.is_none());
    let path = format!("/v1/agents/{agent_id}/kill_switch");
    let (refused, body) = call(&application, Method::POST, &path, None).await;
    assert_eq!(refused, StatusCode::BAD_REQUEST);
    let expected = format!("Agent with ID {agent_id} has no kill_switch configured");
    assert_eq!(body["detail"], expected.as_str());
    drop(application);
    drop(rows);
    pool.close();
    fixture.close_async().await.unwrap();
}

// the row wins over this replica's registry, so a registry switch never fires for an agent whose row has none
#[tokio::test]
async fn the_database_row_wins_over_the_registry_for_the_kill_switch() {
    let (fixture, pool) = database().await;
    let state = gateway_state("", Some(pool.clone()));
    let application = router(Arc::clone(&state), Router::new(), Router::new());
    let (_created, agent) = call(&application, Method::POST, "/v1/agents", Some(PLAIN)).await;
    let agent_id = agent["agent_id"].as_str().unwrap().to_owned();
    let registry = &state.shared.agents.registry;
    registry.deregister_agent("plain");
    let switched = format!(
        r#"{{"agent_id":"{agent_id}","agent_name":"plain","agent_card_params":{{}},"kill_switch":{{"url":"http://127.0.0.1:9/stop","method":"DELETE"}}}}"#
    );
    registry.register_agent(serde_json::from_str(&switched).unwrap());
    let path = format!("/v1/agents/{agent_id}/kill_switch");
    let (refused, body) = call(&application, Method::POST, &path, None).await;
    assert_eq!(refused, StatusCode::BAD_REQUEST);
    let expected = format!("Agent with ID {agent_id} has no kill_switch configured");
    assert_eq!(body["detail"], expected.as_str());
    drop(application);
    drop(state);
    pool.close();
    fixture.close_async().await.unwrap();
}

// FastAPI answers 405 with Allow: GET on the identity reads, HEAD included; make_public's 405 is in docs/deviations/B8647.yaml
#[rstest]
#[case::identity_providers_head(Method::HEAD, "/v1/agents/identity/providers", Some("GET"))]
#[case::identity_providers_post(Method::POST, "/v1/agents/identity/providers", Some("GET"))]
#[case::identity_status_head(Method::HEAD, "/v1/agents/agent-1/identity", Some("GET"))]
#[case::identity_status_delete(Method::DELETE, "/v1/agents/agent-1/identity", Some("GET"))]
#[case::bulk_make_public_read(Method::GET, "/v1/agents/make_public", None)]
#[case::bulk_make_public_delete(Method::DELETE, "/v1/agents/make_public", None)]
#[tokio::test]
async fn other_methods_on_the_literal_agent_paths_answer_405(
    #[case] method: Method,
    #[case] path: &str,
    #[case] allow: Option<&str>,
) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(AUTHORIZATION, "Bearer sk-master")
        .body(Body::empty())
        .unwrap();
    let response = gateway("", None).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    if let Some(expected) = allow {
        assert_eq!(response.headers()[ALLOW], expected);
    }
}

fn rows_over(pool: &Pool) -> DatabaseAgentRows {
    DatabaseAgentRows {
        reads: Arc::new(PgAgentReads {
            store: Some(Arc::new(PostgresStore {
                pool: Some(pool.clone()),
            })),
        }),
    }
}
