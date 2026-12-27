#![cfg(test)]

use std::collections::BTreeMap;
use std::future::pending;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::http::StatusCode;
use betterlite_config::sections::settings::settings_store::Resolution;
use betterlite_config::sections::settings::{JsonValue, Section};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_mcp::registry::public_list::PublicMcpServers as _;
use betterlite_server_mcp::mcp::server_admin::ports::{ConfigStore as _, StoredConfig};
use betterlite_server_mcp::proxy_config_state::database::postgres::{
    READ_CONFIG_SQL, decode_section_values,
};
use betterlite_server_mcp::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_ops::config_overlay_port::{ConfigOverlayPort, ConfigOverlayPortError};
use tempfile::tempdir;
use tokio::fs;
use tokio::time::timeout;

use super::ProxyConfig;
use crate::app::mcp::server_admin::tests::{CREATE, PUBLIC, SERVER, config, send};
use crate::routes::tests::{executor_and_shared, router, state_for};
use crate::shared_ports::tests::support::AgentDatabase;
use crate::state::ServerState;

const PUBLISH: &str = r#"{"mcp_server_ids":["docs","docs"]}"#;

fn publication_state(store: Arc<PostgresStore>) -> Arc<ServerState> {
    let stores = RoutedStores::writer_only(store);
    let loaded = config();
    let (executor, mut shared) =
        executor_and_shared(&loaded, BTreeMap::new(), Some(stores.clone()));
    shared.mcp_registry.attach_database(stores).unwrap();
    let mut proxy = ProxyConfigState::new(PathBuf::new(), true);
    proxy.snapshot = serde_json::from_str(
        r#"{"environment_variables":{"KEEP":"changed"},"litellm_settings":null}"#,
    )
    .unwrap();
    shared.proxy_config = Arc::new(proxy);
    Arc::new(ServerState::new(
        &loaded,
        Arc::new(executor),
        Arc::new(shared),
    ))
}

#[tokio::test]
async fn publication_persists_only_the_list_and_updates_the_shared_registry() {
    let db = AgentDatabase::start().await;
    db.run(
        r#"INSERT INTO "LiteLLM_Config" (param_name, param_value) VALUES
        ('environment_variables', '{"KEEP":"original"}'),
        ('litellm_settings', '{"unrelated":true}')"#,
    )
    .await;
    let store = Arc::new(db.store());
    let state = publication_state(Arc::clone(&store));
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    send(&app, "POST", SERVER, CREATE, StatusCode::CREATED).await;
    send(&app, "POST", PUBLIC, PUBLISH, StatusCode::ACCEPTED).await;
    let registry = &state.shared.mcp_registry.servers;
    assert_eq!(registry.read().await.public_mcp_servers(), ["docs", "docs"]);
    assert_saved_rows(&store).await;
    db.close().await;
}

#[tokio::test]
async fn clearing_twice_overrides_an_intervening_database_publication() {
    let db = AgentDatabase::start().await;
    let store = Arc::new(db.store());
    let state = publication_state(Arc::clone(&store));
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    let clear = r#"{"mcp_server_ids":[]}"#;
    send(&app, "POST", PUBLIC, clear, StatusCode::ACCEPTED).await;
    db.run(
        r#"UPDATE "LiteLLM_Config" SET param_value = '{"public_mcp_servers":["docs"],"drop_params":true}'
        WHERE param_name = 'litellm_settings'"#,
    )
    .await;
    send(&app, "POST", PUBLIC, clear, StatusCode::ACCEPTED).await;
    let client = store.session().await.unwrap();
    let row = client
        .query_one(READ_CONFIG_SQL, &[&"litellm_settings"])
        .await
        .unwrap();
    let saved = decode_section_values(Section::LitellmSettings, &row.get::<_, String>(0)).unwrap();
    let expected: StoredConfig =
        serde_json::from_str(r#"{"drop_params":true,"public_mcp_servers":[]}"#).unwrap();
    assert_eq!(saved, expected);
    drop(client);
    let live = state.shared.config_sync.live_config.lock().await;
    assert_eq!(
        live.litellm_settings.resolution("public_mcp_servers"),
        Resolution::Db(&JsonValue::Array(Vec::new()))
    );
    assert_eq!(live.litellm_settings.resolved(), expected);
    assert_eq!(
        live.snapshot["litellm_settings"],
        serde_json::to_value(expected).unwrap()
    );
    drop(live);
    db.close().await;
}

enum Reload {
    Loaded(ConfigWithBaseline),
    Failed,
    Stalled,
}

#[async_trait]
impl ConfigOverlayPort for Reload {
    async fn reload_config(&self) -> Result<ConfigWithBaseline, ConfigOverlayPortError> {
        match self {
            Self::Loaded(config) => Ok(config.clone()),
            Self::Failed => Err(ConfigOverlayPortError::Reload),
            Self::Stalled => pending().await,
        }
    }

    async fn serve_pass_through_endpoints(
        &self,
        _db_endpoints: &[JsonValue],
    ) -> Result<(), ConfigOverlayPortError> {
        Err(ConfigOverlayPortError::PassThrough)
    }
}

#[tokio::test]
async fn publication_uses_the_overlay_and_propagates_reload_failure() {
    let state = state_for(&config());
    let loaded: StoredConfig =
        serde_json::from_str(r#"{"litellm_settings":{"public_mcp_servers":["docs"]}}"#).unwrap();
    let mut port = ProxyConfig {
        proxy: Arc::clone(&state.shared.proxy_config),
        live: Arc::clone(&state.shared.config_sync.live_config),
        overlay: Arc::new(Reload::Loaded(ConfigWithBaseline::with_baseline(
            loaded.clone(),
            loaded.clone(),
        ))),
        database: None,
    };
    assert_eq!(port.get_config().await.unwrap(), loaded);
    port.overlay = Arc::new(Reload::Failed);
    let error = port.get_config().await.unwrap_err();
    assert!(error.to_string().contains("reload"));
}

#[tokio::test(start_paused = true)]
async fn stalled_config_reload_returns_408_through_key_auth() {
    let loaded = config();
    let (executor, mut shared) = executor_and_shared(&loaded, BTreeMap::new(), None);
    shared.config_sync.config_overlay = Arc::new(Reload::Stalled);
    let state = Arc::new(ServerState::new(
        &loaded,
        Arc::new(executor),
        Arc::new(shared),
    ));
    let app = router(state, Router::new(), Router::new());
    let request = send(&app, "POST", PUBLIC, PUBLISH, StatusCode::REQUEST_TIMEOUT);
    let body = timeout(Duration::from_secs(31), request).await.unwrap();
    assert!(str::from_utf8(&body).unwrap().contains("request timed out"));
}

async fn assert_saved_rows(store: &PostgresStore) {
    let client = store.session().await.unwrap();
    let row = client
        .query_one(READ_CONFIG_SQL, &[&"litellm_settings"])
        .await
        .unwrap();
    let saved = decode_section_values(Section::LitellmSettings, &row.get::<_, String>(0)).unwrap();
    let expected: StoredConfig =
        serde_json::from_str(r#"{"unrelated":true,"public_mcp_servers":["docs","docs"]}"#).unwrap();
    assert_eq!(saved, expected);
    let env = client
        .query_one(READ_CONFIG_SQL, &[&"environment_variables"])
        .await
        .unwrap();
    let vars =
        decode_section_values(Section::EnvironmentVariables, &env.get::<_, String>(0)).unwrap();
    assert_eq!(vars["KEEP"].as_str(), Some("original"));
}

#[tokio::test]
async fn file_save_preserves_the_proxy_snapshot_without_a_database() {
    let folder = tempdir().unwrap();
    let path = folder.path().join("proxy.yaml");
    let mut proxy = ProxyConfigState::new(path.clone(), true);
    let original: StoredConfig =
        serde_json::from_str(r#"{"model_list":[],"litellm_settings":{"drop_params":true}}"#)
            .unwrap();
    proxy.replace_snapshot(&original);
    let state = state_for(&config());
    let port = ProxyConfig {
        proxy: Arc::new(proxy),
        live: Arc::clone(&state.shared.config_sync.live_config),
        overlay: Arc::clone(&state.shared.config_sync.config_overlay),
        database: None,
    };
    let mut snapshot = port.get_config().await.unwrap();
    assert_eq!(snapshot, original);
    let missing = port.save_config(snapshot.clone()).await.unwrap_err();
    assert!(missing.to_string().contains("public_mcp_servers"));
    let section = snapshot
        .get_mut("litellm_settings")
        .unwrap()
        .as_object_mut()
        .unwrap();
    section.insert(
        "public_mcp_servers".to_owned(),
        JsonValue::Array(Vec::new()),
    );
    port.save_config(snapshot.clone()).await.unwrap();
    assert_eq!(port.get_config().await.unwrap(), snapshot);
    assert_eq!(
        state.shared.config_sync.live_config.lock().await.snapshot(),
        snapshot
    );
    let text = fs::read_to_string(path).await.unwrap();
    assert_eq!(
        serde_saphyr::from_str::<StoredConfig>(&text).unwrap(),
        snapshot
    );
}
