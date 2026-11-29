#![cfg(test)]

use axum::http::StatusCode;
use betterlite_mcp::redirect_trust::shape::RedirectUriRejected;
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json;
use rstest::rstest;

use super::{
    bridge_relays_registration, endpoint_not_configured_detail, redirect_rejection,
    register_needed_endpoint, require_s256, server_not_oauth2, server_with_endpoints,
    token_needed_endpoint,
};
use crate::mcp::dcr_flows::tests::testing::{
    FakeJoin, SERVER, json, oauth_server, server, server_without_url,
};
use crate::mcp::oauth_routes::ports::FlowError;

const AUTH_URL: &str = "https://idp.example.test/authorize";
const TOKEN_URL: &str = "https://idp.example.test/token";
const REGISTRATION_URL: &str = "https://idp.example.test/register";

fn bridge(extra: &str) -> MCPServer {
    server(
        SERVER,
        &format!(r#","auth_type":"true_passthrough","dcr_bridge":true{extra}"#),
    )
}

#[test]
fn the_endpoint_detail_names_the_anchored_issuer() {
    let server = server(SERVER, r#","issuer_is_anchored":true"#);
    assert_eq!(
        endpoint_not_configured_detail(&server, "authorization url", "remedy a", "remedy b"),
        "MCP server authorization url is not configured. Endpoint discovery anchored on the configured Issuer (RFC 8414) failed or its metadata did not include this endpoint; check the proxy logs for 'MCP OAuth' warnings from server load, verify the Issuer, or remedy a."
    );
}

#[test]
fn the_endpoint_detail_names_the_configured_url() {
    let server = oauth_server("");
    assert_eq!(
        endpoint_not_configured_detail(&server, "token url", "remedy a", "remedy b"),
        "MCP server token url is not configured. OAuth endpoint discovery against the configured server url did not resolve it; the url may be misconfigured. Check the proxy logs for 'MCP OAuth' warnings from server load, verify the server url, or remedy a, or remedy b."
    );
}

#[test]
fn the_endpoint_detail_names_the_missing_discovery_source() {
    let server = server_without_url(SERVER, r#","auth_type":"oauth2""#);
    assert_eq!(
        endpoint_not_configured_detail(&server, "authorization url", "remedy a", "remedy b"),
        "MCP server authorization url is not configured. Servers with no url (OpenAPI spec or stdio) run no resource discovery, so remedy a, or remedy b."
    );
}

#[test]
fn the_register_gate_wants_the_authorization_url() {
    let server = oauth_server(&format!(r#","authorization_url":"{AUTH_URL}""#));
    assert_eq!(register_needed_endpoint(&server), Some(AUTH_URL.to_owned()));
}

#[test]
fn the_register_gate_returns_none_without_the_authorization_url() {
    let server = oauth_server("");
    assert_eq!(register_needed_endpoint(&server), None);
}

#[test]
fn the_register_gate_keeps_joining_a_clientless_bridge_without_registration() {
    let server = bridge(&format!(r#","authorization_url":"{AUTH_URL}""#));
    assert_eq!(register_needed_endpoint(&server), None);
}

#[test]
fn the_register_gate_stops_joining_once_registration_resolves() {
    let server = bridge(&format!(
        r#","authorization_url":"{AUTH_URL}","registration_url":"{REGISTRATION_URL}""#
    ));
    assert_eq!(register_needed_endpoint(&server), Some(AUTH_URL.to_owned()));
}

#[test]
fn the_register_gate_accepts_a_bridge_with_a_client_id() {
    let server = bridge(&format!(
        r#","authorization_url":"{AUTH_URL}","client_id":"configured-client""#
    ));
    assert_eq!(register_needed_endpoint(&server), Some(AUTH_URL.to_owned()));
}

#[test]
fn the_token_gate_wants_the_token_url() {
    let server = oauth_server(&format!(r#","token_url":"{TOKEN_URL}""#));
    assert_eq!(token_needed_endpoint(&server), Some(TOKEN_URL.to_owned()));
}

#[test]
fn the_token_gate_returns_none_without_the_token_url() {
    let server = oauth_server("");
    assert_eq!(token_needed_endpoint(&server), None);
}

#[test]
fn the_token_gate_keeps_joining_a_clientless_bridge_without_registration() {
    let server = bridge(&format!(r#","token_url":"{TOKEN_URL}""#));
    assert_eq!(token_needed_endpoint(&server), None);
}

#[test]
fn the_token_gate_stops_joining_once_registration_resolves() {
    let server = bridge(&format!(
        r#","token_url":"{TOKEN_URL}","registration_url":"{REGISTRATION_URL}""#
    ));
    assert_eq!(token_needed_endpoint(&server), Some(TOKEN_URL.to_owned()));
}

#[tokio::test]
async fn server_with_endpoints_keeps_a_server_that_has_the_endpoint() {
    let join = FakeJoin::default();
    let server = oauth_server(&format!(r#","authorization_url":"{AUTH_URL}""#));
    let resolved = server_with_endpoints(&join, server, register_needed_endpoint)
        .await
        .unwrap();
    assert_eq!(resolved.effective_authorization_url(), Some(AUTH_URL));
    assert!(join.calls.entries().is_empty());
}

#[tokio::test]
async fn server_with_endpoints_joins_deferred_discovery() {
    let join = FakeJoin {
        result: Some(bridge(&format!(
            r#","authorization_url":"{AUTH_URL}","registration_url":"{REGISTRATION_URL}""#
        ))),
        ..FakeJoin::default()
    };
    let resolved = server_with_endpoints(&join, bridge(""), register_needed_endpoint)
        .await
        .unwrap();
    assert_eq!(
        resolved.effective_registration_url(),
        Some(REGISTRATION_URL)
    );
    assert_eq!(join.calls.entries(), vec![format!("join {SERVER}")]);
}

#[tokio::test]
async fn server_with_endpoints_passes_a_join_failure_on() {
    let join = FakeJoin {
        failure: Some(FlowError {
            status: StatusCode::SERVICE_UNAVAILABLE,
            detail: Json::Text("discovery has no slot".to_owned()),
        }),
        ..FakeJoin::default()
    };
    let error = server_with_endpoints(&join, bridge(""), register_needed_endpoint)
        .await
        .unwrap_err();
    assert_eq!(error.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(error.detail, Json::Text("discovery has no slot".to_owned()));
}

#[rstest]
#[case::relays_with_a_registration_url(
    r#","registration_url":"https://idp.example.test/register""#,
    true
)]
#[case::relays_with_an_empty_client_id(
    r#","registration_url":"https://idp.example.test/register","client_id":"""#,
    true
)]
#[case::keeps_the_short_circuit_with_a_client_id(
    r#","registration_url":"https://idp.example.test/register","client_id":"configured-client""#,
    false
)]
#[case::keeps_the_short_circuit_without_registration("", false)]
#[case::never_relays_a_plain_oauth_server(
    r#","auth_type":"oauth2","registration_url":"https://idp.example.test/register""#,
    false
)]
fn bridge_relays_registration_needs_a_clientless_bridge(
    #[case] extra: &str,
    #[case] expected: bool,
) {
    let server = if extra.contains("auth_type") {
        server(SERVER, extra)
    } else {
        bridge(extra)
    };
    assert_eq!(bridge_relays_registration(&server), expected);
}

#[rstest]
#[case::accepts_s256(Some("challenge"), Some("S256"), true)]
#[case::refuses_an_empty_challenge(Some(""), Some("S256"), false)]
#[case::refuses_a_plain_method(Some("challenge"), Some("plain"), false)]
#[case::refuses_a_missing_challenge(None, Some("S256"), false)]
#[case::refuses_a_missing_method(Some("challenge"), None, false)]
fn require_s256_accepts_only_a_challenge_with_s256(
    #[case] challenge: Option<&str>,
    #[case] method: Option<&str>,
    #[case] accepted: bool,
) {
    let result = require_s256(challenge, method);
    if accepted {
        assert_eq!(result.unwrap(), ("challenge".to_owned(), "S256".to_owned()));
        return;
    }
    let error = result.unwrap_err();
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error.detail,
        Json::Text(
            "This server requires PKCE: send code_challenge with code_challenge_method=S256 on the authorization request"
                .to_owned()
        )
    );
}

#[test]
fn server_not_oauth2_carries_the_error_tag_and_message() {
    let error = server_not_oauth2("gate".to_owned());
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error.detail,
        json(r#"{"error":"server_not_oauth2","message":"gate"}"#)
    );
}

#[test]
fn redirect_rejection_keeps_the_description_hint_and_uri() {
    let rejection = RedirectUriRejected {
        description: "the redirect_uri host does not match the proxy origin".to_owned(),
        hint: Some("set PROXY_BASE_URL".to_owned()),
        redirect_uri: Some("https://evil.example.test/callback".to_owned()),
    };
    let error = redirect_rejection(&rejection);
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        error.detail,
        json(
            r#"{"error":"invalid_request","error_description":"the redirect_uri host does not match the proxy origin","hint":"set PROXY_BASE_URL","redirect_uri":"https://evil.example.test/callback"}"#
        )
    );
}

#[test]
fn redirect_rejection_omits_an_absent_hint_and_uri() {
    let rejection = RedirectUriRejected {
        description: "not a native callback".to_owned(),
        hint: None,
        redirect_uri: None,
    };
    let error = redirect_rejection(&rejection);
    assert_eq!(
        error.detail,
        json(r#"{"error":"invalid_request","error_description":"not a native callback"}"#)
    );
}
