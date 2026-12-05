#![cfg(test)]

use super::support::{FailingDiscovery, clients, record, request};
use crate::mcp::debug::auth_diagnostics::MCPAuthDiagnostics;
use crate::mcp::upstream_auth::Headers;
use betterlite_db::mcp_stored_contracts::{MCPTransport, MCPUpstreamProtocol};
use betterlite_mcp::client::sessions::negotiate::{LegacyVersion, ProtocolVersion};
use betterlite_mcp::client::sessions::transport::TransportType;
use betterlite_mcp::credential_contracts::auth_spec::AuthResolution;
use betterlite_mcp::credentials::AuthValue;
use betterlite_mcp::request_context::McpContext;
use rstest::rstest;
use secrecy::SecretString;
use std::time::Duration;

#[tokio::test]
async fn discovered_record_drives_client_settings() {
    let original = record("");
    let mut discovered = record(
        r#","authentication_token":"static","auth_type":"bearer_token","timeout":2.5,"protocol_version":"2025-03-26""#,
    );
    discovered.fields.url = Some("https://discovered.test/".to_owned());
    discovered.fields.transport = MCPTransport::Sse;
    let manager = clients(&discovered);
    let mut input = request(&original);
    let mut context = McpContext::default();
    context.request_scope.insert(MCPAuthDiagnostics::default());
    let prepared = manager
        .create_client(&mut input, &mut context)
        .await
        .unwrap();
    assert_eq!(prepared.auth.server_url, "https://discovered.test/");
    assert_eq!(prepared.auth.timeout, Duration::from_millis(2500));
    assert_eq!(prepared.settings.transport_type, TransportType::Sse);
    assert_eq!(
        prepared.settings.protocol_version,
        ProtocolVersion::Legacy(LegacyVersion::Mar2025)
    );
    assert_eq!(prepared.settings.npm_cache_dir, "/cache");
    assert_eq!(prepared.settings.client_version, "test-version");
    assert_eq!(
        prepared
            .auth
            .prepare_request_auth()
            .unwrap()
            .headers
            .get("Authorization")
            .unwrap(),
        "Bearer static"
    );
    assert_eq!(
        context
            .request_scope
            .get::<MCPAuthDiagnostics>()
            .unwrap()
            .resolution(),
        AuthResolution::StaticToken
    );
    input.protocol_override = Some(MCPUpstreamProtocol::Jun2025);
    assert_eq!(
        manager
            .create_client(&mut input, &mut context)
            .await
            .unwrap()
            .settings
            .protocol_version,
        ProtocolVersion::Legacy(LegacyVersion::Jun2025)
    );
}

#[tokio::test]
async fn discovery_failure_leaves_unresolved_diagnostic() {
    let server = record("");
    let mut manager = clients(&server);
    manager.services.discovery = Box::new(FailingDiscovery);
    let mut context = McpContext::default();
    context.request_scope.insert(MCPAuthDiagnostics::default());
    let error = manager
        .create_client(&mut request(&server), &mut context)
        .await
        .err()
        .unwrap();
    assert_eq!(error.response().status_code, 503);
    assert_eq!(
        context
            .request_scope
            .get::<MCPAuthDiagnostics>()
            .unwrap()
            .resolution(),
        AuthResolution::Unresolved
    );
}

#[rstest]
#[case::none("")]
#[case::static_key(r#","auth_type":"bearer_token","authentication_token":"stored""#)]
#[case::m2m(r#","auth_type":"oauth2","oauth2_flow":"client_credentials","client_id":"client","client_secret":"secret","token_url":"https://idp.test/token""#)]
#[tokio::test]
async fn per_request_override_selects_legacy(#[case] fields: &str) {
    let server = record(fields);
    let manager = clients(&server);
    let override_value = AuthValue::Text(SecretString::from("override"));
    let mut input = request(&server);
    input.mcp_auth_header = Some(&override_value);
    let mut context = McpContext::default();
    context.request_scope.insert(MCPAuthDiagnostics::default());
    let prepared = manager
        .create_client(&mut input, &mut context)
        .await
        .unwrap();
    assert!(prepared.auth.resolved_auth.is_none());
    assert_eq!(prepared.auth.timeout, Duration::from_secs(60));
    assert_eq!(
        context
            .request_scope
            .get::<MCPAuthDiagnostics>()
            .unwrap()
            .resolution(),
        AuthResolution::PerRequestHeader
    );
}

#[tokio::test]
async fn passthrough_consumes_forwarded_authorization_and_honors_override() {
    let server = record(r#","auth_type":"true_passthrough""#);
    let manager = clients(&server);
    let mut input = request(&server);
    input.extra_headers = Headers::from([
        (
            "aUtHoRiZaTiOn".to_owned(),
            SecretString::from("Bearer forwarded"),
        ),
        ("Other".to_owned(), SecretString::from("keep")),
    ]);
    input.subject_token = Some(SecretString::from("ignored"));
    let first = manager
        .create_client(&mut input, &mut McpContext::default())
        .await
        .unwrap();
    assert_eq!(
        first
            .auth
            .prepare_request_auth()
            .unwrap()
            .headers
            .get("Authorization")
            .unwrap(),
        "Bearer forwarded"
    );
    assert!(!first.auth.extra_headers.contains_key("aUtHoRiZaTiOn"));
    let override_value = AuthValue::Text(SecretString::from("Bearer selected"));
    input.mcp_auth_header = Some(&override_value);
    let second = manager
        .create_client(&mut input, &mut McpContext::default())
        .await
        .unwrap();
    assert_eq!(
        second
            .auth
            .prepare_request_auth()
            .unwrap()
            .headers
            .get("Authorization")
            .unwrap(),
        "Bearer selected"
    );
    assert_eq!(second.auth.extra_headers.get("Other").unwrap(), "keep");
}

#[tokio::test]
async fn stdio_creation_and_listing_policy() {
    let mut server = record("");
    server.fields.transport = MCPTransport::Stdio;
    server.fields.command = Some("npx".to_owned());
    server.fields.args = Some(vec!["server".to_owned()]);
    let mut manager = clients(&server);
    assert!(!manager.skip_blocked_stdio(&server, "tools"));
    let mut input = request(&server);
    input.stdio_env = Some(Headers::new());
    let mut context = McpContext::default();
    context.request_scope.insert(MCPAuthDiagnostics::default());
    let prepared = manager
        .create_client(&mut input, &mut context)
        .await
        .unwrap();
    assert_eq!(prepared.settings.transport_type, TransportType::Stdio);
    assert_eq!(prepared.settings.stdio.unwrap().args, ["server"]);
    assert!(prepared.auth.server_url.is_empty());
    assert_eq!(
        context
            .request_scope
            .get::<MCPAuthDiagnostics>()
            .unwrap()
            .resolution(),
        AuthResolution::NotApplicable
    );
    assert!(input.stdio_env.unwrap().contains_key("NPM_CONFIG_CACHE"));
    manager.settings.stdio.enabled = false;
    assert!(manager.skip_blocked_stdio(&server, "tools"));
    assert!(!manager.skip_blocked_stdio(&record(""), "tools"));
    assert_eq!(
        manager
            .create_client(&mut request(&server), &mut context)
            .await
            .err()
            .unwrap()
            .response()
            .status_code,
        403
    );
}

#[tokio::test]
async fn invalid_id_jag_never_falls_back_to_caller_override() {
    let server = record(r#","auth_type":"oauth2_id_jag""#);
    let manager = clients(&server);
    let override_value = AuthValue::Text(SecretString::from("caller"));
    let mut input = request(&server);
    input.mcp_auth_header = Some(&override_value);
    assert_eq!(
        manager
            .create_client(&mut input, &mut McpContext::default())
            .await
            .err()
            .unwrap()
            .response()
            .status_code,
        500
    );
}
