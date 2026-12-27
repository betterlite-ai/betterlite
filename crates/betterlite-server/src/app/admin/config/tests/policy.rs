use std::collections::{BTreeMap, BTreeSet};
use std::future::pending;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::{
    Router,
    http::{Method, StatusCode},
};
use betterlite_config::sections::settings::{DbRow, JsonValue, Section};
use betterlite_server_mcp::proxy_config_state::database::SectionWrite;
use betterlite_server_mcp::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server_ops::config_overlay_port::{ConfigOverlayPort, ConfigOverlayPortError};
use futures_util::future::{Either, select};
use secrecy::ExposeSecret as _;
use tokio::sync::Notify;
use tokio::time::timeout;

use super::super::persistence;
use super::super::settings::SettingsSlot;
use super::live::ip_request;
use super::{
    MASTER, MASTER_KEY, ServerState, config, database, outputs_with, routes, send, started_service,
    with_overlay,
};

const UPDATE: &str = "/config/field/update";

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
    {
        let mut current = state.shared.config_sync.live_config.lock().await;
        current.general_settings.load_yaml(BTreeMap::new());
        let ips = serde_json::from_str(r#"{"allowed_ips":["10.0.0.2"]}"#).unwrap();
        current
            .general_settings
            .apply_db_row(DbRow::GeneralSettings, ips);
        state.shared.config_sync.policy.publish(&current);
    }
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
    let environment = BTreeMap::from([("FEATURE".to_owned(), JsonValue::Bool(true))]);
    let sealed = db.store.seal_environment(&environment).unwrap();
    assert_eq!(sealed, environment);
    db.store
        .merge_environment_variables(&sealed, &BTreeSet::new())
        .await
        .unwrap();
    let saved = db
        .rows
        .config_param("environment_variables")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(saved.get("FEATURE"), environment.get("FEATURE"));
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
