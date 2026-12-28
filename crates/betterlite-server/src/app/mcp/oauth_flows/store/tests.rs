#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_mcp::dcr_hydration::parse_persisted_credentials;
use betterlite_mcp::registry::table::EMPTY_ROW;
use betterlite_mcp::server_build::Decryptor as _;
use betterlite_mcp::server_record::OAuth2Flow;
use betterlite_server_mcp::mcp::dcr_flows::{
    ClientStore as _, DcrUpdate, DcrUpdateOutcome, ServerRow,
};
use betterlite_server_ops::server_registries::mcp::{McpRegistry, McpRegistryInputs};
use secrecy::SecretString;

use super::update_request;
use crate::app::mcp::state::McpState;
use crate::routes::tests::{empty_config, executor_and_shared, state_for};
use crate::shared_ports::tests::support::AgentDatabase;
use crate::state::ServerState;

const CLIENT: &str = r#"{"client_id":"docs-client","client_secret":"server-secret"}"#;

#[tokio::test]
async fn no_database_fails_all_client_operations() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let store = &mcp.oauth.flows.0.dcr.store;
    let failure = store.server_row("docs").await.unwrap_err();
    assert!(failure.message.contains("database"));
    assert_eq!(store.store_client("docs").await.unwrap_err(), failure);
    let mut update = DcrUpdate {
        server_id: "docs".to_owned(),
        credentials: serde_json::from_str(CLIENT).unwrap(),
        oauth2_flow: OAuth2Flow::AuthorizationCode,
        token_url: None,
    };
    let inserted = store.upsert_store_client("docs", &update.credentials).await;
    assert_eq!(inserted.unwrap_err(), failure);
    let attempted = store.update_server_credentials(update.clone()).await;
    assert_eq!(attempted.unwrap_err(), failure);
    let row = ServerRow {
        row: EMPTY_ROW,
        credentials: None,
    };
    assert_eq!(store.refresh_registry(row).await.unwrap_err(), failure);
    assert!(!store.is_config_declared("docs"));
    let (request, fields) = update_request(update.clone()).unwrap();
    assert_eq!(request.server_id.as_deref(), Some("docs"));
    assert!(fields.contains("credentials"));
    assert!(fields.contains("oauth2_flow"));
    assert!(!fields.contains("token_url"));
    update.token_url = Some("https://idp/token".to_owned());
    let (changed, supplied) = update_request(update).unwrap();
    assert_eq!(changed.token_url.as_deref(), Some("https://idp/token"));
    assert!(supplied.contains("token_url"));
}

fn storage_state(db: &AgentDatabase) -> Arc<ServerState> {
    let mut config = empty_config();
    config.general_settings.cipher.signing_key = Some(SecretString::from("salt"));
    let stores = RoutedStores::writer_only(Arc::new(db.store()));
    let (executor, mut shared) = executor_and_shared(&config, BTreeMap::new(), Some(stores));
    // The in-memory registry starts with an empty config, but the DCR writer needs the flow's cipher.
    let registry = McpRegistry::new(McpRegistryInputs {
        config: &config,
        db: shared.routed_db.clone(),
        http: Arc::new(shared.http.clone()),
        environment: &shared.environment,
        tasks: shared.http.tracker.clone(),
    });
    shared.mcp_registry = Arc::new(registry.unwrap());
    Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared),
    ))
}

#[tokio::test]
async fn config_client_is_encrypted_and_reusable() {
    let db = AgentDatabase::start().await;
    let state = storage_state(&db);
    let mcp = McpState::shared(&state);
    let dcr = &mcp.oauth.flows.0.dcr;
    let credentials = serde_json::from_str(CLIENT).unwrap();
    let store = &dcr.store;
    let saved = store.upsert_store_client("docs", &credentials).await;
    saved.unwrap();
    let blob = dcr.store.store_client("docs").await.unwrap().unwrap();
    let parsed = parse_persisted_credentials(&blob).unwrap();
    let secret = parsed.client_secret.unwrap();
    assert_ne!(secret, "server-secret");
    let clear = dcr.decryptor.decrypt(&secret, "client_secret");
    assert_eq!(clear, "server-secret");
    assert_eq!(dcr.decryptor.decrypt("plain", "client_id"), "plain");
    let insert = r#"INSERT INTO "LiteLLM_MCPServerTable" (server_id, url, mcp_access_groups)
                    VALUES ('docs', 'https://docs.test', '{}')"#;
    db.run(insert).await;
    let change = DcrUpdate {
        server_id: "docs".to_owned(),
        credentials,
        oauth2_flow: OAuth2Flow::AuthorizationCode,
        token_url: None,
    };
    let result = store.update_server_credentials(change).await.unwrap();
    assert!(matches!(result, DcrUpdateOutcome::Updated(_)));
    let row = store.server_row("docs").await.unwrap().unwrap();
    assert!(row.credentials.is_some());
    drop(mcp);
    drop(state);
    db.close().await;
}
