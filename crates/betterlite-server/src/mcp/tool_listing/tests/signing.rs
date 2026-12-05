#![cfg(test)]
use super::super::{ListingRequest, prepare::prepare};
use super::support::{listing, record};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::EnvironmentLookup;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_guardrails::mcp_jwt_signer::{JwtSigner, signer_settings::SignerOptions};
use betterlite_http::proxy::base_builder;
use betterlite_mcp::credentials::AuthValue;
use betterlite_mcp::request_context::McpContext;
use rstest::rstest;
use secrecy::SecretString;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::Arc;

struct Environment;
impl EnvironmentLookup for Environment {
    fn lookup(&self, _name: &str) -> Option<String> {
        None
    }
}

#[derive(Deserialize)]
struct Claims {
    scope: String,
    iat: i64,
    email: String,
}

#[rstest]
#[case::signed("", true)]
#[case::static_auth(r#", "static_headers":{"aUtHoRiZaTiOn":"static"}"#, false)]
#[case::openapi(r#", "spec_path":"api.json""#, false)]
#[tokio::test]
async fn signer_gate(#[case] extra: &str, #[case] signed: bool) {
    let server = record(extra);
    let service = listing(vec![server.clone()]);
    let signer = JwtSigner::new(
        &SignerOptions::default(),
        &Environment,
        base_builder().build().unwrap(),
    )
    .unwrap();
    service.clients.services.signer.set(Arc::new(signer));
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::from([(
        "user_email".to_owned(),
        JsonData::String("alice@example.test".to_owned()),
    )])))
    .unwrap();
    let mut request = ListingRequest::default();
    request.caller.auth = Some(&auth);
    let prepared = prepare(
        &service.clients,
        &server,
        &request,
        &mut McpContext::default(),
        1234,
    )
    .await
    .unwrap();
    let headers = prepared.auth.auth_headers();
    assert_eq!(headers.contains_key("Authorization"), signed);
    if signed {
        let token = headers
            .get("Authorization")
            .unwrap()
            .strip_prefix("Bearer ")
            .unwrap();
        let bytes = URL_SAFE_NO_PAD
            .decode(token.split('.').nth(1).unwrap())
            .unwrap();
        let claims: Claims = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(claims.scope, "mcp:tools/list");
        assert_eq!(claims.iat, 1234);
        assert_eq!(claims.email, "alice@example.test");
    }
}

enum Setup {
    NoAuth,
    NoSigner,
    Configured,
}

#[rstest]
#[case::no_auth(Setup::NoAuth)]
#[case::no_signer(Setup::NoSigner)]
#[case::configured(Setup::Configured)]
#[tokio::test]
async fn caller_credentials_win(#[case] setup: Setup) {
    let server = record("");
    let service = listing(vec![server.clone()]);
    if matches!(setup, Setup::Configured) {
        service.clients.services.signer.set(Arc::new(
            JwtSigner::new(
                &SignerOptions::default(),
                &Environment,
                base_builder().build().unwrap(),
            )
            .unwrap(),
        ));
    }
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let mut request = ListingRequest::default();
    request.caller.auth = (!matches!(setup, Setup::NoAuth)).then_some(&auth);
    request.extra_headers.insert(
        "aUtHoRiZaTiOn".to_owned(),
        SecretString::from("OAuth caller"),
    );
    let prepared = prepare(
        &service.clients,
        &server,
        &request,
        &mut McpContext::default(),
        1234,
    )
    .await
    .unwrap();
    assert_eq!(
        prepared.auth.auth_headers(),
        BTreeMap::from([("aUtHoRiZaTiOn".to_owned(), "OAuth caller".to_owned())])
    );
    request.extra_headers.clear();
    let supplied = AuthValue::Headers(BTreeMap::from([(
        "X-Credential".to_owned(),
        SecretString::from("per-user"),
    )]));
    request.mcp_auth_header = Some(&supplied);
    let override_client = prepare(
        &service.clients,
        &server,
        &request,
        &mut McpContext::default(),
        1234,
    )
    .await
    .unwrap();
    assert_eq!(
        override_client.auth.auth_headers(),
        BTreeMap::from([("X-Credential".to_owned(), "per-user".to_owned())])
    );
}
