#![cfg(test)]

use std::sync::Arc;

use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_mcp::dcr_hydration::parse_persisted_credentials;
use betterlite_mcp::registry::table::EMPTY_ROW;
use betterlite_mcp::server_build::Decryptor as _;
use betterlite_mcp::server_record::OAuth2Flow;
use betterlite_server_mcp::mcp::dcr_flows::{ClientStore as _, DcrUpdate, ServerRow};
use secrecy::SecretString;

use super::update_request;
use crate::app::mcp::state::McpState;
use crate::routes::tests::{empty_config, state_for, state_over};
use crate::shared_ports::tests::support::AgentDatabase;

const CLIENT: &str = r#"{"client_id":"docs-client","client_secret":"server-secret"}"#;

#[tokio::test]
async fn no_database_fails_all_client_operations() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let store = &mcp.oauth.flows.0.dcr.store;
    let failure = store.server_row("docs").await.unwrap_err();
    assert!(failure.message.contains("database"));
    assert_eq!(store.store_client("docs").await.unwrap_err(), failure);
    let update = DcrUpdate {
        server_id: "docs".to_owned(),
        credentials: serde_json::from_str(CLIENT).unwrap(),
        oauth2_flow: OAuth2Flow::AuthorizationCode,
        token_url: None,
    };
    assert_eq!(
        store
            .upsert_store_client("docs", &update.credentials)
            .await
            .unwrap_err(),
        failure
    );
    assert_eq!(
        store.update_server_credentials(update).await.unwrap_err(),
        failure
    );
    let row = ServerRow {
        row: EMPTY_ROW,
        credentials: None,
    };
    assert_eq!(store.refresh_registry(row).await.unwrap_err(), failure);
    assert!(!store.is_config_declared("docs"));
}

#[test]
fn dcr_update_preserves_an_omitted_token_endpoint() {
    let mut update = DcrUpdate {
        server_id: "docs".to_owned(),
        credentials: serde_json::from_str(CLIENT).unwrap(),
        oauth2_flow: OAuth2Flow::AuthorizationCode,
        token_url: None,
    };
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

#[tokio::test]
async fn config_client_is_encrypted_and_reusable() {
    let db = AgentDatabase::start().await;
    let mut config = empty_config();
    config.general_settings.cipher.signing_key = Some(SecretString::from("salt"));
    let state = state_over(
        &config,
        Some(RoutedStores::writer_only(Arc::new(db.store()))),
    );
    let mcp = McpState::shared(&state);
    let dcr = &mcp.oauth.flows.0.dcr;
    let credentials = serde_json::from_str(CLIENT).unwrap();
    dcr.store
        .upsert_store_client("docs", &credentials)
        .await
        .unwrap();
    let blob = dcr.store.store_client("docs").await.unwrap().unwrap();
    let parsed = parse_persisted_credentials(&blob).unwrap();
    let secret = parsed.client_secret.unwrap();
    assert_ne!(secret, "server-secret");
    assert_eq!(
        dcr.decryptor.decrypt(&secret, "client_secret"),
        "server-secret"
    );
    assert_eq!(dcr.decryptor.decrypt("plain", "client_id"), "plain");
    drop(mcp);
    drop(state);
    db.close().await;
}
