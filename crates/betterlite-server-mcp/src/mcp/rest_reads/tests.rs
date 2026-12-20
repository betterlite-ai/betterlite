#![cfg(test)]
use super::lazy_rows::LazyRows;
use super::{LiveRestReads, map_credentials, map_resolution, map_store};
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::mcp::table_access::types::McpTableError;
use betterlite_db::mcp_user_credentials::rows::CredentialRows as _;
use betterlite_db::mcp_user_credentials::types::{CredentialError, OAuthCredentialPayload};
use betterlite_db::oauth_token_resolution::TokenResolutionError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_mcp::rest_access::error::RestAccessError;
use betterlite_mcp::rest_access::user_tokens::UserTokenReads as _;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use std::sync::Mutex;
const NO_DB: &str = "Database not connected. Connect a database to use OAuth2 MCP tools.";
mod support;
use support::{Fake, cipher, payload, server};

#[test]
fn maps_store_results_and_failures() {
    map_store::<()>(Ok(())).unwrap();
    let error = CredentialError::MissingField {
        field: "test-field",
    };
    assert_eq!(
        map_store::<()>(Err(error)).unwrap_err(),
        RestAccessError::Port("the stored credential row has no test-field text field".to_owned())
    );
    assert_eq!(
        map_store::<()>(Err(support::no_database())).unwrap_err(),
        RestAccessError::Port(NO_DB.to_owned())
    );
    assert!(map_resolution(Ok(None)).unwrap().is_none());
    assert_eq!(
        map_resolution(Err(
            TokenResolutionError::Credential(support::no_database())
        ))
        .err()
        .unwrap(),
        RestAccessError::Port(NO_DB.to_owned())
    );
    assert_eq!(
        map_resolution(Err(TokenResolutionError::Table(support::table_error())))
            .err()
            .unwrap(),
        RestAccessError::Port("the stored MCP server row has no server_id".to_owned())
    );
}

#[test]
fn keeps_server_ids_and_payloads() {
    let mut tagged = payload();
    tagged.server_id = Some("test-id".to_owned());
    let rows =
        map_credentials(Ok(vec![tagged.clone(), OAuthCredentialPayload::default()])).unwrap();
    assert_eq!(rows.len(), 1);
    let (id, value) = rows.first().unwrap();
    assert_eq!(id, "test-id");
    assert_eq!(
        serde_json::to_string(value).unwrap(),
        serde_json::to_string(&tagged).unwrap()
    );
    assert!(
        map_credentials(Err(CredentialError::MissingField {
            field: "test-field"
        }))
        .is_err()
    );
}

#[tokio::test]
async fn live_reads_and_resolves_without_database() {
    let fake = Fake::default();
    let cipher = cipher();
    let live = LiveRestReads {
        credentials: None::<&Fake>,
        cipher: &cipher,
        resolver: fake.resolver(),
    };
    assert_eq!(
        live.stored_credential("test-user", "test-id")
            .await
            .err()
            .unwrap(),
        RestAccessError::Port(NO_DB.to_owned())
    );
    assert_eq!(
        live.user_credentials("test-user").await.err().unwrap(),
        RestAccessError::Port(NO_DB.to_owned())
    );
    let value = live
        .valid_token("test-user", &server(), Some(payload()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(value.access_token.unwrap().expose_secret(), "test-token");
    assert!(
        live.valid_token("test-user", &server(), None)
            .await
            .unwrap()
            .is_none()
    );
    assert!(fake.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn live_calls_real_storage_functions() {
    let fake = Fake::default();
    let cipher = cipher();
    let live = LiveRestReads {
        credentials: Some(&fake),
        cipher: &cipher,
        resolver: fake.resolver(),
    };
    assert_eq!(
        live.stored_credential("test-user", "test-id")
            .await
            .unwrap()
            .unwrap()
            .access_token
            .unwrap()
            .expose_secret(),
        "test-token"
    );
    let rows = live.user_credentials("test-user").await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows.first().unwrap().0, "test-id");
    assert_eq!(
        *fake.calls.lock().unwrap(),
        ["get:test-user:test-id", "list:test-user"]
    );
}

#[tokio::test]
async fn live_store_failures_are_ports() {
    let fake = Fake {
        calls: Mutex::new(Vec::new()),
        fail: true,
        deny_binding: false,
        stored: Mutex::new(None),
    };
    let cipher = cipher();
    let live = LiveRestReads {
        credentials: Some(&fake),
        cipher: &cipher,
        resolver: fake.resolver(),
    };
    assert_eq!(
        live.stored_credential("test-user", "test-id")
            .await
            .err()
            .unwrap(),
        RestAccessError::Port("the stored MCP server row has no server_id".to_owned())
    );
    assert_eq!(
        live.user_credentials("test-user").await.err().unwrap(),
        RestAccessError::Port("the stored MCP server row has no server_id".to_owned())
    );
}

#[tokio::test]
async fn refresh_uses_store_only_when_needed() {
    let fake = Fake::default();
    let cipher = cipher();
    let live = LiveRestReads {
        credentials: Some(&fake),
        cipher: &cipher,
        resolver: fake.resolver(),
    };
    let mut expired = payload();
    expired.expires_at = Some("2020-01-01T00:00:00Z".to_owned());
    let token = live
        .valid_token("test-user", &server(), Some(expired))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        token.identity_binding_proof.as_deref(),
        Some("test-refreshed-proof")
    );
    assert_eq!(
        token.access_token.unwrap().expose_secret(),
        "test-refreshed"
    );
    assert_eq!(
        *fake.calls.lock().unwrap(),
        [
            "build:test-id",
            "post:https://test.example/token",
            "enforce:test-user",
            "save:test-user:test-id",
            "get:test-user:test-id"
        ]
    );
}

#[tokio::test]
async fn refresh_reports_missing_database() {
    let fake = Fake::default();
    let cipher = cipher();
    let mut expired = payload();
    expired.expires_at = Some("2020-01-01T00:00:00Z".to_owned());
    let offline = LiveRestReads {
        credentials: None::<&Fake>,
        cipher: &cipher,
        resolver: fake.resolver(),
    };
    assert_eq!(
        offline
            .valid_token("test-user", &server(), Some(expired))
            .await
            .err()
            .unwrap(),
        RestAccessError::Port(NO_DB.to_owned())
    );
}

#[tokio::test]
async fn lazy_delete_preserves_the_port_contract() {
    let offline = LazyRows::<Fake>(None);
    assert!(matches!(
        offline.delete_credential("test-user", "test-id").await,
        Err(McpTableError::Database(DbError::NoDbConnected))
    ));
    let fake = Fake::default();
    LazyRows(Some(&fake))
        .delete_credential("test-user", "test-id")
        .await
        .unwrap();
    assert_eq!(*fake.calls.lock().unwrap(), ["delete:test-user:test-id"]);
}

#[test]
fn nested_database_errors_keep_the_rest_message() {
    let nested = CredentialError::Table(McpTableError::Table(TableError::Database(
        DbError::NoDbConnected,
    )));
    let expected = RestAccessError::Port(
        "Database not connected. Connect a database to use OAuth2 MCP tools.".to_owned(),
    );
    assert_eq!(map_store::<()>(Err(nested)).unwrap_err(), expected);
    let direct = TokenResolutionError::Table(McpTableError::Database(DbError::NoDbConnected));
    assert_eq!(map_resolution(Err(direct)).err().unwrap(), expected);
}

#[rstest]
#[case::matched(false)]
#[case::mismatch(true)]
#[tokio::test]
async fn forwards_binding_proof(#[case] deny_binding: bool) {
    let fake = Fake {
        calls: Mutex::new(Vec::new()),
        fail: false,
        stored: Mutex::new(None),
        deny_binding,
    };
    let cipher = cipher();
    let live = LiveRestReads {
        credentials: None::<&Fake>,
        cipher: &cipher,
        resolver: fake.resolver(),
    };
    let mut record = server();
    record.fields.oauth_identity_binding = Some(
        serde_json::from_str(
            r#"{"mode":"enforce","issuer":"https://test.example","audiences":["test-audience"]}"#,
        )
        .unwrap(),
    );
    let mut credential = payload();
    credential.identity_binding_proof = Some("test-proof".to_owned());
    let result = live
        .valid_token("test-user", &record, Some(credential))
        .await
        .unwrap();
    assert_eq!(result.is_none(), deny_binding);
    assert_eq!(
        *fake.calls.lock().unwrap(),
        ["proof:test-user:test-id:Some(\"test-proof\")"]
    );
}
