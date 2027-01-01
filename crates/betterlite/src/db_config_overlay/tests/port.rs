use std::collections::BTreeMap;
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Request, StatusCode, header},
    routing,
};
use betterlite_config::collector::TracebackPolicy;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::table_ops::TableOpsError;
use betterlite_db::table_ops::rows::RowError;
use betterlite_secret_managers::secret_lookup::ports::OidcHttp;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_ops::config_overlay_port::{ConfigOverlayPort, ConfigOverlayPortError};
use betterlite_server_ops::plugin_routes::headers::KeyHeaderName as _;
use betterlite_server_ops::signup_defaults_routes::state::SettingsSource as _;
use rstest::rstest;
use secrecy::SecretString;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::{Semaphore, watch};
use tokio::task::{JoinSet, yield_now};
use tokio::time::{sleep, timeout};
use tower::ServiceExt as _;

use super::support::{
    Journal, OnceOidc, RecordingInstaller, RecordingRuntime, blocking_oidc, database,
    failing_database, file_source, gated_database, json, reload_config, state, write_config,
};
use crate::config_boot::test_support::capture_logs;
use crate::db_config_overlay::environ::{WORKER_LIMIT, Workers};
use crate::db_config_overlay::port::{OverlayParts, OverlayPortAdapter, settings_changed};
use crate::db_config_overlay::runtime_sink::rows::into_db_error;
use crate::db_config_overlay::state::{OverlayDatabase, OverlayState, PASS_THROUGH_ENDPOINTS};
use crate::lifespan::production::tests::config_admin::Gateway;

pub(super) const CONFIG: &str =
    "model_list:\n  - model_name: gpt\ngeneral_settings:\n  master_key: os.environ/MASTER\n";
const OIDC_CONFIG: &str = "general_settings:\n  master_key: os.environ/oidc/google/audience\n";
const SHARED_CONFIG: &str = "general_settings:\n  master_key: os.environ/SHARED\n";

// the port, the recording installer behind it, the state and environment it mutates and the traceback channel it sends to, so a test reads what the reload committed
pub(super) struct Port {
    pub(super) overlay: Arc<dyn ConfigOverlayPort>,
    installer: Arc<RecordingInstaller>,
    state: Arc<AsyncMutex<OverlayState>>,
    environment: Arc<AsyncMutex<BTreeMap<String, String>>>,
    pub(super) tracebacks: watch::Sender<TracebackPolicy>,
}

pub(super) fn port(
    path: &Path,
    database: Option<OverlayDatabase>,
    recording: RecordingInstaller,
) -> Port {
    port_with_oidc(path, database, recording, None)
}

fn port_with_oidc(
    path: &Path,
    database: Option<OverlayDatabase>,
    recording: RecordingInstaller,
    oidc: Option<Arc<dyn OidcHttp>>,
) -> Port {
    let installer = Arc::new(recording);
    let environment = Arc::new(AsyncMutex::new(BTreeMap::from([(
        "MASTER".to_owned(),
        "sk-env".to_owned(),
    )])));
    let mut initial_state = state(true, &Arc::new(RecordingRuntime::default()));
    if let Some(endpoint) = oidc {
        initial_state.secrets.lookup.oidc_http = endpoint;
    }
    let state = Arc::new(AsyncMutex::new(initial_state));
    let tracebacks = watch::Sender::new(TracebackPolicy::default());
    let parts = OverlayParts {
        state: Arc::clone(&state),
        source: file_source(path),
        database,
        environment: Arc::clone(&environment),
        installer: Arc::<RecordingInstaller>::clone(&installer),
        workers: Arc::new(Workers {
            slots: Arc::new(Semaphore::new(WORKER_LIMIT)),
            live: Mutex::new(Vec::new()),
            drain: Mutex::new(None),
        }),
        tracebacks: tracebacks.clone(),
    };
    Port {
        overlay: Arc::new(OverlayPortAdapter::start(parts)),
        installer,
        state,
        environment,
        tracebacks,
    }
}

#[tokio::test]
async fn port_reload_returns_what_reload_config_returns() {
    let directory = TempDir::new().unwrap();
    let path = write_config(directory.path(), CONFIG);
    let rows = || database(&[("router_settings", json!({"num_retries": 2}))]);
    let through_port = port(&path, Some(rows()), RecordingInstaller::default())
        .overlay
        .reload_config()
        .await
        .unwrap();
    let mut direct_state = state(true, &Arc::new(RecordingRuntime::default()));
    let mut environment = BTreeMap::from([("MASTER".to_owned(), "sk-env".to_owned())]);
    let direct = reload_config(
        &mut direct_state,
        &file_source(&path),
        Some(&rows()),
        &mut environment,
    )
    .await
    .unwrap();
    assert_eq!(through_port, direct);
    assert_eq!(
        through_port.values["general_settings"],
        json!({"master_key": "sk-env"})
    );
    assert_eq!(
        through_port.values["router_settings"],
        json!({"num_retries": 2})
    );
}

#[tokio::test]
async fn port_missing_config_file_gives_reload() {
    let directory = TempDir::new().unwrap();
    let missing = directory.path().join("absent.yaml");
    let error = port(&missing, None, RecordingInstaller::default())
        .overlay
        .reload_config()
        .await
        .unwrap_err();
    assert_eq!(error, ConfigOverlayPortError::Reload);
}

// A parser diagnostic renders the surrounding config lines, so the logged error must not carry the file text
#[tokio::test]
async fn port_reload_logs_the_yaml_error_without_the_config_text() {
    let (logs, _guard) = capture_logs();
    let directory = TempDir::new().unwrap();
    let path = write_config(
        directory.path(),
        "general_settings: {master_key: sk-live-secret, ]}\n",
    );
    let error = port(&path, None, RecordingInstaller::default())
        .overlay
        .reload_config()
        .await
        .unwrap_err();
    assert_eq!(error, ConfigOverlayPortError::Reload);
    let logged = logs.contents();
    assert!(logged.contains("is not valid YAML"), "{logged}");
    assert!(!logged.contains("sk-live-secret"), "{logged}");
    assert!(!logged.contains("general_settings"), "{logged}");
}

#[tokio::test]
async fn port_serves_the_endpoints_in_order() {
    let directory = TempDir::new().unwrap();
    let path = write_config(directory.path(), CONFIG);
    let served = port(&path, None, RecordingInstaller::default());
    let endpoints = [json!({"path": "/b"}), json!({"path": "/a"})];
    served
        .overlay
        .serve_pass_through_endpoints(&endpoints)
        .await
        .unwrap();
    assert_eq!(served.installer.calls(), [endpoints.to_vec()]);
}

#[tokio::test]
async fn port_non_object_entry_gives_pass_through_and_installs_nothing() {
    let directory = TempDir::new().unwrap();
    let path = write_config(directory.path(), CONFIG);
    let served = port(&path, None, RecordingInstaller::default());
    let endpoints = [json!({"path": "/a"}), json!("/b")];
    let error = served
        .overlay
        .serve_pass_through_endpoints(&endpoints)
        .await
        .unwrap_err();
    assert_eq!(error, ConfigOverlayPortError::PassThrough);
    assert!(served.installer.calls().is_empty());
}

#[tokio::test]
async fn port_install_failure_gives_pass_through() {
    let directory = TempDir::new().unwrap();
    let path = write_config(directory.path(), CONFIG);
    let failing = RecordingInstaller {
        journal: Journal::default(),
        fails: true,
        calls: Mutex::new(Vec::new()),
    };
    let served = port(&path, None, failing);
    let error = served
        .overlay
        .serve_pass_through_endpoints(&[json!({"path": "/a"})])
        .await
        .unwrap_err();
    assert_eq!(error, ConfigOverlayPortError::PassThrough);
}

fn acquisition_timeout() -> DbError<RowError> {
    let timeout = TableOpsError::<Infallible>::Timeout {
        operation: "acquire",
        deadline: Duration::from_secs(10),
    };
    into_db_error(timeout)
}

#[tokio::test]
async fn port_database_unavailable_on_no_db_connected() {
    let directory = TempDir::new().unwrap();
    let path = write_config(directory.path(), CONFIG);
    let failure: fn() -> DbError<RowError> = || DbError::NoDbConnected;
    let error = port(
        &path,
        Some(failing_database(failure)),
        RecordingInstaller::default(),
    )
    .overlay
    .reload_config()
    .await
    .unwrap_err();
    assert_eq!(error, ConfigOverlayPortError::DatabaseUnavailable);
}

#[tokio::test]
async fn port_database_unavailable_on_acquisition_timeout() {
    let directory = TempDir::new().unwrap();
    let path = write_config(directory.path(), CONFIG);
    let error = port(
        &path,
        Some(failing_database(acquisition_timeout)),
        RecordingInstaller::default(),
    )
    .overlay
    .reload_config()
    .await
    .unwrap_err();
    assert_eq!(error, ConfigOverlayPortError::DatabaseUnavailable);
}

#[tokio::test]
async fn port_database_unavailable_not_for_create_null() {
    let directory = TempDir::new().unwrap();
    let path = write_config(directory.path(), CONFIG);
    let failure: fn() -> DbError<RowError> = || DbError::CreateNull;
    let error = port(
        &path,
        Some(failing_database(failure)),
        RecordingInstaller::default(),
    )
    .overlay
    .reload_config()
    .await
    .unwrap_err();
    assert_eq!(error, ConfigOverlayPortError::Reload);
}

#[tokio::test]
async fn port_reuses_the_oidc_token_an_earlier_reload_fetched() {
    let directory = TempDir::new().unwrap();
    let path = write_config(directory.path(), OIDC_CONFIG);
    let oidc = Arc::new(OnceOidc {
        calls: AtomicUsize::new(0),
    });
    let served = port_with_oidc(
        &path,
        None,
        RecordingInstaller::default(),
        Some(Arc::<OnceOidc>::clone(&oidc)),
    );
    let first = served.overlay.reload_config().await.unwrap();
    let second = served.overlay.reload_config().await.unwrap();
    let master_key = json!({"master_key": "google-token"});
    assert_eq!(first.values["general_settings"], master_key);
    assert_eq!(second.values["general_settings"], master_key);
    assert_eq!(oidc.calls.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn reload_keeps_tokens_evicted_during_a_fetch_out_of_the_cache() {
    let directory = TempDir::new().unwrap();
    let path = write_config(directory.path(), OIDC_CONFIG);
    let (oidc, started, release) = blocking_oidc();
    let served = port_with_oidc(&path, None, RecordingInstaller::default(), Some(oidc));
    let key = "oidc/google/old";
    let cache = Arc::clone(&served.state.lock().await.secrets.lookup.oidc_cache);
    cache
        .lock()
        .unwrap()
        .insert(key.to_owned(), (SecretString::from("old"), Instant::now()));
    let mut tasks = JoinSet::new();
    tasks.spawn(async move { served.overlay.reload_config().await });
    timeout(Duration::from_secs(5), started)
        .await
        .unwrap()
        .unwrap();
    assert!(cache.try_lock().unwrap().remove(key).is_some());
    release.send(()).unwrap();
    tasks.join_next().await.unwrap().unwrap().unwrap();
    let tokens = cache.lock().unwrap();
    assert!(!tokens.contains_key(key));
    assert!(tokens.contains_key("oidc/google/audience"));
}

#[tokio::test]
async fn manager_bootstrap_releases_the_overlay_before_awaiting_oidc() {
    let directory = TempDir::new().unwrap();
    let path = write_config(
        directory.path(),
        "general_settings:\n  key_management_system: os.environ/oidc/google/audience\n",
    );
    let (oidc, started, release) = blocking_oidc();
    let served = port_with_oidc(&path, None, RecordingInstaller::default(), Some(oidc));
    let mut tasks = JoinSet::new();
    tasks.spawn(async move { served.overlay.reload_config().await });
    timeout(Duration::from_secs(5), started)
        .await
        .unwrap()
        .unwrap();
    drop(served.state.try_lock().unwrap());
    release.send(()).unwrap();
    // The test endpoint's token isn't a recognized manager.
    let error = tasks.join_next().await.unwrap().unwrap().unwrap_err();
    assert_eq!(error, ConfigOverlayPortError::Reload);
}

// A serve that arrives while a reload resolves must survive that reload's older pending config.
#[tokio::test]
async fn port_keeps_endpoints_served_while_a_reload_resolves() {
    let directory = TempDir::new().unwrap();
    let path = write_config(directory.path(), OIDC_CONFIG);
    let (oidc, started, release) = blocking_oidc();
    let served = port_with_oidc(&path, None, RecordingInstaller::default(), Some(oidc));
    let mut tasks = JoinSet::new();
    tasks.spawn({
        let port = Arc::clone(&served.overlay);
        async move { port.reload_config().await.map(|_config| ()) }
    });
    started.await.unwrap();
    tasks.spawn({
        let port = Arc::clone(&served.overlay);
        async move {
            port.serve_pass_through_endpoints(&[json!({"path": "/served"})])
                .await
        }
    });
    yield_now().await;
    release.send(()).unwrap();
    tasks.join_next().await.unwrap().unwrap().unwrap();
    tasks.join_next().await.unwrap().unwrap().unwrap();
    let expected = json!([{"path": "/served"}]);
    let state = served.state.lock().await;
    let live = state.live_config();
    let config = live.lock().await;
    assert_eq!(
        config.general_settings.get(PASS_THROUGH_ENDPOINTS),
        Some(&expected)
    );
    drop(config);
    drop(state);
}

// A database read is pending when another task rewrites the environment: the reload resolves against the new values, and only the database's own keys join the shared map.
#[tokio::test]
async fn port_keeps_a_concurrent_environment_update_during_a_database_read() {
    let directory = TempDir::new().unwrap();
    let path = write_config(directory.path(), SHARED_CONFIG);
    let (database, started, gate) =
        gated_database(&[("environment_variables", json!({"db_secret": "db-value"}))]);
    let served = port(&path, Some(database), RecordingInstaller::default());
    let mut environment = served.environment.lock().await;
    environment.insert("SHARED".to_owned(), "before".to_owned());
    environment.insert("STALE".to_owned(), "kept".to_owned());
    drop(environment);
    let mut tasks = JoinSet::new();
    tasks.spawn({
        let port = Arc::clone(&served.overlay);
        async move { port.reload_config().await }
    });
    started.await.unwrap();
    let mut updated = served.environment.lock().await;
    updated.insert("SHARED".to_owned(), "after".to_owned());
    updated.remove("STALE");
    updated.insert("CONCURRENT".to_owned(), "kept".to_owned());
    drop(updated);
    gate.add_permits(1);
    let reloaded = tasks.join_next().await.unwrap().unwrap().unwrap();
    assert_eq!(
        reloaded.values["general_settings"],
        json!({"master_key": "after"})
    );
    let published = served.environment.lock().await;
    let expected = BTreeMap::from([
        ("MASTER".to_owned(), "sk-env".to_owned()),
        ("SHARED".to_owned(), "after".to_owned()),
        ("CONCURRENT".to_owned(), "kept".to_owned()),
        ("DB_SECRET".to_owned(), "db-value".to_owned()),
        ("db_secret".to_owned(), "db-value".to_owned()),
    ]);
    assert_eq!(*published, expected);
}

// The row's export matches the snapshot, and an update that lands while the state lock is awaited must not cost it the live environment.
#[tokio::test]
async fn port_exports_the_row_when_the_environment_changes_while_the_state_lock_is_awaited() {
    let directory = TempDir::new().unwrap();
    let path = write_config(directory.path(), SHARED_CONFIG);
    let (database, started, gate) =
        gated_database(&[("environment_variables", json!({"SHARED": "old"}))]);
    let served = port(&path, Some(database), RecordingInstaller::default());
    let mut environment = served.environment.lock().await;
    environment.insert("SHARED".to_owned(), "old".to_owned());
    drop(environment);
    let mut tasks = JoinSet::new();
    tasks.spawn({
        let port = Arc::clone(&served.overlay);
        async move { port.reload_config().await }
    });
    started.await.unwrap();
    let held = served.state.lock().await;
    gate.add_permits(1);
    sleep(Duration::from_millis(50)).await;
    let mut updated = served.environment.lock().await;
    updated.insert("SHARED".to_owned(), "new".to_owned());
    drop(updated);
    drop(held);
    let reloaded = tasks.join_next().await.unwrap().unwrap().unwrap();
    assert_eq!(
        reloaded.values["general_settings"],
        json!({"master_key": "old"})
    );
    let published = served.environment.lock().await;
    assert_eq!(published.get("SHARED").map(String::as_str), Some("old"));
}

async fn policy_port(app: &Gateway, database: OverlayDatabase) -> OverlayPortAdapter {
    let sync = &app.started.config_sync;
    let source = file_source(&sync.shared.live_config.lock().await.config_file_path);
    OverlayPortAdapter::start(OverlayParts {
        state: Arc::clone(&sync.overlay),
        source,
        database: Some(database),
        environment: Arc::clone(&app.started.environment),
        installer: Arc::new(RecordingInstaller::default()),
        workers: Arc::clone(&app.started.stop.config_workers),
        tracebacks: watch::Sender::new(TracebackPolicy::default()),
    })
}

async fn check_live_allowlist(app: &Gateway) {
    // A concurrent UI sync can republish the live stores before the overlay worker finishes.
    let sync = &app.started.config_sync.shared;
    let config = sync.live_config.lock().await;
    sync.policy.publish(&config);
    drop(config);
    app.check_ip_policy("10.0.0.1", "10.0.0.2").await;
}

#[tokio::test]
async fn port_keeps_db_allowlist_while_fetching_replacement() {
    let app = Gateway::with_db_allowlist().await;
    let (rows, started, gate) =
        gated_database(&[("general_settings", json!({"allowed_ips": ["10.0.0.2"]}))]);
    let adapter = policy_port(&app, rows).await;
    let mut tasks = JoinSet::new();
    tasks.spawn(async move { adapter.reload_config().await });
    timeout(Duration::from_secs(5), started)
        .await
        .unwrap()
        .unwrap();
    check_live_allowlist(&app).await;
    gate.add_permits(1);
    tasks.join_next().await.unwrap().unwrap().unwrap();
    app.check_ip_policy("10.0.0.2", "10.0.0.1").await;
    app.stop().await;
}

#[rstest]
#[case::changed_allowlist("10.0.0.2", "10.0.0.1")]
#[case::identical_field_write("10.0.0.1", "10.0.0.2")]
#[tokio::test]
async fn port_keeps_allowlist_from_field_write_during_secret_resolution(
    #[case] allowed: &str,
    #[case] blocked: &str,
) {
    let app = Gateway::with_db_allowlist().await;
    app.update_with_allowlist("10.0.0.1").await;
    let row = r#"{"litellm_key_header_name":"os.environ/oidc/google/audience"}"#;
    app.set_general_row(row).await;
    let (oidc, started, release) = blocking_oidc();
    let sync = &app.started.config_sync;
    let live = &sync.shared.live_config;
    let before = live.settings_snapshot().await;
    sync.overlay.lock().await.secrets.lookup.oidc_http = oidc;
    let update = async {
        timeout(Duration::from_secs(5), started)
            .await
            .unwrap()
            .unwrap();
        app.update_with_allowlist(allowed).await;
        let current = live.lock().await;
        assert_eq!(settings_changed(&current, &before), allowed != "10.0.0.1");
        drop(current);
        app.check_ip_policy(allowed, blocked).await;
        release.send(()).unwrap();
    };
    let (reload, ()) = tokio::join!(sync.shared.config_overlay.reload_config(), update);
    let finished = reload.unwrap();
    app.check_ip_policy(allowed, blocked).await;
    let general = &finished.values["general_settings"];
    let ips = general["allowed_ips"].as_array().unwrap();
    assert_eq!(ips, &[JsonValue::from(allowed)]);
    assert_eq!(general["max_parallel_requests"], json!(5));
    app.stop().await;
}

#[rstest]
#[case::storage(|current: &mut ProxyConfigState| {
    current.store_model_in_db = true;
})]
#[case::config_file(|current: &mut ProxyConfigState| {
    current.config_file_path = PathBuf::from("replacement.yaml");
})]
#[case::settings_row(|current: &mut ProxyConfigState| {
    current.general_settings.load_yaml(BTreeMap::from([(
        "allowed_ips".to_owned(),
        json!(["10.0.0.2"]),
    )]));
})]
#[case::snapshot(|current: &mut ProxyConfigState| {
    current.snapshot.insert("general_settings".to_owned(), json!({}));
})]
fn reload_detects_each_live_config_change(#[case] change: fn(&mut ProxyConfigState)) {
    let before = ProxyConfigState::new(PathBuf::new(), false);
    let mut current = ProxyConfigState::new(PathBuf::new(), false);
    assert!(!settings_changed(&current, &before));
    change(&mut current);
    assert!(settings_changed(&current, &before));
}

#[tokio::test]
async fn port_keeps_db_allowlist_after_failed_fetch() {
    let app = Gateway::with_db_allowlist().await;
    let adapter = policy_port(&app, failing_database(acquisition_timeout)).await;
    let error = adapter.reload_config().await.unwrap_err();
    assert_eq!(error, ConfigOverlayPortError::DatabaseUnavailable);
    check_live_allowlist(&app).await;
    app.stop().await;
}

async fn plugin_server() -> (String, JoinSet<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let plugin = Router::new().route(
        "/health",
        routing::get(|headers: HeaderMap| async move {
            assert!(!headers.contains_key("x-current"));
            assert_eq!(headers.get("x-forward").unwrap(), "visible");
            StatusCode::NO_CONTENT
        }),
    );
    let mut servers = JoinSet::new();
    servers.spawn(async move { axum::serve(listener, plugin).await.unwrap() });
    (url, servers)
}

#[tokio::test]
async fn port_publishes_policy_only_after_database_environment_references_resolve() {
    let (url, mut servers) = plugin_server().await;
    let app = Gateway::plugin_reload(&url, OIDC_CONFIG).await;
    let (oidc, started, release) = blocking_oidc();
    let sync = &app.started.config_sync;
    sync.overlay.lock().await.secrets.lookup.oidc_http = oidc;
    let policy = &sync.shared.policy;
    assert_eq!(
        policy.litellm_key_header_name().as_deref(),
        Some("x-current")
    );
    let overlay = Arc::clone(&sync.shared.config_overlay);
    let mut tasks = JoinSet::new();
    tasks.spawn(async move { overlay.reload_config().await.map(|_config| ()) });
    timeout(Duration::from_secs(5), started)
        .await
        .unwrap()
        .unwrap();
    let _settings = app.ui_settings().await;
    let during = policy.litellm_key_header_name();
    let request = Request::get("/plugin-proxy/docs/health")
        .header(header::AUTHORIZATION, "Bearer sk-config-master")
        .header("x-current", "current")
        .header("x-forward", "visible")
        .body(Body::empty())
        .unwrap();
    let response = app.router.clone().oneshot(request).await.unwrap();
    release.send(()).unwrap();
    tasks.join_next().await.unwrap().unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    assert_eq!(during.as_deref(), Some("x-current"));
    assert_eq!(policy.litellm_key_header_name().as_deref(), Some("x-live"));
    app.stop().await;
    servers.shutdown().await;
}
