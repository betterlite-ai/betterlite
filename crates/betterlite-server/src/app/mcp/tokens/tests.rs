#![cfg(test)]

use std::sync::Arc;
use std::time::Duration;

use betterlite_context::local_ttl_cache::CacheValue;
use betterlite_db::oauth_token_resolution::UserTokenCaches as _;
use betterlite_redis_fixture::server::RedisFixture;
use betterlite_server_mcp::mcp::outbound_credentials::dual_cache::AsyncCache as _;
use betterlite_server_mcp::mcp::outbound_credentials::per_user_oauth_store::chain::RedisChain as _;
use betterlite_server_mcp::mcp::outbound_credentials::per_user_oauth_store::lazy::RedisAvailability as _;
use betterlite_server_mcp::mcp::outbound_credentials::{OAuthToken, OAuthTokenStore as _};

use super::redis::{UserKeyCache, token_codec};
use crate::app::mcp::oauth_flows::cipher::tests::sealing;
use crate::app::mcp::state::McpState;
use crate::budget_services::tests::support::redis_cache;
use crate::routes::tests::{empty_config, state_for};

const LEGACY_KEY: &str = "mcp:per_user_token:user-1:server-1";

#[tokio::test]
async fn the_redis_chain_reads_the_auth_cache_on_every_build() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    assert!(mcp.tokens.redis.parts().is_none());
    assert!(!mcp.tokens.redis.is_available());
    let fixture = RedisFixture::start().await.expect("the redis fixture");
    let redis = redis_cache(&fixture).await;
    state
        .shared
        .auth_cache
        .attach_redis_cache(Some(redis), None);
    assert!(mcp.tokens.redis.parts().is_some());
    assert!(mcp.tokens.redis.is_available());
}

#[tokio::test]
async fn a_per_user_fetch_without_a_database_is_unavailable() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let error = mcp
        .tokens
        .per_user
        .fetch("user-1", "server-1")
        .await
        .unwrap_err();
    assert_eq!(error.detail, "Database not connected");
}

#[tokio::test]
async fn the_user_key_cache_keeps_a_text_blob_until_it_is_deleted() {
    let state = state_for(&empty_config());
    let cache = UserKeyCache {
        cache: Arc::clone(&state.shared.auth_cache),
    };
    cache
        .async_set_cache(LEGACY_KEY, "blob", Some(Duration::from_secs(60)))
        .await
        .unwrap();
    let stored = cache.async_get_cache(LEGACY_KEY).await.unwrap();
    assert!(
        matches!(&stored, Some(CacheValue::Text(blob)) if blob == "blob"),
        "{stored:?}"
    );
    cache.async_delete_cache(LEGACY_KEY).await.unwrap();
    assert!(cache.async_get_cache(LEGACY_KEY).await.unwrap().is_none());
}

#[tokio::test]
async fn delete_legacy_drops_the_user_api_key_cache_entry() {
    let state = state_for(&empty_config());
    let mcp = McpState::shared(&state);
    let cache = UserKeyCache {
        cache: Arc::clone(&state.shared.auth_cache),
    };
    cache
        .async_set_cache(LEGACY_KEY, "blob", None)
        .await
        .unwrap();
    mcp.tokens
        .caches
        .delete_legacy("user-1", "server-1")
        .await
        .unwrap();
    assert!(cache.async_get_cache(LEGACY_KEY).await.unwrap().is_none());
}

#[test]
fn the_token_codec_opens_its_own_blob_and_misses_on_garbage() {
    let codec = token_codec(&Arc::new(sealing(Some("salt"))));
    let token = OAuthToken {
        access_token: "bearer".to_owned(),
        expires_at: None,
        refresh_token: None,
        scopes: Vec::new(),
        identity_binding_proof: None,
    };
    let blob = codec.encode(&token).unwrap();
    assert!(!blob.contains("bearer"));
    let opened = codec.decode(&blob).unwrap();
    assert_eq!(opened.access_token, "bearer");
    assert!(codec.decode("not a sealed value").is_none());
}
