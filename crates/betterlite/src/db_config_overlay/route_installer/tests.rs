#![cfg(test)]
#![allow(
    clippy::too_many_lines,
    reason = "the subpath scenario registers a resolved header through the shared route table and checks every lookup"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::io::{self, Write};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::pass_through_registry::PassThroughRouteType;
use betterlite_config::sections::settings::{DbRow, JsonValue};
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_server::state::auth_request_policy::RunningSettings;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_ops::endpoints::passthrough_config_writes::initialize::InitializeError;
use betterlite_server_ops::server_registries::PassThroughState;
use betterlite_server_passthrough::pass_through_credentials::ProviderResolver;
use betterlite_server_passthrough::passthrough::route_registration::{
    PassThroughEndpoint, PassThroughRoutes, RouteRegistrationError,
    initialize_pass_through_endpoints,
};
use betterlite_vertex::credential_sources::sdk::{CredentialClock, SystemClock};
use betterlite_vertex::token_cache::error::CredentialCacheError;
use betterlite_vertex::token_cache::executor::{CredentialExecutor, LoadedCredential};
use betterlite_vertex::token_cache::record::CredentialSnapshot as VertexCredentialSnapshot;
use tokio::sync::Mutex as AsyncMutex;
use tracing::Level;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt::MakeWriter;

use super::{PassThroughLoad, RouteInstaller};
use crate::cleanup_schedule::changes::CleanupScheduleState;
use crate::config_boot::raw_secret_manager::RawSecretManager;
use crate::db_config_overlay::error::EndpointInstallError;
use crate::db_config_overlay::pass_through::PassThroughInstaller as _;
use crate::db_config_overlay::state::{OverlayState, RuntimeEffect, RuntimeSink};

struct NoCredentials;

impl CredentialExecutor for NoCredentials {
    fn load<'borrow>(
        &'borrow self,
        _credentials: Option<&'borrow ConfiguredCredentials>,
        _project: Option<&'borrow str>,
    ) -> Pin<
        Box<dyn Future<Output = Result<LoadedCredential, CredentialCacheError>> + Send + 'borrow>,
    > {
        Box::pin(async { Err(CredentialCacheError::MissingCredentials) })
    }

    fn refresh<'borrow>(
        &'borrow self,
        _credential: &'borrow VertexCredentialSnapshot,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<VertexCredentialSnapshot, CredentialCacheError>>
                + Send
                + 'borrow,
        >,
    > {
        Box::pin(async {
            Ok(VertexCredentialSnapshot {
                token: None,
                state: None,
                expires_at: None,
                expired: None,
                valid: None,
                quota_project_id: None,
                project_id: None,
            })
        })
    }
}

fn no_provider(_model: &str, _provider: Option<&str>) -> Option<String> {
    None
}

fn empty_state() -> Arc<PassThroughState> {
    let secrets = LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: environment_map(&[]),
    };
    let clock: Arc<dyn CredentialClock> = Arc::new(SystemClock);
    let executor: Arc<dyn CredentialExecutor> = Arc::new(NoCredentials);
    let resolver: ProviderResolver = Arc::new(no_provider);
    Arc::new(PassThroughState::new(
        clock,
        executor,
        resolver,
        CredentialSnapshot::default(),
        secrets,
    ))
}

fn environment_map(entries: &[(&str, &str)]) -> Arc<AsyncMutex<BTreeMap<String, String>>> {
    let map: BTreeMap<String, String> = entries
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect();
    Arc::new(AsyncMutex::new(map))
}

fn json(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap()
}

struct NoopRuntime;

impl RuntimeSink for NoopRuntime {
    fn apply(&self, _effect: RuntimeEffect) {}
}

fn overlay_with(
    startup: Vec<JsonValue>,
    stored: Option<JsonValue>,
) -> Arc<AsyncMutex<OverlayState>> {
    let mut config = ProxyConfigState::new(PathBuf::from("/etc/betterlite/config.yaml"), true);
    if let Some(endpoints) = stored {
        config.general_settings.apply_db_row(
            DbRow::GeneralSettings,
            BTreeMap::from([("pass_through_endpoints".to_owned(), endpoints)]),
        );
    }
    Arc::new(AsyncMutex::new(OverlayState {
        policy: Arc::new(RunningSettings::from(&config)),
        config: Arc::new(AsyncMutex::new(config)),
        secrets: RawSecretManager::new(
            SecretLookup::environment_only(),
            Arc::new(PythonHooks::new(None)),
        ),
        runtime: Arc::new(NoopRuntime),
        startup_pass_through: startup,
        warned_shadowed: BTreeSet::new(),
        cleanup: CleanupScheduleState::default(),
    }))
}

fn config_endpoint() -> PassThroughEndpoint {
    PassThroughEndpoint {
        id: Some("fileroute".to_owned()),
        path: Some("/file/echo".to_owned()),
        target: Some("https://config.example/file".to_owned()),
        headers: None,
        forward_headers: None,
        merge_query_params: None,
        default_query_params: None,
        include_subpath: None,
        auth: Some(Json::Bool(false)),
        methods: Some(vec!["POST".to_owned()]),
        cost_per_request: None,
        guardrails: None,
        timeout: None,
    }
}

fn default_methods() -> BTreeSet<String> {
    ["GET", "POST", "PUT", "DELETE", "PATCH"]
        .iter()
        .map(|method| (*method).to_owned())
        .collect()
}

#[derive(Clone, Default)]
pub(crate) struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    pub(crate) fn text(&self) -> String {
        let bytes = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        String::from_utf8(bytes).unwrap()
    }
}

impl Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for LogBuffer {
    type Writer = Self;

    fn make_writer(&self) -> Self::Writer {
        self.clone()
    }
}

pub(crate) fn capture_logs() -> (LogBuffer, DefaultGuard) {
    let buffer = LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(buffer.clone())
        .with_max_level(Level::TRACE)
        .without_time()
        .with_ansi(false)
        .finish();
    let guard = set_default(subscriber);
    (buffer, guard)
}

fn has_target(routes: &PassThroughRoutes, target: &str) -> bool {
    routes
        .endpoints
        .values()
        .any(|params| params.target == target)
}

fn assert_config_route(lib_routes: &PassThroughRoutes) {
    let config = lib_routes
        .endpoints
        .values()
        .find(|params| params.target == "https://config.example/file")
        .unwrap();
    assert_eq!(config.config_file_path.as_deref(), Some("/etc/config.yaml"));
}

fn assert_stored_route(routes: &PassThroughRoutes) {
    let methods = BTreeSet::from(["POST".to_owned()]);
    assert!(routes.table.is_path_registered("/db/echo", &methods));
    let subpath_path = concat!("/db/echo/", "{subpath:path}");
    assert!(routes.table.is_path_registered(subpath_path, &methods));
    assert!(routes.openai_routes.iter().any(|route| route == "/db/echo"));
    assert!(
        routes
            .openai_routes
            .iter()
            .any(|route| route == "/db/echo/*")
    );
    assert_eq!(routes.endpoints.len(), 2);
    assert_stored_metadata(routes);
}

fn assert_stored_metadata(routes: &PassThroughRoutes) {
    let params = routes.endpoints.values().next().unwrap();
    assert_eq!(params.target, "https://target.example/db");
    let header = params
        .custom_headers
        .as_ref()
        .unwrap()
        .get("Authorization")
        .unwrap();
    assert_eq!(header, &Json::Text("resolved-secret".to_owned()));
    let mut kinds: Vec<PassThroughRouteType> = routes
        .registry
        .registrations
        .iter()
        .map(|(_, metadata)| metadata.route_type)
        .collect();
    kinds.sort_by_key(|kind| *kind == PassThroughRouteType::Subpath);
    assert_eq!(
        kinds,
        vec![PassThroughRouteType::Exact, PassThroughRouteType::Subpath]
    );
    let metadata = &routes.registry.registrations[0].1;
    assert_eq!(metadata.endpoint_id, "dbroute");
    assert_eq!(metadata.auth, Some(true));
}

#[tokio::test]
async fn install_registers_a_stored_route_the_routes_handle_serves() {
    let state = empty_state();
    let environment = environment_map(&[("TARGET_TOKEN", "resolved-secret")]);
    let installer = RouteInstaller::new(
        Arc::clone(&state),
        SecretLookup::environment_only(),
        Arc::clone(&environment),
        Vec::new(),
    );
    let endpoints = [json(
        r#"{"id":"dbroute","path":"/db/echo","target":"https://target.example/db","headers":{"Authorization":"os.environ/TARGET_TOKEN"},"auth":true,"methods":["POST"],"include_subpath":true}"#,
    )];

    installer.install(&endpoints).await.unwrap();

    let routes = state.routes.lock().unwrap_or_else(PoisonError::into_inner);
    assert_stored_route(&routes);
}

#[tokio::test]
async fn install_preserves_config_routes_and_trims_stale_stored_routes() {
    let state = empty_state();
    let secrets = SecretLookup::environment_only();
    initialize_pass_through_endpoints(
        &state.routes,
        &[config_endpoint()],
        Some("/etc/config.yaml"),
        &secrets,
        &BTreeMap::new(),
    )
    .await
    .unwrap();
    let environment = environment_map(&[]);
    let config_entries = vec![json(
        r#"{"id":"fileroute","path":"/file/echo","target":"https://config.example/file","auth":false,"methods":["POST"]}"#,
    )];
    let installer = RouteInstaller::new(Arc::clone(&state), secrets, environment, config_entries);
    let endpoints = [json(
        r#"{"id":"dbroute","path":"/db/old","target":"https://target.example/old"}"#,
    )];

    installer.install(&endpoints).await.unwrap();
    {
        let routes = state.routes.lock().unwrap_or_else(PoisonError::into_inner);
        assert_config_route(&routes);
        assert!(has_target(&routes, "https://target.example/old"));
    };

    installer.install(&[]).await.unwrap();
    let routes = state.routes.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(routes.registry.registrations.len(), 1);
    assert_eq!(routes.endpoints.len(), 1);
    assert_config_route(&routes);
}

#[tokio::test]
async fn install_preserves_config_subpath_and_resolved_headers() {
    let state = empty_state();
    let secrets = SecretLookup::environment_only();
    let mut endpoint = config_endpoint();
    endpoint.include_subpath = Some(Json::Bool(true));
    endpoint.auth = Some(Json::Bool(true));
    endpoint.methods = Some(vec!["GET".to_owned(), "POST".to_owned()]);
    let mut headers = JsonObject::new();
    headers.insert(
        "Authorization".to_owned(),
        Json::Text("os.environ/CONFIG_TOKEN".to_owned()),
    );
    endpoint.headers = Some(headers);
    let first_env = BTreeMap::from([("CONFIG_TOKEN".to_owned(), "first-token".to_owned())]);
    initialize_pass_through_endpoints(
        &state.routes,
        &[endpoint],
        Some("/etc/config.yaml"),
        &secrets,
        &first_env,
    )
    .await
    .unwrap();
    let environment = environment_map(&[("CONFIG_TOKEN", "second-token")]);
    let config_entries = vec![json(
        r#"{"id":"fileroute","path":"/file/echo","target":"https://config.example/file","headers":{"Authorization":"os.environ/CONFIG_TOKEN"},"include_subpath":true,"auth":true,"methods":["GET","POST"]}"#,
    )];
    let installer = RouteInstaller::new(Arc::clone(&state), secrets, environment, config_entries);
    let stored = [json(
        r#"{"id":"dbroute","path":"/db/old","target":"https://target.example/old"}"#,
    )];

    installer.install(&stored).await.unwrap();

    let routes = state.routes.lock().unwrap_or_else(PoisonError::into_inner);
    let methods = BTreeSet::from(["GET".to_owned(), "POST".to_owned()]);
    assert!(routes.table.is_path_registered("/file/echo", &methods));
    let subpath_path = concat!("/file/echo/", "{subpath:path}");
    assert!(routes.table.is_path_registered(subpath_path, &methods));
    assert!(has_target(&routes, "https://target.example/old"));
    let config_keys = routes
        .endpoints
        .iter()
        .filter(|(_key, params)| params.config_file_path.as_deref() == Some("/etc/config.yaml"))
        .count();
    assert_eq!(config_keys, 2);
    let config_params = routes
        .endpoints
        .values()
        .find(|params| params.target == "https://config.example/file")
        .unwrap();
    let header = config_params
        .custom_headers
        .as_ref()
        .unwrap()
        .get("Authorization")
        .unwrap();
    assert_eq!(header, &Json::Text("second-token".to_owned()));
    let subpath = routes
        .registry
        .registrations
        .iter()
        .find(|(_key, metadata)| metadata.route_type == PassThroughRouteType::Subpath)
        .unwrap();
    assert_eq!(subpath.1.endpoint_id, "fileroute");
    assert_eq!(subpath.1.auth, Some(true));
    assert_eq!(subpath.1.methods, vec!["GET".to_owned(), "POST".to_owned()]);
    drop(routes);
}

#[tokio::test]
async fn install_keeps_config_origin_and_distinct_method_sets_after_database_collision() {
    let state = empty_state();
    let secrets = SecretLookup::environment_only();
    let mut get_route = config_endpoint();
    get_route.id = Some("shared".to_owned());
    get_route.path = Some("/shared".to_owned());
    get_route.target = Some("https://config.example/get".to_owned());
    get_route.methods = Some(vec!["GET".to_owned()]);
    let mut post_route = get_route.clone();
    post_route.target = Some("https://config.example/post".to_owned());
    post_route.methods = Some(vec!["POST".to_owned()]);
    initialize_pass_through_endpoints(
        &state.routes,
        &[get_route, post_route],
        Some("/etc/config.yaml"),
        &secrets,
        &BTreeMap::new(),
    )
    .await
    .unwrap();
    let config_entries = vec![
        json(
            r#"{"id":"shared","path":"/shared","target":"https://config.example/get","methods":["GET"]}"#,
        ),
        json(
            r#"{"id":"shared","path":"/shared","target":"https://config.example/post","methods":["POST"]}"#,
        ),
    ];
    let installer = RouteInstaller::new(
        Arc::clone(&state),
        secrets,
        environment_map(&[]),
        config_entries,
    );
    let database_route = [json(
        r#"{"id":"shared","path":"/shared","target":"https://database.example","methods":["POST"]}"#,
    )];

    installer.install(&database_route).await.unwrap();
    installer.install(&[]).await.unwrap();

    let routes = state.routes.lock().unwrap_or_else(PoisonError::into_inner);
    assert!(
        routes
            .table
            .is_path_registered("/shared", &BTreeSet::from(["GET".to_owned()]))
    );
    assert!(
        routes
            .table
            .is_path_registered("/shared", &BTreeSet::from(["POST".to_owned()]))
    );
    assert!(has_target(&routes, "https://config.example/get"));
    assert!(has_target(&routes, "https://config.example/post"));
    assert!(!has_target(&routes, "https://database.example"));
    drop(routes);
}

#[tokio::test]
async fn install_logs_the_registration_error_with_its_cause() {
    let state = empty_state();
    let environment = environment_map(&[]);
    let installer = RouteInstaller::new(
        Arc::clone(&state),
        SecretLookup::environment_only(),
        environment,
        Vec::new(),
    );
    let endpoints = [json(
        r#"{"id":"badroute","path":"/bad","target":"https://target.example/bad","headers":{"X-Token":"os.environ/oidc/unsupported/aud"}}"#,
    )];
    let (buffer, guard) = capture_logs();

    let error = installer.install(&endpoints).await.unwrap_err();
    drop(guard);

    assert_eq!(error, EndpointInstallError);
    let logs = buffer.text();
    assert!(logs.contains("the pass-through endpoints could not be registered"));
    assert!(logs.contains("Unsupported OIDC provider"));
    let routes = state.routes.lock().unwrap_or_else(PoisonError::into_inner);
    assert!(routes.registry.registrations.is_empty());
    drop(routes);
}

#[tokio::test]
async fn install_rejects_a_missing_path_and_decodes_invalid_entries() {
    let state = empty_state();
    let environment = environment_map(&[]);
    let installer = RouteInstaller::new(
        Arc::clone(&state),
        SecretLookup::environment_only(),
        environment,
        Vec::new(),
    );
    let missing_path = [json(r#"{"target":"https://target.example/none"}"#)];
    assert_eq!(
        installer.install(&missing_path).await.unwrap_err(),
        EndpointInstallError
    );
    let invalid_shape = [json(r#"{"path": 7}"#)];
    assert_eq!(
        installer.install(&invalid_shape).await.unwrap_err(),
        EndpointInstallError
    );
    let routes = state.routes.lock().unwrap_or_else(PoisonError::into_inner);
    assert!(routes.registry.registrations.is_empty());
    drop(routes);
}

fn assert_loaded_endpoints(routes: &PassThroughRoutes) {
    let methods = default_methods();
    assert!(routes.table.is_path_registered("/stored", &methods));
    assert!(routes.table.is_path_registered("/configured", &methods));
    assert_eq!(routes.endpoints.len(), 2);
    let stored = routes
        .endpoints
        .values()
        .find(|params| params.target == "https://stored.example")
        .unwrap();
    let header = stored
        .custom_headers
        .as_ref()
        .unwrap()
        .get("X-Key")
        .unwrap();
    assert_eq!(header, &Json::Text("stored-secret".to_owned()));
    assert!(has_target(routes, "https://config.example"));
    let stored_metadata = routes
        .registry
        .registrations
        .iter()
        .map(|(_, metadata)| metadata)
        .find(|metadata| metadata.endpoint_id == "storedroute")
        .unwrap();
    assert_eq!(stored_metadata.auth, Some(true));
}

#[tokio::test]
async fn load_registers_stored_and_startup_config_endpoints() {
    let state = empty_state();
    let environment = environment_map(&[("STORED_TOKEN", "stored-secret")]);
    let overlay = overlay_with(
        vec![json(
            r#"{"id":"configroute","path":"/configured","target":"https://config.example","auth":false}"#,
        )],
        Some(json(
            r#"[{"id":"storedroute","path":"/stored","target":"https://stored.example","headers":{"X-Key":"os.environ/STORED_TOKEN"},"auth":true}]"#,
        )),
    );
    let load = PassThroughLoad {
        state: Arc::clone(&state),
        overlay,
        environment,
    };

    load.initialize_pass_through().await.unwrap();

    let routes = state.routes.lock().unwrap_or_else(PoisonError::into_inner);
    assert_loaded_endpoints(&routes);
}

#[tokio::test]
async fn load_ignores_a_stored_value_that_is_not_a_list() {
    let state = empty_state();
    let env = environment_map(&[]);
    let overlay = overlay_with(
        vec![json(
            r#"{"id":"configroute","path":"/only-config","target":"https://config.example"}"#,
        )],
        Some(json(r#""not-a-list""#)),
    );
    let load = PassThroughLoad {
        state: Arc::clone(&state),
        overlay,
        environment: env,
    };

    load.initialize_pass_through().await.unwrap();

    let routes = state.routes.lock().unwrap_or_else(PoisonError::into_inner);
    assert!(
        routes
            .table
            .is_path_registered("/only-config", &default_methods())
    );
    assert_eq!(routes.registry.registrations.len(), 1);
    assert_eq!(routes.endpoints.len(), 1);
}

#[tokio::test]
async fn load_reports_registration_and_stored_record_errors() {
    let state = empty_state();
    let env = environment_map(&[]);
    let overlay = overlay_with(
        vec![json(r#"{"id":"broken","target":"https://broken.example"}"#)],
        None,
    );
    let load = PassThroughLoad {
        state: Arc::clone(&state),
        overlay,
        environment: Arc::clone(&env),
    };

    let error = load.initialize_pass_through().await.unwrap_err();
    let cause = error.source.downcast_ref::<InitializeError>().unwrap();
    assert!(matches!(
        cause,
        InitializeError::Registration(RouteRegistrationError::PathRequired)
    ));

    let bad_record = overlay_with(Vec::new(), Some(json(r#"[{"path":"/stored","target":7}]"#)));
    let bad_load = PassThroughLoad {
        state: Arc::clone(&state),
        overlay: bad_record,
        environment: env,
    };
    let record_error = bad_load.initialize_pass_through().await.unwrap_err();
    let record_cause = record_error
        .source
        .downcast_ref::<InitializeError>()
        .unwrap();
    assert!(matches!(record_cause, InitializeError::Record(_)));
}
