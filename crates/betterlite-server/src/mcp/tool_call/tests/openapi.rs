#![cfg(test)]

use super::super::credentials::{OpenApiAuthInput, resolve_openapi_upstream_auth};
use super::credentials::auth;
use super::{headers, server, setup};
use crate::mcp::upstream_client::Caller;
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_db::oauth_token_resolution::TokenResolutionError;
use betterlite_mcp::credentials::AuthValue;
use betterlite_mcp::request_context::McpContext;
use betterlite_mcp::server_record::MCPServer;
use futures_util::future::BoxFuture;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

fn token<'call>(
    _server: &'call MCPServer,
    _user: &'call str,
) -> BoxFuture<'call, Result<Option<SecretString>, TokenResolutionError>> {
    Box::pin(async { Ok(Some(SecretString::from("stored".to_owned()))) })
}

#[rstest]
#[case::caller(true)]
#[case::stored(false)]
#[tokio::test]
async fn openapi_legacy_never_promotes_caller_headers_into_resolved(
    #[case] supplied_headers: bool,
) {
    let mut record = server();
    record.fields.auth_type = Some(MCPAuth::Oauth2);
    record.fields.delegate_auth_to_upstream = true;
    let clients = setup::clients(&record);
    let principal = auth(Some("user"));
    let supplied = headers(&[("Authorization", "Bearer caller")]);
    let incoming = supplied_headers.then_some(&supplied);
    let (resolved, forwarded) = resolve_openapi_upstream_auth(
        &clients,
        &token,
        OpenApiAuthInput {
            server: &record,
            oauth: incoming,
            credential: None,
            forwarded: Some(headers(&[("X-Trace", "forwarded")])),
            caller: Caller {
                auth: Some(&principal),
                raw_headers: &[],
                client_ip: None,
                root_path: "",
            },
        },
        &mut McpContext::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        forwarded.unwrap().get("X-Trace").unwrap().expose_secret(),
        "forwarded"
    );
    if incoming.is_some() {
        assert!(resolved.is_none());
    } else {
        assert_eq!(
            resolved
                .unwrap()
                .get("Authorization")
                .unwrap()
                .expose_secret(),
            "Bearer stored"
        );
    }
}

#[rstest]
#[case::credential(true, "Bearer override")]
#[case::forwarded(false, "Bearer forwarded")]
#[tokio::test]
async fn openapi_passthrough_prefers_per_server_token_and_pops_authorization(
    #[case] supplied_token: bool,
    #[case] expected: &str,
) {
    let mut record = server();
    record.fields.auth_type = Some(MCPAuth::TruePassthrough);
    let clients = setup::clients(&record);
    let credential = AuthValue::Text(SecretString::from("Bearer override".to_owned()));
    let selected = supplied_token.then_some(&credential);
    let (resolved, forwarded) = resolve_openapi_upstream_auth(
        &clients,
        &token,
        OpenApiAuthInput {
            server: &record,
            oauth: None,
            credential: selected,
            forwarded: Some(headers(&[
                ("authorization", "Bearer forwarded"),
                ("X-Trace", "kept"),
            ])),
            caller: Caller {
                auth: None,
                raw_headers: &[],
                client_ip: None,
                root_path: "",
            },
        },
        &mut McpContext::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        resolved
            .unwrap()
            .get("Authorization")
            .unwrap()
            .expose_secret(),
        expected
    );
    let remaining = forwarded.unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining.get("X-Trace").unwrap().expose_secret(), "kept");
}

#[tokio::test]
async fn openapi_static_credential_is_materialized() {
    let mut record = server();
    record.fields.auth_type = Some(MCPAuth::BearerToken);
    record.fields.authentication_token = Some(serde_json::from_str("\"stored\"").unwrap());
    let clients = setup::clients(&record);
    let (resolved, forwarded) = resolve_openapi_upstream_auth(
        &clients,
        &token,
        OpenApiAuthInput {
            server: &record,
            oauth: None,
            credential: None,
            forwarded: None,
            caller: Caller {
                auth: None,
                raw_headers: &[],
                client_ip: None,
                root_path: "",
            },
        },
        &mut McpContext::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        resolved
            .unwrap()
            .get("Authorization")
            .unwrap()
            .expose_secret(),
        "Bearer stored"
    );
    assert!(forwarded.is_none());
}
