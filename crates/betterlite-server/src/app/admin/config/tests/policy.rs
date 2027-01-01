use std::collections::{BTreeMap, BTreeSet};
use std::future::pending;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::{
    Extension, Router,
    body::Body,
    http::{HeaderMap, Method, Request, StatusCode},
};
use betterlite_config::ptu_pricing::PTU_COST_ATTRIBUTION_ENV_VAR;
use betterlite_config::sections::settings::{DbRow, JsonValue, Section};
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use betterlite_server_mcp::proxy_config_state::database::{ConfigStateDatabase, SectionWrite};
use betterlite_server_mcp::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server_ops::config_fields::ports::ConfigFieldRows;
use betterlite_server_ops::config_overlay_port::{ConfigOverlayPort, ConfigOverlayPortError};
use betterlite_server_ops::coordination_redis_routes::read::settings_response;
use betterlite_server_ops::coordination_redis_routes::route::router as coordination_router;
use betterlite_server_ops::plugin_routes::headers::KeyHeaderName as _;
use futures_util::future::{Either, select};
use rstest::rstest;
use secrecy::ExposeSecret as _;
use tokio::sync::Notify;
use tokio::time::timeout;

use super::super::settings::{self, SettingsSlot};
use super::super::{AuthKeyHeader, persistence, plugin_router};
use super::live::ip_request;
use super::{
    MASTER, MASTER_KEY, ServerState, config, database, outputs_with, routes, send, started_service,
    with_overlay,
};
use betterlite_server_base::auth_context::testing::master_caller;
use betterlite_server_ops::plugin_routes::proxy::{
    PluginReply, PluginRequest, PluginSendError, PluginState, PluginUpstream,
};
use tower::ServiceExt as _;

const UPDATE: &str = "/config/field/update";

#[test]
fn policy_slot_debug_omits_live_settings() {
    let loaded = config(&format!("{MASTER}  allowed_ips: [10.0.0.1]\n"));
    let state = routes::tests::state_for(&loaded);
    assert_eq!(format!("{:?}", state.auth_request_policy), "Slot { .. }");
}

#[tokio::test]
async fn oneshot_remount_keeps_the_published_ip_policy() {
    let loaded = config(&format!(
        "{MASTER}  use_x_forwarded_for: true\n  allowed_ips: [10.0.0.1]\n"
    ));
    let state = routes::tests::state_for(&loaded);
    let app = routes::tests::router(Arc::clone(&state), Router::new(), Router::new());
    let path = "/api/plugins";
    ip_request(&app, "10.0.0.1", path, None, StatusCode::OK).await;
    ip_request(&app, "10.0.0.2", path, None, StatusCode::FORBIDDEN).await;
    let mut current = state.shared.config_sync.live_config.lock().await;
    current.general_settings.load_yaml(BTreeMap::new());
    let ips = serde_json::from_str(r#"{"allowed_ips":["10.0.0.2"]}"#).unwrap();
    current
        .general_settings
        .apply_db_row(DbRow::GeneralSettings, ips);
    state.shared.config_sync.policy.publish(&current);
    drop(current);
    let remount = SettingsSlot::new(&loaded, &state.shared);
    let policy = remount
        .policy
        .slot(&loaded, &state.shared)
        .settings
        .current();
    assert_eq!(policy.allowed_ips.unwrap(), ["10.0.0.2"]);
    assert!(!policy.use_x_forwarded_for);
    ip_request(&app, "10.0.0.1", path, None, StatusCode::FORBIDDEN).await;
}

#[derive(Default)]
struct StalledInstall(Notify);

#[async_trait]
impl ConfigOverlayPort for StalledInstall {
    async fn reload_config(&self) -> Result<ConfigWithBaseline, ConfigOverlayPortError> {
        panic!("no reload")
    }
    async fn serve_pass_through_endpoints(
        &self,
        _endpoints: &[JsonValue],
    ) -> Result<(), ConfigOverlayPortError> {
        self.0.notify_one();
        pending().await
    }
}

#[tokio::test]
async fn oneshot_stalled_pass_through_does_not_block_plugin_authentication() {
    let fixture = database().await;
    let url = fixture.options.url.expose_secret();
    let loaded = config(&format!(
        "{MASTER}  database_url: {url}\n  use_x_forwarded_for: true\n"
    ));
    let service = started_service(true);
    let install = Arc::new(StalledInstall::default());
    let (state, _) = with_overlay(
        &loaded,
        outputs_with(&service.service),
        Arc::<StalledInstall>::clone(&install),
    )
    .await;
    let app = routes::tests::router(Arc::clone(&state), Router::new(), Router::new());
    let payload = r#"{"field_name":"pass_through_endpoints","field_value":[],"config_type":"general_settings"}"#;
    let update = Box::pin(send(&app, Method::POST, UPDATE, Some(MASTER_KEY), payload));
    let entered = Box::pin(install.0.notified());
    let Either::Right(((), stalled)) = timeout(Duration::from_secs(5), select(update, entered))
        .await
        .unwrap()
    else {
        panic!("the install should be pending");
    };
    let live = &state.shared.config_sync.live_config;
    assert!(live.try_lock().is_err());
    let path = "/api/plugins";
    let request = ip_request(&app, "10.0.0.1", path, None, StatusCode::OK);
    timeout(Duration::from_secs(3), request).await.unwrap();
    drop(stalled);
    denied_during_contention(&app, &state).await;
    drop(app);
    drop(state);
    service.service.shutdown().await;
    fixture.close_async().await.unwrap();
}

async fn denied_during_contention(app: &Router, state: &ServerState) {
    let mut current = state.shared.config_sync.live_config.lock().await;
    let ips = serde_json::from_str(r#"{"allowed_ips":["10.0.0.1"]}"#).unwrap();
    current
        .general_settings
        .apply_db_row(DbRow::GeneralSettings, ips);
    state.shared.config_sync.policy.publish(&current);
    let denied = ip_request(app, "10.0.0.2", "/api/plugins", None, StatusCode::FORBIDDEN);
    timeout(Duration::from_secs(3), denied).await.unwrap();
    drop(current);
}

#[tokio::test]
async fn oneshot_field_writer_keeps_non_general_rows_separate() {
    let fixture = database().await;
    let url = fixture.options.url.expose_secret();
    let loaded = config(&format!("{MASTER}  database_url: {url}\n"));
    let service = started_service(true);
    let (state, _) = with_overlay(
        &loaded,
        outputs_with(&service.service),
        Arc::new(StalledInstall::default()),
    )
    .await;
    let db = persistence::fields(&state).database.unwrap();
    assert_environment_row(db.store.as_ref(), db.rows.as_ref()).await;
    let general = serde_json::from_str(r#"{"allowed_ips":["10.0.0.1"]}"#).unwrap();
    db.store
        .insert_config(&[("general_settings".to_owned(), general)])
        .await
        .unwrap();
    let other = serde_json::from_str(r#"{"allowed_ips":["10.0.0.2"]}"#).unwrap();
    db.store
        .insert_config(&[("router_settings".to_owned(), other)])
        .await
        .unwrap();
    let policy = state.auth_request_policy.settings.current();
    assert_eq!(policy.allowed_ips.unwrap(), ["10.0.0.1"]);
    let write = SectionWrite {
        section: Section::LitellmSettings,
        changed: BTreeMap::from([("turn_off_message_logging".to_owned(), JsonValue::Bool(true))]),
        removed: BTreeSet::new(),
    };
    let merged = db.store.merge_section(&write).await.unwrap().unwrap();
    assert_eq!(merged, write.changed);
    drop(db);
    drop(state);
    service.service.shutdown().await;
    fixture.close_async().await.unwrap();
}

async fn assert_environment_row(store: &dyn ConfigStateDatabase, rows: &dyn ConfigFieldRows) {
    let environment = BTreeMap::from([("FEATURE".to_owned(), JsonValue::Bool(true))]);
    let sealed = store.seal_environment(&environment).unwrap();
    assert_eq!(sealed, environment);
    store
        .merge_environment_variables(&sealed, &BTreeSet::new())
        .await
        .unwrap();
    let saved = rows
        .config_param("environment_variables")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved.get("FEATURE"), environment.get("FEATURE"));
}

#[rstest]
#[case::request_size("max_request_size_mb", "1.5", "2")]
#[case::response_size("max_response_size_mb", "3", "0")]
#[case::routes("allowed_routes", r#"["/api/plugins"]"#, "[]")]
#[tokio::test]
async fn oneshot_auth_policy_follows_yaml_then_database_then_defaults(
    #[case] key: &str,
    #[case] yaml: &str,
    #[case] stored: &str,
) {
    let loaded = config(&format!("{MASTER}  {key}: {yaml}\n"));
    let state = routes::tests::state_for(&loaded);
    let expected = config(&format!("{MASTER}  {key}: {stored}\n"));
    let policy = &state.auth_request_policy.settings;
    let sync = &state.shared.config_sync;
    let mut live = sync.live_config.lock().await;
    let row = BTreeMap::from([(key.to_owned(), serde_json::from_str(stored).unwrap())]);
    live.general_settings
        .apply_db_row(DbRow::GeneralSettings, row);
    sync.policy.publish(&live);
    assert_eq!(policy.current(), loaded.sections.auth_request_policy);
    live.general_settings.load_yaml(BTreeMap::new());
    sync.policy.publish(&live);
    assert_eq!(policy.current(), expected.sections.auth_request_policy);
    live.general_settings
        .apply_db_row(DbRow::GeneralSettings, BTreeMap::new());
    sync.policy.publish(&live);
    drop(live);
    assert_eq!(
        policy.current(),
        config(MASTER).sections.auth_request_policy
    );
}

#[tokio::test]
async fn oneshot_ptu_and_redis_observe_environment_exports_after_mount() {
    let state = routes::tests::state_for(&config(MASTER));
    let ports = settings::build(&state);
    let redis = &ports.coordination.settings;
    let ptu = ports.ui.ptu;
    let environment = &state.shared.live_secrets.environment;
    assert!(!ptu.enabled().await);
    assert!(!ptu.configured());
    let mut live = environment.lock().await;
    live.insert(PTU_COST_ATTRIBUTION_ENV_VAR.to_owned(), "True".to_owned());
    live.insert("REDIS_HOST".to_owned(), "cache".to_owned());
    live.insert("COORD_SSL".to_owned(), "true".to_owned());
    drop(live);
    assert!(ptu.enabled().await);
    assert!(ptu.configured());
    let saved = redis
        .decode(br#"{"settings":{"host":"os.environ/REDIS_HOST","ssl":"os.environ/COORD_SSL"}}"#)
        .unwrap();
    let params = redis.validated_params(&saved).await.unwrap();
    assert_eq!(params.host.as_deref(), Some("cache"));
    assert!(params.ssl.is_none());
    let reply = settings_response(&ports.coordination).await.unwrap();
    assert_eq!(reply.source, Some("environment"));
    environment
        .lock()
        .await
        .insert(PTU_COST_ATTRIBUTION_ENV_VAR.to_owned(), "False".to_owned());
    assert!(!ptu.enabled().await);
    assert!(ptu.configured());
    let removed = environment
        .lock()
        .await
        .remove(PTU_COST_ATTRIBUTION_ENV_VAR);
    assert!(removed.is_some());
    assert!(!ptu.enabled().await);
    assert!(!ptu.configured());
}

#[tokio::test]
async fn oneshot_coordination_source_observes_a_manager_installed_after_mount() {
    let state = routes::tests::state_for(&config(MASTER));
    let ports = settings::build(&state);
    let route = &ports.coordination;
    let before = settings_response(route).await.unwrap();
    assert_eq!(before.source, None);
    let reader = Arc::new(RecordingReader::default());
    *reader.answers.lock().unwrap() =
        BTreeMap::from([("REDIS_HOST".to_owned(), "cache.internal".to_owned())]);
    let installed = live_with_reader(
        Arc::clone(&reader),
        Some(vec!["REDIS_HOST".to_owned()]),
        Arc::default(),
    );
    let cell = &state.shared.live_secrets.lookup.manager;
    *cell.write().unwrap() = installed.lookup.manager.read().unwrap().clone();
    let after = settings_response(route).await.unwrap();
    assert_eq!(after.source, Some("environment"));
    assert_eq!(reader.reads.lock().unwrap().as_slice(), ["REDIS_HOST"]);
    *cell.write().unwrap() = None;
    let removed = settings_response(route).await.unwrap();
    assert_eq!(removed.source, None);
}

#[tokio::test]
async fn oneshot_coordination_probe_hides_manager_node_values() {
    let state = routes::tests::state_for(&config(MASTER));
    let app =
        coordination_router(settings::build(&state).coordination).layer(Extension(master_caller()));
    let reader = Arc::new(RecordingReader::default());
    *reader.answers.lock().unwrap() = BTreeMap::from([(
        "REDIS_SENTINEL_NODES".to_owned(),
        r#""private-sentinel-value""#.to_owned(),
    )]);
    let installed = live_with_reader(
        Arc::clone(&reader),
        Some(vec!["REDIS_SENTINEL_NODES".to_owned()]),
        Arc::default(),
    );
    *state.shared.live_secrets.lookup.manager.write().unwrap() =
        installed.lookup.manager.read().unwrap().clone();
    let (status, body) = send(
        &app,
        Method::POST,
        "/coordination_redis/settings/test",
        None,
        r#"{"settings":{"host":"cache"}}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let reply: JsonValue = serde_json::from_slice(&body).unwrap();
    assert_eq!(reply["status"], "unhealthy");
    assert_eq!(
        reply["error"],
        "REDIS_SENTINEL_NODES must be a JSON array of Sentinel nodes"
    );
    assert!(!reply.to_string().contains("private-sentinel-value"));
    assert_eq!(
        reader.reads.lock().unwrap().as_slice(),
        ["REDIS_SENTINEL_NODES"]
    );
}

#[tokio::test]
async fn oneshot_plugin_header_tracks_replacement_and_removal() {
    let loaded = config(&format!("{MASTER}  litellm_key_header_name: x-first\n"));
    let state = routes::tests::state_for(&loaded);
    let sync = &state.shared.config_sync;
    let header = || sync.policy.litellm_key_header_name();
    assert_eq!(header().as_deref(), Some("x-first"));
    let mut live = sync.live_config.lock().await;
    let replacement = BTreeMap::from([(
        "litellm_key_header_name".to_owned(),
        JsonValue::from("x-next"),
    )]);
    live.general_settings.load_yaml(replacement);
    sync.policy.publish(&live);
    assert_eq!(header().as_deref(), Some("x-next"));
    live.general_settings.load_yaml(BTreeMap::new());
    sync.policy.publish(&live);
    drop(live);
    let remount = SettingsSlot::new(&loaded, &state.shared);
    assert_eq!(remount.policy.snapshot.litellm_key_header_name(), None);
}

#[tokio::test]
async fn oneshot_settings_observe_the_shared_audit_service_after_mount() {
    let state = routes::tests::state_for(&config(MASTER));
    let ports = settings::build(&state);
    assert!(!ports.coordination.audit.enabled());
    let started = started_service(true);
    let Ok(()) = state.shared.audit.service.set(Arc::clone(&started.service)) else {
        panic!("the offline service must start empty");
    };
    assert!(ports.coordination.audit.enabled());
    started.service.shutdown().await;
}

struct HeaderCheck;

#[async_trait]
impl PluginUpstream for HeaderCheck {
    async fn send(&self, request: PluginRequest) -> Result<PluginReply, PluginSendError> {
        assert!(!request.headers.contains_key("x-boot"));
        assert!(!request.headers.contains_key("x-live"));
        assert_eq!(request.headers.get("x-forward").unwrap(), "visible");
        Ok(PluginReply {
            status: StatusCode::NO_CONTENT,
            headers: HeaderMap::new(),
            body: Vec::new(),
        })
    }
}

#[tokio::test]
async fn oneshot_plugin_proxy_strips_both_key_headers_after_a_reload() {
    let loaded = config(&format!("{MASTER}  litellm_key_header_name: x-boot\n"));
    let state = routes::tests::state_for(&loaded);
    let sync = &state.shared.config_sync;
    let plugins =
        serde_json::from_str(r#"{"plugins":[{"name":"docs","url":"http://plugin.test"}]}"#)
            .unwrap();
    state
        .shared
        .plugins
        .replace_from_settings(&plugins)
        .unwrap();
    let ports = PluginState {
        registry: Arc::clone(&state.shared.plugins),
        upstream: Arc::new(HeaderCheck),
        key_header: Some(Arc::new(AuthKeyHeader {
            settings: Arc::clone(&state.auth_headers.settings),
        })),
    };
    let app = plugin_router(ports, &sync.policy);
    let mut live = sync.live_config.lock().await;
    live.general_settings.load_yaml(BTreeMap::from([(
        "litellm_key_header_name".to_owned(),
        JsonValue::from("x-live"),
    )]));
    sync.policy.publish(&live);
    drop(live);
    let request = Request::get("/plugin-proxy/docs/health")
        .extension(master_caller())
        .header("X-Boot", "startup")
        .header("X-Live", "current")
        .header("X-Forward", "visible")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
}
