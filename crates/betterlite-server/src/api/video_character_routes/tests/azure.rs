#![cfg(test)]

use axum::http::{Method, StatusCode};
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::error::FixtureError;

use super::{GET, HERO, configured_gateway, finish, request, send};

#[tokio::test]
async fn credential_failure() {
    let auth = "azure_ad_token: oidc/source, client_id: client, tenant_id: tenant";
    let (app, server) = configured_gateway("200 OK", HERO, "azure/sora-2", "", auth);
    let call = request(Method::GET, GET);
    let (headers, body) = send(app, call, StatusCode::INTERNAL_SERVER_ERROR).await;
    assert!(headers.contains_key("x-litellm-call-id"));
    assert_eq!(
        body.pointer("/error/type").unwrap(),
        "internal_server_error"
    );
    assert_eq!(body.pointer("/error/param"), Some(&JsonValue::Null));
    assert_eq!(body.pointer("/error/code").unwrap(), "500");
    assert!(!body.to_string().contains("oidc/source"));
    assert!(matches!(finish(server).await, Err(FixtureError::NoRequest)));
}
