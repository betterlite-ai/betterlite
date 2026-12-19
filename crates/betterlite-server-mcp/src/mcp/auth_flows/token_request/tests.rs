#![cfg(test)]

use axum::http::StatusCode;
use betterlite_mcp::credential_contracts::token_endpoint_auth::TokenEndpointClientAuth;
use betterlite_models::decisions::Json;
use secrecy::{ExposeSecret as _, SecretString};

use super::{client_auth, credential_source};
use crate::mcp::auth_flows::tests::testing::{flow_server, stored_client_server, token_args};
use crate::mcp::dcr_flows::CredentialSource;
use crate::mcp::dcr_flows::tests::testing::request;

fn header(auth: &TokenEndpointClientAuth, name: &str) -> Option<String> {
    auth.headers
        .get(name)
        .map(|value| value.expose_secret().to_owned())
}

fn body_value(auth: &TokenEndpointClientAuth, name: &str) -> Option<String> {
    auth.body
        .get(name)
        .map(|value| value.expose_secret().to_owned())
}

#[test]
fn credential_source_prefers_a_stored_client() {
    assert_eq!(
        credential_source(&stored_client_server("")),
        CredentialSource::GatewayStored
    );
    assert_eq!(
        credential_source(&flow_server("")),
        CredentialSource::CallerSupplied
    );
}

#[test]
fn an_empty_stored_client_id_is_caller_supplied() {
    let mut server = flow_server("");
    server.fields.client_id = Some(String::new());
    assert_eq!(credential_source(&server), CredentialSource::CallerSupplied);
}

#[test]
fn a_stored_client_wins_over_the_caller() {
    let server = stored_client_server("");
    let request = request();
    let caller_secret = SecretString::from("caller-secret");
    let mut args = token_args(&request, &server);
    args.client_secret = Some(&caller_secret);
    args.client_token_endpoint_auth_method = Some("client_secret_post");
    let auth = client_auth(&server, &args).expect("the stored client is complete");
    assert!(auth.body.is_empty());
    assert_eq!(
        header(&auth, "Authorization"),
        Some("Basic c2VydmVyLWNsaWVudDpzZXJ2ZXItc2VjcmV0".to_owned())
    );
}

#[test]
fn caller_credentials_go_into_the_body() {
    let server = flow_server("");
    let request = request();
    let caller_secret = SecretString::from("caller-secret");
    let mut args = token_args(&request, &server);
    args.client_secret = Some(&caller_secret);
    let auth = client_auth(&server, &args).expect("the caller credentials build");
    assert!(auth.headers.is_empty());
    assert_eq!(
        body_value(&auth, "client_id"),
        Some("caller-client".to_owned())
    );
    assert_eq!(
        body_value(&auth, "client_secret"),
        Some("caller-secret".to_owned())
    );
}

#[test]
fn an_empty_caller_secret_is_left_out() {
    let server = flow_server("");
    let request = request();
    let empty_secret = SecretString::from("");
    let mut args = token_args(&request, &server);
    args.client_secret = Some(&empty_secret);
    let auth = client_auth(&server, &args).expect("an empty secret is dropped, not fatal");
    assert!(auth.headers.is_empty());
    assert_eq!(
        body_value(&auth, "client_id"),
        Some("caller-client".to_owned())
    );
    assert_eq!(body_value(&auth, "client_secret"), None);
}

#[test]
fn an_empty_caller_client_id_is_left_out() {
    let server = flow_server("");
    let request = request();
    let mut args = token_args(&request, &server);
    args.client_id = "";
    let auth = client_auth(&server, &args).expect("an empty client id is dropped, not fatal");
    assert!(auth.headers.is_empty());
    assert!(auth.body.is_empty());
}

#[test]
fn the_caller_method_overrides_the_server_method() {
    let server = flow_server(r#","token_endpoint_auth_method":"client_secret_basic""#);
    let request = request();
    let caller_secret = SecretString::from("caller-secret");
    let mut args = token_args(&request, &server);
    args.client_secret = Some(&caller_secret);
    args.client_token_endpoint_auth_method = Some("client_secret_post");
    let auth = client_auth(&server, &args).expect("the caller method wins");
    assert!(auth.headers.is_empty());
    assert_eq!(
        body_value(&auth, "client_id"),
        Some("caller-client".to_owned())
    );
    assert_eq!(
        body_value(&auth, "client_secret"),
        Some("caller-secret".to_owned())
    );
}

#[test]
fn the_server_method_applies_when_the_caller_names_none() {
    let server = flow_server(r#","token_endpoint_auth_method":"client_secret_basic""#);
    let request = request();
    let caller_secret = SecretString::from("caller-secret");
    let mut args = token_args(&request, &server);
    args.client_secret = Some(&caller_secret);
    let auth = client_auth(&server, &args).expect("the server method applies");
    assert!(auth.body.is_empty());
    assert_eq!(
        header(&auth, "Authorization"),
        Some("Basic Y2FsbGVyLWNsaWVudDpjYWxsZXItc2VjcmV0".to_owned())
    );
}

#[test]
fn basic_without_a_secret_is_a_bad_request() {
    let mut server = stored_client_server("");
    server.fields.client_secret = None;
    let request = request();
    let args = token_args(&request, &server);
    let error = client_auth(&server, &args).expect_err("basic needs both halves");
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error.detail,
        Json::Text(
            "token_endpoint_auth_method=client_secret_basic requires both client_id and client_secret"
                .to_owned()
        )
    );
}

#[test]
fn the_configured_resource_joins_the_body() {
    let server = flow_server(r#","upstream_resource":"https://api.example.test/v1""#);
    let request = request();
    let args = token_args(&request, &server);
    let auth = client_auth(&server, &args).expect("the resource is configured as given");
    assert_eq!(
        body_value(&auth, "resource"),
        Some("https://api.example.test/v1".to_owned())
    );
    assert_eq!(
        body_value(&auth, "client_id"),
        Some("caller-client".to_owned())
    );
}
