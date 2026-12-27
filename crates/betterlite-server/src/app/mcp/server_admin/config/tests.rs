#![cfg(test)]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::http::StatusCode;
use betterlite_config::sections::settings::{JsonValue, Section};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_mcp::registry::public_list::PublicMcpServers as _;
use betterlite_server_mcp::mcp::server_admin::ports::{ConfigStore as _, StoredConfig};
use betterlite_server_mcp::proxy_config_state::database::postgres::{
    READ_CONFIG_SQL, decode_section_values,
};
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use tempfile::tempdir;
use tokio::fs;
use tokio::sync::RwLock;

use super::ProxyConfig;
use crate::app::mcp::server_admin::tests::{CREATE, PUBLIC, SERVER, config, send};
use crate::routes::tests::{executor_and_shared, router};
use crate::shared_ports::tests::support::AgentDatabase;
use crate::state::ServerState;

const PUBLISH: &str = r#"{"mcp_server_ids":["docs","docs"]}"#;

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
    let stores = RoutedStores::writer_only(Arc::clone(&store));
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
    let state = Arc::new(ServerState::new(
        &loaded,
        Arc::new(executor),
        Arc::new(shared),
    ));
    let app = router(Arc::clone(&state), Router::new(), Router::new());
    send(&app, "POST", SERVER, CREATE, StatusCode::CREATED).await;
    send(&app, "POST", PUBLIC, PUBLISH, StatusCode::ACCEPTED).await;
    let registry = &state.shared.mcp_registry.servers;
    assert_eq!(registry.read().await.public_mcp_servers(), ["docs", "docs"]);
    assert_saved_rows(&store).await;
    db.close().await;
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
    let port = ProxyConfig {
        proxy: RwLock::new(Arc::new(proxy)),
        database: None,
    };
    let mut snapshot = port.get_config().await.unwrap();
    assert_eq!(snapshot, original);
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
    let text = fs::read_to_string(path).await.unwrap();
    assert_eq!(
        serde_saphyr::from_str::<StoredConfig>(&text).unwrap(),
        snapshot
    );
}
