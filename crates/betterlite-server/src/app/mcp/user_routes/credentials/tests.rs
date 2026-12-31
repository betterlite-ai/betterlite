#![cfg(test)]

use axum::http::StatusCode;
use betterlite_mcp::outbound_credentials::collaborators::OAuthTokenStore as _;
use betterlite_mcp::server_record::MCPServer;
use secrecy::{ExposeSecret as _, SecretString};

use crate::app::mcp::user_routes::tests::{ADMIN_USER, Mounted, send};

const OAUTH_PATH: &str = "/v1/mcp/server/docs/oauth-user-credential";

fn docs() -> MCPServer {
    serde_json::from_str(r#"{"server_id":"docs","name":"docs","transport":"http"}"#).unwrap()
}

// the revoke must reach UserTokenCaches.invalidate_oauth_store on McpState's caches, or the cached grant outlives its row
#[tokio::test]
async fn an_oauth_revoke_drops_the_token_tool_calls_read() {
    let mounted = Mounted::over(docs()).await;
    let body = r#"{"access_token":"stored-token","expires_in":3600}"#;
    let stored = send(&mounted.app, "POST", OAUTH_PATH, body, StatusCode::OK).await;
    assert!(stored.starts_with(br#"{"server_id":"docs","has_credential":true"#));
    let tokens = &mounted.mcp.tokens.caches.oauth;
    let cached = tokens.fetch(ADMIN_USER, "docs").await.unwrap().unwrap();
    assert_eq!(cached.access_token.expose_secret(), "stored-token");
    let revoked = send(&mounted.app, "DELETE", OAUTH_PATH, "", StatusCode::OK).await;
    assert!(revoked.starts_with(br#"{"server_id":"docs","has_credential":false"#));
    assert!(tokens.fetch(ADMIN_USER, "docs").await.unwrap().is_none());
    mounted.close().await;
}

// LiteLLM's _invalidate_byok_cred_cache drops only the target user's entry from this worker's BYOK cache
#[tokio::test]
async fn a_byok_delete_drops_only_the_targets_cached_credential() {
    let mounted = Mounted::over(docs()).await;
    let cache = &mounted.mcp.core.registry.byok_credentials;
    cache.cache_byok_credential(ADMIN_USER, "docs", Some(SecretString::from("cached")));
    cache.cache_byok_credential("other-user", "docs", Some(SecretString::from("kept")));
    let path = "/v1/mcp/server/docs/user-credential";
    let deleted = send(&mounted.app, "DELETE", path, "", StatusCode::OK).await;
    assert_eq!(&*deleted, br#"{"server_id":"docs","has_credential":false}"#);
    assert!(
        cache
            .get_cached_byok_credential(ADMIN_USER, "docs")
            .is_none()
    );
    assert!(
        cache
            .get_cached_byok_credential("other-user", "docs")
            .is_some()
    );
    mounted.close().await;
}
