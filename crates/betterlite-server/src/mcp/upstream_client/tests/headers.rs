#![cfg(test)]

use super::support::{clients, record, request};
use crate::mcp::debug::auth_diagnostics::MCPAuthDiagnostics;
use crate::mcp::upstream_auth::Headers;
use betterlite_mcp::credential_contracts::auth_spec::AuthResolution;
use betterlite_mcp::credentials::AuthValue;
use betterlite_mcp::request_context::McpContext;
use rstest::rstest;
use secrecy::SecretString;

#[rstest]
#[case::api_key("api_key", "X-API-Key", "stored")]
#[case::basic("basic", "Authorization", "Basic c3RvcmVkOnBhc3M=")]
#[case::token("token", "Authorization", "token stored")]
#[case::authorization("authorization", "Authorization", "stored")]
#[case::bearer("bearer_token", "Authorization", "Bearer stored")]
#[tokio::test]
async fn legacy_header_shapes(#[case] kind: &str, #[case] header: &str, #[case] expected: &str) {
    let token = if kind == "basic" {
        "stored:pass"
    } else {
        "stored"
    };
    let server = record(&format!(
        r#","auth_type":"{kind}","is_byok":true,"authentication_token":"{token}""#
    ));
    let manager = clients(&server);
    let prepared = manager
        .create_client(&mut request(&server), &mut McpContext::default())
        .await
        .unwrap();
    assert_eq!(
        prepared
            .auth
            .prepare_request_auth()
            .unwrap()
            .headers
            .get(header)
            .unwrap(),
        expected
    );
}

#[tokio::test]
async fn legacy_custom_slot_and_header_map_override() {
    let server = record(
        r#","is_byok":true,"auth_type":"bearer_token","authentication_token":"stored","upstream_token_header":"X-Cred""#,
    );
    let manager = clients(&server);
    let mut context = McpContext::default();
    context.request_scope.insert(MCPAuthDiagnostics::default());
    let prepared = manager
        .create_client(&mut request(&server), &mut context)
        .await
        .unwrap();
    assert_eq!(prepared.auth.credential_slot.as_deref(), Some("X-Cred"));
    assert_eq!(
        prepared
            .auth
            .prepare_request_auth()
            .unwrap()
            .headers
            .get("X-Cred")
            .unwrap(),
        "Bearer stored"
    );
    let supplied = AuthValue::Headers(Headers::from([(
        "X-Cred".to_owned(),
        SecretString::from("map-value"),
    )]));
    let mut input = request(&server);
    input.mcp_auth_header = Some(&supplied);
    let overridden = manager
        .create_client(&mut input, &mut context)
        .await
        .unwrap();
    assert!(overridden.auth.auth_header_name.is_none());
    assert_eq!(
        overridden
            .auth
            .prepare_request_auth()
            .unwrap()
            .headers
            .get("X-Cred")
            .unwrap(),
        "map-value"
    );
}

#[rstest]
#[case::static_key(
    r#","auth_type":"bearer_token","authentication_token":"stored""#,
    AuthResolution::ExtraHeaders,
    false
)]
#[case::no_auth("", AuthResolution::ExtraHeaders, true)]
#[tokio::test]
async fn caller_headers_win_over_static_credentials(
    #[case] fields: &str,
    #[case] source: AuthResolution,
    #[case] keeps_credential: bool,
) {
    let server = record(fields);
    let manager = clients(&server);
    let mut input = request(&server);
    input.extra_headers.insert(
        "Authorization".to_owned(),
        SecretString::from("Bearer caller"),
    );
    let mut context = McpContext::default();
    context.request_scope.insert(MCPAuthDiagnostics::default());
    let prepared = manager
        .create_client(&mut input, &mut context)
        .await
        .unwrap();
    assert_eq!(prepared.auth.resolved_auth.is_some(), keeps_credential);
    assert_eq!(
        prepared
            .auth
            .prepare_request_auth()
            .unwrap()
            .headers
            .get("Authorization")
            .unwrap(),
        "Bearer caller"
    );
    assert_eq!(
        context
            .request_scope
            .get::<MCPAuthDiagnostics>()
            .unwrap()
            .resolution(),
        source
    );
}
