#![cfg(test)]
use super::resolve_request_auth;
use crate::mcp::credential_write::AuthRequest;
use crate::mcp::credential_write::tests::{METHOD, headers, jwt, subjects};
#[tokio::test]
async fn missing_credential_is_not_authenticated() {
    let request_headers = headers("");
    let request = AuthRequest {
        headers: &request_headers,
        method: &METHOD,
        write_route: None,
    };
    assert!(
        resolve_request_auth(&subjects("{}"), &jwt(), request)
            .await
            .is_none()
    );
}
