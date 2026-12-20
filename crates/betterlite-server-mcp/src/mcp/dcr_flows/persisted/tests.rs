#![cfg(test)]

use std::fs;
use std::path::PathBuf;

use betterlite_db::mcp_stored_contracts::MCPTokenEndpointAuthMethod;
use betterlite_models::decisions::Json;
use rstest::rstest;
use secrecy::ExposeSecret as _;

use super::{
    apply_persisted, load_store_credentials, redirect_uri_is_stale, registration_from_json,
    resolve_persisted_client, reuse_persisted_client,
};
use crate::mcp::dcr_flows::tests::testing::{
    CALLBACK, FakeDecryptor, FakeStore, SERVER, blob, current_row, json, oauth_server,
    persisted_credentials, server_row, store_failure,
};

const STALE_ROW: &str =
    r#"{"client_id":"row-client","redirect_uris":["https://old.example.test/callback"]}"#;
const OLD_CALLBACK: &str = "https://old.example.test/callback";

#[test]
fn apply_persisted_sets_the_decrypted_client() {
    let mut server = oauth_server("");
    let decryptor = FakeDecryptor::prefixed("plain-");
    let applied = apply_persisted(
        &mut server,
        &persisted_credentials(
            Some("enc-client"),
            Some("enc-secret"),
            Some("client_secret_basic"),
            None,
        ),
        &decryptor,
    );
    assert!(applied);
    assert_eq!(server.fields.client_id.as_deref(), Some("plain-enc-client"));
    assert_eq!(
        server
            .fields
            .client_secret
            .as_ref()
            .map(|secret| secret.0.0.expose_secret().to_owned()),
        Some("plain-enc-secret".to_owned())
    );
    assert_eq!(
        server.fields.token_endpoint_auth_method,
        Some(MCPTokenEndpointAuthMethod::ClientSecretBasic)
    );
    assert_eq!(
        decryptor.calls.entries(),
        vec![
            "client_id:enc-client".to_owned(),
            "client_secret:enc-secret".to_owned()
        ]
    );
}

#[test]
fn apply_persisted_refuses_an_empty_client_id() {
    let mut server = oauth_server("");
    let applied = apply_persisted(
        &mut server,
        &persisted_credentials(Some(""), None, None, None),
        &FakeDecryptor::default(),
    );
    assert!(!applied);
    assert_eq!(server.fields.client_id, None);
}

#[test]
fn apply_persisted_leaves_an_unknown_auth_method_null() {
    let mut server = oauth_server("");
    let applied = apply_persisted(
        &mut server,
        &persisted_credentials(Some("client"), None, Some("private_key_jwt"), None),
        &FakeDecryptor::default(),
    );
    assert!(applied);
    assert_eq!(server.fields.token_endpoint_auth_method, None);
}

#[tokio::test]
async fn a_row_resolves_without_reading_the_store() {
    let store = FakeStore::default()
        .with_row(current_row())
        .config_declared();
    let (row, persisted) = resolve_persisted_client(&store, SERVER).await;
    assert!(row.is_some());
    assert_eq!(persisted.unwrap().client_id.as_deref(), Some("row-client"));
    let calls = store.calls.entries();
    assert!(!calls.iter().any(|call| call.starts_with("store_client")));
    assert!(!calls.iter().any(|call| call.starts_with("config")));
}

#[tokio::test]
async fn a_row_without_a_client_id_never_falls_back_to_the_store() {
    let mut store = FakeStore::default()
        .with_row(server_row(SERVER, Some(r#"{"client_secret":"x"}"#)))
        .config_declared();
    store.store_blob = Some(blob(r#"{"client_id":"store-client"}"#));
    let (row, persisted) = resolve_persisted_client(&store, SERVER).await;
    assert!(row.is_some());
    assert!(persisted.is_none());
    assert!(
        !store
            .calls
            .entries()
            .iter()
            .any(|call| call.starts_with("store_client"))
    );
}

#[tokio::test]
async fn a_rowless_config_server_reads_the_store() {
    let mut store = FakeStore::default().config_declared();
    store.store_blob = Some(blob(r#"{"client_id":"store-client"}"#));
    let (row, persisted) = resolve_persisted_client(&store, SERVER).await;
    assert!(row.is_none());
    assert_eq!(
        persisted.unwrap().client_id.as_deref(),
        Some("store-client")
    );
    assert!(
        store
            .calls
            .entries()
            .contains(&format!("store_client {SERVER}"))
    );
}

#[tokio::test]
async fn a_rowless_temp_server_reads_nothing() {
    let store = FakeStore::default();
    let (row, persisted) = resolve_persisted_client(&store, SERVER).await;
    assert!(row.is_none());
    assert!(persisted.is_none());
    assert_eq!(
        store.calls.entries(),
        vec![format!("row {SERVER}"), format!("config {SERVER}")]
    );
}

#[tokio::test]
async fn a_row_read_failure_gives_no_client() {
    let store = FakeStore::default().with_row_error(store_failure("the database is down"));
    let (row, persisted) = resolve_persisted_client(&store, SERVER).await;
    assert!(row.is_none());
    assert!(persisted.is_none());
}

#[tokio::test]
async fn a_store_read_failure_gives_no_client() {
    let mut store = FakeStore::default().config_declared();
    store.store_error = Some(store_failure("the database is down"));
    let (row, persisted) = resolve_persisted_client(&store, SERVER).await;
    assert!(row.is_none());
    assert!(persisted.is_none());
}

#[tokio::test]
async fn store_credentials_without_a_client_id_are_dropped() {
    let mut store = FakeStore::default().config_declared();
    store.store_blob = Some(blob(r#"{"client_id":"","client_secret":"x"}"#));
    assert!(load_store_credentials(&store, SERVER).await.is_none());
}

#[tokio::test]
async fn reuse_sets_the_client_and_refreshes_the_row() {
    let store = FakeStore::default().with_row(current_row());
    let mut server = oauth_server("");
    let reused = reuse_persisted_client(
        &store,
        &FakeDecryptor::default(),
        &mut server,
        Some(CALLBACK),
    )
    .await;
    assert!(reused);
    assert_eq!(server.fields.client_id.as_deref(), Some("row-client"));
    assert_eq!(store.recorded_refreshes(), vec![SERVER.to_owned()]);
}

#[tokio::test]
async fn reuse_refuses_a_callback_the_client_was_not_registered_for() {
    let store = FakeStore::default().with_row(server_row(SERVER, Some(STALE_ROW)));
    let mut server = oauth_server("");
    let reused = reuse_persisted_client(
        &store,
        &FakeDecryptor::default(),
        &mut server,
        Some("https://new.example.test/callback"),
    )
    .await;
    assert!(!reused);
    assert_eq!(server.fields.client_id, None);
    assert!(store.recorded_refreshes().is_empty());
}

#[tokio::test]
async fn reuse_skips_the_redirect_check_without_a_current_callback() {
    let store = FakeStore::default().with_row(server_row(SERVER, Some(STALE_ROW)));
    let mut server = oauth_server("");
    let reused = reuse_persisted_client(&store, &FakeDecryptor::default(), &mut server, None).await;
    assert!(reused);
    assert_eq!(server.fields.client_id.as_deref(), Some("row-client"));
}

#[tokio::test]
async fn reuse_keeps_a_client_with_no_recorded_redirects() {
    let store =
        FakeStore::default().with_row(server_row(SERVER, Some(r#"{"client_id":"legacy-client"}"#)));
    let mut server = oauth_server("");
    let reused = reuse_persisted_client(
        &store,
        &FakeDecryptor::default(),
        &mut server,
        Some(CALLBACK),
    )
    .await;
    assert!(reused);
}

#[tokio::test]
async fn reuse_survives_a_registry_refresh_failure() {
    let mut store = FakeStore::default().with_row(current_row());
    store.refresh_error = Some(store_failure("the registry is busy"));
    let mut server = oauth_server("");
    let reused = reuse_persisted_client(
        &store,
        &FakeDecryptor::default(),
        &mut server,
        Some(CALLBACK),
    )
    .await;
    assert!(reused);
    assert_eq!(server.fields.client_id.as_deref(), Some("row-client"));
}

#[tokio::test]
async fn reuse_without_credentials_is_false() {
    let store = FakeStore::default();
    let mut server = oauth_server("");
    assert!(
        !reuse_persisted_client(
            &store,
            &FakeDecryptor::default(),
            &mut server,
            Some(CALLBACK)
        )
        .await
    );
    assert_eq!(server.fields.client_id, None);
}

#[tokio::test]
async fn stale_is_false_without_credentials() {
    assert!(!redirect_uri_is_stale(&FakeStore::default(), SERVER, CALLBACK).await);
}

#[tokio::test]
async fn stale_is_true_for_a_mismatched_callback() {
    let store = FakeStore::default().with_row(server_row(SERVER, Some(STALE_ROW)));
    assert!(redirect_uri_is_stale(&store, SERVER, CALLBACK).await);
    assert!(!redirect_uri_is_stale(&store, SERVER, OLD_CALLBACK).await);
}

#[test]
fn registration_from_json_keeps_the_three_members() {
    let registration = registration_from_json(&json(
        r#"{"client_id":"client","client_secret":"secret","token_endpoint_auth_method":"client_secret_post","extra":1}"#,
    ))
    .unwrap();
    assert_eq!(registration.client_id, "client");
    assert_eq!(
        registration
            .client_secret
            .as_ref()
            .map(|secret| secret.expose_secret().to_owned()),
        Some("secret".to_owned())
    );
    assert_eq!(
        registration.token_endpoint_auth_method.as_deref(),
        Some("client_secret_post")
    );
}

#[test]
fn registration_from_json_treats_a_null_secret_and_method_as_absent() {
    let registration = registration_from_json(&json(
        r#"{"client_id":"client","client_secret":null,"token_endpoint_auth_method":null}"#,
    ))
    .unwrap();
    assert!(registration.client_secret.is_none());
    assert!(registration.token_endpoint_auth_method.is_none());
}

#[test]
fn registration_from_json_refuses_a_body_that_is_not_an_object() {
    assert!(registration_from_json(&json("[1]")).is_none());
    assert!(registration_from_json(&json(r#""not json""#)).is_none());
}

#[rstest]
fn replays_the_dcr_registration_body_corpus(
    #[files("fuzz/corpus/dcr_registration_body/*")] path: PathBuf,
) {
    let text = fs::read_to_string(path).expect("the corpus seed reads as UTF-8");
    let Ok(value) = serde_json::from_str::<Json>(&text) else {
        return;
    };
    let _registration = registration_from_json(&value);
}
