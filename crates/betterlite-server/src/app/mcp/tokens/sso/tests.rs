#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_http_fixture::{reply::reply, server::serve_each};
use betterlite_mcp::credential_contracts::token_endpoint_auth::TokenEndpointAuthMethod;
use betterlite_mcp::sso_assertions::assertion::SsoIdentityAssertion;
use betterlite_server_mcp::mcp::outbound_credentials::sso_assertion_refresher::client_config::SsoClientSource as _;
use chrono::{DateTime, Utc};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

use crate::app::mcp::state::McpState;
use crate::routes::tests::{empty_config, state_for, state_over};
use crate::shared_ports::tests::support::AgentDatabase;

#[rstest]
#[case::post("TRUE", TokenEndpointAuthMethod::ClientSecretPost)]
#[case::basic("false", TokenEndpointAuthMethod::ClientSecretBasic)]
#[tokio::test]
async fn generic_settings_control_renewal(
    #[case] include: &str,
    #[case] method: TokenEndpointAuthMethod,
) {
    let mut lookup = BTreeMap::from([
        ("GENERIC_CLIENT_ID".to_owned(), "web".to_owned()),
        (
            "GENERIC_TOKEN_ENDPOINT".to_owned(),
            "https://idp/token".to_owned(),
        ),
        ("GENERIC_INCLUDE_CLIENT_ID".to_owned(), include.to_owned()),
    ]);
    let incomplete = ConfigLoader {
        lookup: lookup.clone(),
    }
    .load("{}")
    .unwrap();
    let missing = McpState::shared(&state_for(&incomplete));
    let source = &missing.tokens.assertions.refresher.client_source;
    assert!(source.client().is_none());

    lookup.insert("GENERIC_CLIENT_SECRET".to_owned(), "password".to_owned());
    let config = ConfigLoader { lookup }.load("{}").unwrap();
    let mcp = McpState::shared(&state_for(&config));
    let settings = mcp
        .tokens
        .assertions
        .refresher
        .client_source
        .client()
        .unwrap();
    assert_eq!(settings.token_endpoint, "https://idp/token");
    assert_eq!(settings.client_id, "web");
    assert_eq!(settings.client_secret.expose_secret(), "password");
    assert_eq!(settings.auth_method, method);
}

#[tokio::test]
async fn fresh_assertion_reaches_the_resolver_unchanged() {
    let mcp = McpState::shared(&state_for(&empty_config()));
    let assertion = SsoIdentityAssertion {
        id_token: SecretString::from("valid"),
        refresh_token: Some(SecretString::from("renew")),
        issuer: Some("issuer".to_owned()),
        expires_at: Some(DateTime::<Utc>::MAX_UTC),
    };
    let cache = &mcp.core.sso_assertions;
    cache.set_if_unchanged("amy", &assertion, cache.epoch());
    let store = &mcp.tokens.resolver.collaborators.sso_assertion_store;
    assert!(store.fetch("ben").await.unwrap().is_none());
    let found = store.fetch("amy").await.unwrap().unwrap();
    assert_eq!(found.id_token.expose_secret(), "valid");
    assert_eq!(found.refresh_token.unwrap().expose_secret(), "renew");
    assert_eq!(found.issuer, assertion.issuer);
    assert_eq!(found.expires_at, assertion.expires_at);
    let assertions = &mcp.tokens.assertions;
    assert_eq!(assertions.skew, Duration::from_secs(60));
    assert!(assertions.access.rows.is_none());
    assert!(Arc::ptr_eq(
        &assertions.access,
        &assertions.refresher.access
    ));
}

#[tokio::test]
async fn postgres_assertions_survive_a_cold_cache() {
    let db = AgentDatabase::start().await;
    let mut config = empty_config();
    config.general_settings.cipher.signing_key = Some(SecretString::from("test-key"));
    let stores = RoutedStores::writer_only(Arc::new(db.store()));
    let state = state_over(&config, Some(stores));
    let mcp = McpState::shared(&state);
    let assertion = SsoIdentityAssertion {
        id_token: SecretString::from("saved"),
        refresh_token: None,
        issuer: None,
        expires_at: None,
    };
    let access = &mcp.tokens.assertions.access;
    access.persist("amy", &assertion).await.unwrap();
    mcp.core.sso_assertions.invalidate("amy");
    let store = &mcp.tokens.resolver.collaborators.sso_assertion_store;
    let found = store.fetch("amy").await.unwrap().unwrap();
    assert_eq!(found.id_token.expose_secret(), "saved");
    drop(mcp);
    drop(state);
    db.close().await;
}

#[tokio::test]
async fn expired_postgres_assertion_renews_and_saves_rotated_grant() {
    let body =
        r#"{"id_token":"eyJhbGciOiJSUzI1NiJ9.eyJpc3MiOiJpZHAifQ.c2ln","refresh_token":"rotated"}"#;
    let service = serve_each(vec![reply("200 OK", &[], body)]).unwrap();
    let endpoint = format!("http://{}/token", service.address);
    let lookup = BTreeMap::from([
        ("GENERIC_CLIENT_ID".to_owned(), "web".to_owned()),
        ("GENERIC_TOKEN_ENDPOINT".to_owned(), endpoint),
        ("GENERIC_CLIENT_SECRET".to_owned(), "password".to_owned()),
        ("GENERIC_INCLUDE_CLIENT_ID".to_owned(), "TRUE".to_owned()),
    ]);
    let mut config = ConfigLoader { lookup }.load("{}").unwrap();
    config.general_settings.cipher.signing_key = Some(SecretString::from("test-key"));
    let db = AgentDatabase::start().await;
    let stores = RoutedStores::writer_only(Arc::new(db.store()));
    let state = state_over(&config, Some(stores));
    let mcp = McpState::shared(&state);
    let old = SsoIdentityAssertion {
        id_token: SecretString::from("stale"),
        refresh_token: Some(SecretString::from("initial")),
        issuer: None,
        expires_at: Some(DateTime::<Utc>::UNIX_EPOCH),
    };
    let access = &mcp.tokens.assertions.access;
    access.persist("amy", &old).await.unwrap();
    let store = &mcp.tokens.resolver.collaborators.sso_assertion_store;
    let renewed = store.fetch("amy").await.unwrap().unwrap();
    assert_eq!(renewed.issuer.as_deref(), Some("idp"));
    assert_eq!(renewed.refresh_token.unwrap().expose_secret(), "rotated");
    let calls = service.finish().unwrap();
    assert!(calls[0].body.contains("client_id=web"));
    assert!(calls[0].body.contains("refresh_token=initial"));
    drop(mcp);
    drop(state);
    db.close().await;
}
