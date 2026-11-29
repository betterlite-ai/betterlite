#![cfg(test)]

use betterlite_db::mcp_stored_contracts::MCPTokenEndpointAuthMethod;
use betterlite_mcp::server_record::OAuth2Flow;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rstest::rstest;

use super::persist_registration;
use crate::mcp::dcr_flows::DcrUpdateOutcome;
use crate::mcp::dcr_flows::persisted::PersistOutcome;
use crate::mcp::dcr_flows::tests::testing::{
    CALLBACK, FakeDecryptor, FakeStore, SERVER, current_row, json, oauth_server, server,
    server_row, store_failure,
};

const TOKEN_URL: &str = "https://idp.example.test/token";

#[tokio::test]
async fn persist_skips_client_forwarded_servers() {
    let store = FakeStore::default();
    let mut server = server(SERVER, r#","auth_type":"true_passthrough""#);
    let outcome = persist_registration(
        &store,
        &FakeDecryptor::default(),
        &mut server,
        &json(r#"{"client_id":"upstream-client"}"#),
        CALLBACK,
    )
    .await;
    assert_eq!(outcome, PersistOutcome::Skipped);
    assert!(store.calls.entries().is_empty());
}

#[rstest]
#[case::not_an_object("[1]")]
#[case::no_client_id(r#"{"client_secret":"x"}"#)]
#[case::client_id_not_text(r#"{"client_id":5}"#)]
#[case::secret_not_text(r#"{"client_id":"c","client_secret":5}"#)]
#[case::method_not_text(r#"{"client_id":"c","token_endpoint_auth_method":5}"#)]
#[tokio::test]
async fn persist_fails_on_an_unusable_registration(#[case] body: &str) {
    let store = FakeStore::default();
    let mut server = oauth_server("");
    let outcome = persist_registration(
        &store,
        &FakeDecryptor::default(),
        &mut server,
        &json(body),
        CALLBACK,
    )
    .await;
    assert_eq!(outcome, PersistOutcome::Failed);
    assert!(store.recorded_updates().is_empty());
}

#[rstest]
#[case::basic(
    Some("client_secret_basic"),
    Some(MCPTokenEndpointAuthMethod::ClientSecretBasic)
)]
#[case::post(Some("client_secret_post"), None)]
#[case::unknown(Some("private_key_jwt"), None)]
#[case::absent_null(None, None)]
#[tokio::test]
async fn persist_keeps_only_the_exact_client_secret_basic_method(
    #[case] method: Option<&str>,
    #[case] expected: Option<MCPTokenEndpointAuthMethod>,
) {
    let store = FakeStore::default();
    let mut server = oauth_server(&format!(r#","token_url":"{TOKEN_URL}""#));
    let mut fields = IndexMap::new();
    fields.insert(
        "client_id".to_owned(),
        Json::Text("upstream-client".to_owned()),
    );
    if let Some(auth_method) = method {
        fields.insert(
            "token_endpoint_auth_method".to_owned(),
            Json::Text(auth_method.to_owned()),
        );
    }
    let registration = Json::Object(fields);
    let outcome = persist_registration(
        &store,
        &FakeDecryptor::default(),
        &mut server,
        &registration,
        CALLBACK,
    )
    .await;
    assert_eq!(outcome, PersistOutcome::Persisted);
    let updates = store.recorded_updates();
    assert_eq!(updates.len(), 1);
    let update = &updates[0];
    assert_eq!(update.server_id, SERVER);
    assert_eq!(update.oauth2_flow, OAuth2Flow::AuthorizationCode);
    assert_eq!(update.token_url.as_deref(), Some(TOKEN_URL));
    assert_eq!(
        update.credentials.client_id,
        Some(Some("upstream-client".to_owned()))
    );
    assert_eq!(
        update.credentials.token_endpoint_auth_method,
        Some(expected)
    );
    assert_eq!(
        update.credentials.redirect_uris,
        Some(Some(vec![CALLBACK.to_owned()]))
    );
    assert!(matches!(update.credentials.client_secret, Some(None)));
    assert_eq!(server.fields.client_id.as_deref(), Some("upstream-client"));
}

#[tokio::test]
async fn persist_omits_the_token_url_when_the_server_has_none() {
    let store = FakeStore::default();
    let mut server = oauth_server("");
    persist_registration(
        &store,
        &FakeDecryptor::default(),
        &mut server,
        &json(r#"{"client_id":"upstream-client"}"#),
        CALLBACK,
    )
    .await;
    assert_eq!(store.recorded_updates()[0].token_url, None);
}

#[tokio::test]
async fn persist_reuses_a_stored_client() {
    let store = FakeStore::default().with_row(current_row());
    let mut server = oauth_server("");
    let outcome = persist_registration(
        &store,
        &FakeDecryptor::default(),
        &mut server,
        &json(r#"{"client_id":"new-client"}"#),
        CALLBACK,
    )
    .await;
    assert_eq!(outcome, PersistOutcome::Reused);
    assert!(store.recorded_updates().is_empty());
    assert_eq!(server.fields.client_id.as_deref(), Some("row-client"));
}

#[tokio::test]
async fn persist_refreshes_the_updated_row() {
    let store = FakeStore::default().with_update(DcrUpdateOutcome::Updated(Box::new(server_row(
        SERVER, None,
    ))));
    let mut server = oauth_server("");
    let outcome = persist_registration(
        &store,
        &FakeDecryptor::default(),
        &mut server,
        &json(r#"{"client_id":"upstream-client"}"#),
        CALLBACK,
    )
    .await;
    assert_eq!(outcome, PersistOutcome::Persisted);
    assert_eq!(store.recorded_refreshes(), vec![SERVER.to_owned()]);
    assert!(store.recorded_upserts().is_empty());
    assert_eq!(server.fields.client_id, None);
}

#[tokio::test]
async fn persist_reports_a_registry_refresh_failure() {
    let mut store = FakeStore::default().with_update(DcrUpdateOutcome::Updated(Box::new(
        server_row(SERVER, None),
    )));
    store.refresh_error = Some(store_failure("the registry is busy"));
    let mut server = oauth_server("");
    let outcome = persist_registration(
        &store,
        &FakeDecryptor::default(),
        &mut server,
        &json(r#"{"client_id":"upstream-client"}"#),
        CALLBACK,
    )
    .await;
    assert_eq!(outcome, PersistOutcome::Failed);
}

#[rstest]
#[case::not_found(DcrUpdateOutcome::NotFound)]
#[case::identifier_conflict(DcrUpdateOutcome::IdentifierConflict)]
#[tokio::test]
async fn persist_falls_back_to_the_store_for_a_config_server(#[case] outcome: DcrUpdateOutcome) {
    let store = FakeStore::default().with_update(outcome).config_declared();
    let mut server = oauth_server("");
    let result = persist_registration(
        &store,
        &FakeDecryptor::default(),
        &mut server,
        &json(
            r#"{"client_id":"upstream-client","token_endpoint_auth_method":"client_secret_basic"}"#,
        ),
        CALLBACK,
    )
    .await;
    assert_eq!(result, PersistOutcome::Persisted);
    let upserts = store.recorded_upserts();
    assert_eq!(upserts.len(), 1);
    assert_eq!(upserts[0].0, SERVER);
    assert_eq!(
        upserts[0].1.client_id,
        Some(Some("upstream-client".to_owned()))
    );
    assert_eq!(server.fields.client_id.as_deref(), Some("upstream-client"));
    assert_eq!(
        server.fields.token_endpoint_auth_method,
        Some(MCPTokenEndpointAuthMethod::ClientSecretBasic)
    );
}

#[tokio::test]
async fn persist_overlays_a_temp_server_in_memory_only() {
    let store = FakeStore::default();
    let mut server = oauth_server("");
    let result = persist_registration(
        &store,
        &FakeDecryptor::default(),
        &mut server,
        &json(r#"{"client_id":"upstream-client"}"#),
        CALLBACK,
    )
    .await;
    assert_eq!(result, PersistOutcome::Persisted);
    assert!(store.recorded_upserts().is_empty());
    assert_eq!(server.fields.client_id.as_deref(), Some("upstream-client"));
}

#[tokio::test]
async fn persist_reports_an_update_failure_without_overlaying_the_client() {
    let store = FakeStore {
        update_error: Some(store_failure("the database is down")),
        ..FakeStore::default()
    };
    let mut server = oauth_server("");
    let outcome = persist_registration(
        &store,
        &FakeDecryptor::default(),
        &mut server,
        &json(r#"{"client_id":"upstream-client"}"#),
        CALLBACK,
    )
    .await;
    assert_eq!(outcome, PersistOutcome::Failed);
    assert_eq!(server.fields.client_id, None);
}

#[tokio::test]
async fn persist_reports_an_upsert_failure_without_overlaying_the_client() {
    let mut store = FakeStore::default().config_declared();
    store.upsert_error = Some(store_failure("the database is down"));
    let mut server = oauth_server("");
    let outcome = persist_registration(
        &store,
        &FakeDecryptor::default(),
        &mut server,
        &json(r#"{"client_id":"upstream-client"}"#),
        CALLBACK,
    )
    .await;
    assert_eq!(outcome, PersistOutcome::Failed);
    assert_eq!(server.fields.client_id, None);
}
