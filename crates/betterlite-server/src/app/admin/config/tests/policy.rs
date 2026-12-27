use std::collections::BTreeMap;
use std::future::pending;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::{
    Router,
    http::{Method, StatusCode},
};
use betterlite::lifespan::{
    LifespanInputs,
    shutdown::{ShutdownInputs, stop},
    started::Started,
    startup,
};
use betterlite_config::sections::settings::{DbRow, JsonValue};
use betterlite_server_management::allowed_ip_routes::{
    ADD_ALLOWED_IP_PATH, DELETE_ALLOWED_IP_PATH, GET_ALLOWED_IPS_PATH,
};
use betterlite_server_mcp::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server_ops::config_overlay_port::{ConfigOverlayPort, ConfigOverlayPortError};
use futures_util::future::{Either, select};
use secrecy::ExposeSecret as _;
use tokio::sync::Notify;
use tokio::time::timeout;

use super::launch::{CONFIG, inputs};
use super::live::ip_request;
use super::{
    ErrorDetail, MASTER, MASTER_KEY, ServerState, StartupOutputs, config, database, outputs_with,
    routes, send, settings, started_service, state_from, with_overlay,
};

const UPDATE: &str = "/config/field/update";
const FLAGS: &str = "/update/ui_settings";
const FLAG: &str = r#"{"forward_client_headers_to_llm_api":true}"#;

async fn mounted(launch: &LifespanInputs, started: &Started) -> Arc<ServerState> {
    let source = started.outputs();
    let mut startup = StartupOutputs::in_memory(&started.model_sync.cost_map.current).unwrap();
    startup.db = source.db;
    startup.routed_db = source.routed_db;
    startup.proxy_config = source.proxy_config;
    startup.model_sync.deployment_sync = source.model_sync.deployment_sync;
    startup.config_sync.live_config = source.config_sync.live_config;
    startup.config_sync.config_overlay = source.config_sync.config_overlay;
    startup.config_sync.config_cache = source.config_sync.config_cache;
    startup.config_sync.cipher = source.config_sync.cipher;
    state_from(&launch.config, startup).await
}

async fn shutdown(launch: &LifespanInputs, started: Started) {
    let steps = ShutdownInputs {
        steps: launch.shutdown.as_ref(),
        python_hooks: launch.python_hooks.as_ref(),
    };
    stop(steps, started).await.unwrap();
}

#[tokio::test]
async fn oneshot_yaml_storage_preserves_both_addresses_through_the_live_overlay() {
    let fixture = database().await;
    let directory = tempfile::tempdir().unwrap();
    let mut launch = inputs(&fixture, &directory, CONFIG);
    assert!(
        !launch
            .config
            .sections
            .model_public_settings
            .store_model_in_db
    );
    let started = Box::pin(startup::start(&mut launch)).await.unwrap().started;
    let state = mounted(&launch, &started).await;
    let app = routes::tests::router(state, Router::new(), Router::new());
    assert_ip_edits(&app).await;
    let overlay = &started.config_sync.shared.config_overlay;
    let saved = overlay.reload_config().await.unwrap();
    let general = saved.values.get("general_settings").unwrap();
    let ips = general.get("allowed_ips").unwrap().as_array().unwrap();
    assert_eq!(ips, &[JsonValue::from("10.0.0.2")]);
    drop(app);
    shutdown(&launch, started).await;
    fixture.close_async().await.unwrap();
}

async fn assert_ip_edits(app: &Router) {
    let first = "10.0.0.1";
    let second = "10.0.0.2";
    let add = ADD_ALLOWED_IP_PATH;
    let get = GET_ALLOWED_IPS_PATH;
    let delete = DELETE_ALLOWED_IP_PATH;
    ip_request(app, first, add, Some(first), StatusCode::OK).await;
    ip_request(app, first, add, Some(second), StatusCode::OK).await;
    let both = ip_request(app, first, get, None, StatusCode::OK).await;
    let saved: BTreeMap<String, Vec<String>> = serde_json::from_slice(&both).unwrap();
    assert_eq!(saved.get("data").unwrap(), &[first, second]);
    ip_request(app, second, delete, Some(first), StatusCode::OK).await;
    ip_request(app, first, get, None, StatusCode::FORBIDDEN).await;
    let remaining = ip_request(app, second, get, None, StatusCode::OK).await;
    let list: BTreeMap<String, Vec<String>> = serde_json::from_slice(&remaining).unwrap();
    assert_eq!(list.get("data").unwrap(), &[second]);
}

async fn disabled(app: &Router) {
    let request = send(app, Method::PATCH, FLAGS, Some(MASTER_KEY), FLAG);
    let (status, bytes) = timeout(Duration::from_secs(3), request).await.unwrap();
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let detail: ErrorDetail = serde_json::from_slice(&bytes).unwrap();
    assert!(detail.detail.error.contains("STORE_MODEL_IN_DB"));
}

#[tokio::test]
async fn oneshot_storage_changes_only_when_deployment_sync_applies_the_row() {
    let fixture = database().await;
    let directory = tempfile::tempdir().unwrap();
    let yaml = CONFIG.replace("  store_model_in_db: true\n", "");
    let mut launch = inputs(&fixture, &directory, &yaml);
    let started = Box::pin(startup::start(&mut launch)).await.unwrap().started;
    let state = mounted(&launch, &started).await;
    let app = routes::tests::router(Arc::clone(&state), Router::new(), Router::new());
    let live = &state.shared.config_sync.live_config;
    let enable =
        r#"{"field_name":"store_model_in_db","field_value":true,"config_type":"general_settings"}"#;
    let (status, _) = send(&app, Method::POST, UPDATE, Some(MASTER_KEY), enable).await;
    assert_eq!(status, StatusCode::OK);
    assert!(live.lock().await.store_model_in_db_enabled());
    disabled(&app).await;
    let ports = settings::build(&state);
    let sync = &started.model_sync.sync_port;
    sync.add_deployment().await;
    let reading = live.lock().await;
    assert!(ports.ui.config.store_model_in_db());
    drop(reading);
    let disable = r#"{"field_name":"store_model_in_db","field_value":false,"config_type":"general_settings"}"#;
    let (saved, _) = send(&app, Method::POST, UPDATE, Some(MASTER_KEY), disable).await;
    assert_eq!(saved, StatusCode::OK);
    assert!(ports.ui.config.store_model_in_db());
    sync.add_deployment().await;
    let held = live.lock().await;
    assert!(!ports.ui.config.store_model_in_db());
    disabled(&app).await;
    drop(held);
    drop(ports);
    drop(app);
    drop(state);
    shutdown(&launch, started).await;
    fixture.close_async().await.unwrap();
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
    state.settings.policy.publish(&current);
    let denied = ip_request(app, "10.0.0.2", "/api/plugins", None, StatusCode::FORBIDDEN);
    timeout(Duration::from_secs(3), denied).await.unwrap();
    drop(current);
}
