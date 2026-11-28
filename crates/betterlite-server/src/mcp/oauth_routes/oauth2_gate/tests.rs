#![cfg(test)]

use rstest::rstest;

use super::ensure_oauth2;
use crate::mcp::oauth_routes::tests::testing::{server, server_not_oauth2_message};

#[rstest]
#[case(r#","auth_type":"oauth2""#)]
#[case(r#","auth_type":"true_passthrough""#)]
#[case(r#","auth_type":"oauth_delegate""#)]
fn the_upstream_oauth_types_pass(#[case] extra: &str) {
    assert!(matches!(
        ensure_oauth2(&server("test-oauth-1", extra)),
        Ok(())
    ));
}

#[rstest]
#[case("api_key", "MCPAuth.api_key")]
#[case("bearer_token", "MCPAuth.bearer_token")]
#[case("basic", "MCPAuth.basic")]
#[case("none", "MCPAuth.none")]
#[case("aws_sigv4", "MCPAuth.aws_sigv4")]
#[case("oauth2_token_exchange", "MCPAuth.oauth2_token_exchange")]
fn another_auth_type_is_rejected_with_the_printed_member(
    #[case] auth_type: &str,
    #[case] printed: &str,
) {
    let configured = server("test-oauth-1", &format!(r#","auth_type":"{auth_type}""#));
    let message = ensure_oauth2(&configured)
        .err()
        .expect("the server is rejected")
        .message;
    assert_eq!(message, server_not_oauth2_message("test-oauth-1", printed));
}

#[test]
fn a_server_without_an_auth_type_prints_none() {
    let message = ensure_oauth2(&server("test-oauth-1", ""))
        .err()
        .expect("the server is rejected")
        .message;
    assert_eq!(message, server_not_oauth2_message("test-oauth-1", "None"));
}

#[test]
fn the_server_name_is_printed_before_the_name() {
    let configured = server(
        "test-oauth-1",
        r#","auth_type":"api_key","server_name":"friendly""#,
    );
    let message = ensure_oauth2(&configured)
        .err()
        .expect("the server is rejected")
        .message;
    assert_eq!(
        message,
        server_not_oauth2_message("friendly", "MCPAuth.api_key")
    );
}

#[test]
fn an_empty_server_name_falls_back_to_the_name() {
    let configured = server("test-oauth-1", r#","auth_type":"api_key","server_name":"""#);
    let message = ensure_oauth2(&configured)
        .err()
        .expect("the server is rejected")
        .message;
    assert_eq!(
        message,
        server_not_oauth2_message("test-oauth-1", "MCPAuth.api_key")
    );
}
