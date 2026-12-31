#![cfg(test)]

use std::future::{Future, pending, ready};
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use betterlite_auth::auth_invalidation::transport::{InvalidationTransport as _, PubSubTransport};
use betterlite_auth::auth_pubsub::channel::invalidation_channel;
use betterlite_auth::auth_pubsub::endpoint::{
    AuthPubSub, AuthPubSubSubscription as _, RedisAuthPubSub, RedisAuthSubscription, TransportError,
};
use betterlite_cache::dual_cache::CacheOptions;
use betterlite_db::mcp_user_credentials::types::StoreOAuthCredential;
use betterlite_mcp::outbound_credentials::collaborators::OAuthTokenStore as _;
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis_fixture::server::RedisFixture;
use betterlite_server_management::management_effects::wrapper::SystemClock;
use betterlite_server_mcp::mcp_user_credential_routes::ports::{
    ServerBatchRead as _, UserCredentialStore as _,
};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::{Store, peer_transport};
use crate::app::mcp::start;
use crate::app::mcp::state::McpState;
use crate::app::mcp::user_routes::Rows;
use crate::app::mcp::user_routes::tests::{ADMIN_USER, Mounted, install, send, worker};
use crate::budget_services::tests::support::redis_cache;
use crate::state::ServerState;

const OAUTH_PATH: &str = "/v1/mcp/server/docs/oauth-user-credential";
const BYOK_PATH: &str = "/v1/mcp/server/docs/user-credential";
const VAULT: &str = r#"{"server_id":"vault","server_name":"vault","transport":"http","url":"https://mcp.example.test/vault/mcp","is_byok":true}"#;

#[derive(Deserialize)]
struct OAuthStatus {
    has_credential: bool,
    expires_at: Option<String>,
}

#[derive(Deserialize)]
struct Listed {
    user_id: String,
}

fn docs() -> MCPServer {
    serde_json::from_str(r#"{"server_id":"docs","name":"docs","transport":"http"}"#).unwrap()
}

fn rows(mounted: &Mounted) -> Rows {
    Rows {
        credentials: Arc::clone(&mounted.mcp.tokens.credentials),
    }
}

struct StalledRedis {
    started: Notify,
    stopped: CancellationToken,
}

impl AuthPubSub for StalledRedis {
    type Subscription = RedisAuthSubscription;

    fn channel(&self) -> String {
        "invalidations".to_owned()
    }

    async fn publish(&self, _message: &str) -> Result<(), TransportError> {
        let _guard = self.stopped.clone().drop_guard();
        self.started.notify_one();
        pending().await
    }

    fn subscribe(&self) -> impl Future<Output = Result<Self::Subscription, TransportError>> + Send {
        ready(Ok(RedisAuthSubscription { subscription: None }))
    }
}

async fn pending_publication(
    server: &TaskTracker,
) -> (Arc<PubSubTransport<StalledRedis>>, CancellationToken) {
    let redis = Arc::new(StalledRedis {
        started: Notify::new(),
        stopped: CancellationToken::new(),
    });
    let peers = peer_transport(Some(Arc::clone(&redis)), server);
    peers
        .publish("mcp_byok_credential:user:docs", None, None)
        .await;
    timeout(Duration::from_secs(1), redis.started.notified())
        .await
        .unwrap();
    (peers, redis.stopped.clone())
}

#[tokio::test(start_paused = true)]
async fn server_shutdown_joins_a_pending_redis_publication() {
    let server = TaskTracker::new();
    let (peers, stopped) = pending_publication(&server).await;
    sleep(Duration::from_secs(1)).await;
    assert!(!stopped.is_cancelled());
    assert_eq!(server.len(), 1);
    // The ROI gateway retains the router while the server waits for background work.
    server.close();
    timeout(Duration::from_secs(1), server.wait())
        .await
        .unwrap();
    assert!(stopped.is_cancelled());
    drop(peers);
}

#[tokio::test(start_paused = true)]
async fn releasing_the_router_retires_its_publication_worker() {
    let server = TaskTracker::new();
    let (peers, stopped) = pending_publication(&server).await;
    assert_eq!(server.len(), 1);
    drop(peers);
    sleep(Duration::from_secs(1)).await;
    assert!(stopped.is_cancelled());
    assert!(server.is_empty());
}

#[tokio::test]
async fn a_local_cache_needs_no_publication_worker() {
    let server = TaskTracker::new();
    let peers = peer_transport::<StalledRedis>(None, &server);
    peers
        .publish("mcp_byok_credential:user:docs", None, None)
        .await;
    assert!(server.is_empty());
}

// the revoke must reach UserTokenCaches.invalidate_oauth_store on McpState's caches, or the cached grant outlives its row
#[tokio::test]
async fn an_oauth_revoke_drops_the_token_tool_calls_read() {
    let mounted = Mounted::over(docs(), None).await;
    let body = r#"{"access_token":"stored-token","expires_in":3600}"#;
    let answer = send(&mounted.app, "POST", OAUTH_PATH, body, StatusCode::OK).await;
    let stored: OAuthStatus = serde_json::from_slice(&answer).unwrap();
    assert!(stored.has_credential);
    assert!(stored.expires_at.is_some());
    let store = Store {
        rows: Arc::new(rows(&mounted)),
        clock: Arc::new(SystemClock),
    };
    let listed = store.list_user_oauth(ADMIN_USER).await.unwrap();
    let servers: Vec<Option<&str>> = listed
        .iter()
        .map(|payload| payload.server_id.as_deref())
        .collect();
    assert_eq!(servers, [Some("docs")]);
    let tokens = &mounted.mcp.tokens.caches.oauth;
    let cached = tokens.fetch(ADMIN_USER, "docs").await.unwrap().unwrap();
    assert_eq!(cached.access_token.expose_secret(), "stored-token");
    let revoked = send(&mounted.app, "DELETE", OAUTH_PATH, "", StatusCode::OK).await;
    let cleared: OAuthStatus = serde_json::from_slice(&revoked).unwrap();
    assert!(!cleared.has_credential);
    assert!(tokens.fetch(ADMIN_USER, "docs").await.unwrap().is_none());
    mounted.close().await;
}

#[rstest]
#[case::delete("DELETE", "")]
#[case::replace("POST", r#"{"credential":"replacement-key"}"#)]
#[tokio::test]
async fn a_byok_change_evicts_the_previous_oauth_grant(#[case] method: &str, #[case] body: &str) {
    let mut server = docs();
    server.fields.is_byok = true;
    let mounted = Mounted::over(server, None).await;
    let grant = r#"{"access_token":"original-token","expires_in":3600}"#;
    send(&mounted.app, "POST", OAUTH_PATH, grant, StatusCode::OK).await;
    let tokens = &mounted.mcp.tokens.caches.oauth;
    let cached = tokens.fetch(ADMIN_USER, "docs").await.unwrap().unwrap();
    assert_eq!(cached.access_token.expose_secret(), "original-token");
    send(&mounted.app, method, BYOK_PATH, body, StatusCode::OK).await;
    assert!(tokens.fetch(ADMIN_USER, "docs").await.unwrap().is_none());
    mounted.close().await;
}

async fn seed_grant(mounted: &Mounted, user_id: &str) {
    // Seed the row directly so a delayed publication from setup cannot evict the peer's grant.
    let store = Store {
        rows: Arc::new(rows(mounted)),
        clock: Arc::new(SystemClock),
    };
    let request = StoreOAuthCredential {
        user_id,
        server_id: "docs",
        access_token: &SecretString::from("original-token"),
        refresh_token: None,
        expires_in: Some(3600),
        scopes: None,
        skip_byok_guard: false,
        identity_binding_proof: None,
    };
    store.store_oauth(&request).await.unwrap();
}

async fn subscribe(peer: &Arc<ServerState>, redis: &RedisCache) {
    let auth = &peer.shared.auth_cache;
    let router = &peer.shared.cache;
    let local = CacheOptions {
        ttl: None,
        local_only: true,
        refresh_ttl: false,
    };
    router.set_cache("rpm", &Json::Bool(true), local);
    auth.tier("user")
        .set_cache("user", &Json::Bool(true), local);
    assert!(auth.get("rpm", true).is_none());
    assert!(router.get_cache("user", true).is_none());
    start(peer).await;
    let channel = invalidation_channel(redis.namespace.as_deref());
    let publisher = redis.transport.pubsub_client().await.unwrap();
    timeout(Duration::from_secs(5), async {
        let unrelated = r#"{"cache_key":"rpm"}"#;
        while publisher.publish(&channel, unrelated).await.unwrap() == 0 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let delete = r#"{"cache_key":"user"}"#;
    let update = r#"{"cache_key":"mcp:per_user_token:other-user:docs","new_value":1}"#;
    assert_eq!(publisher.publish(&channel, delete).await.unwrap(), 1);
    assert_eq!(publisher.publish(&channel, update).await.unwrap(), 1);
}

async fn await_revocation(peer: &ServerState, redis: &RedisCache, key: &str) {
    let evicted = timeout(Duration::from_secs(5), async {
        while peer.shared.cache.get_cache(key, true).is_some() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    let tasks = peer.shared.audit.tasks.lock().unwrap().clone();
    tasks.close();
    timeout(Duration::from_secs(5), tasks.wait()).await.unwrap();
    let channel = invalidation_channel(redis.namespace.as_deref());
    let publisher = redis.transport.pubsub_client().await.unwrap();
    timeout(Duration::from_secs(5), async {
        while publisher.publish(&channel, "{}").await.unwrap() != 0 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    evicted.unwrap();
}

#[rstest]
#[case::delete("DELETE", BYOK_PATH, "")]
#[case::replace("POST", BYOK_PATH, r#"{"credential":"replacement-key"}"#)]
#[case::revoke("DELETE", OAUTH_PATH, "")]
#[tokio::test]
async fn peer_drops_revoked_grant(#[case] method: &str, #[case] path: &str, #[case] body: &str) {
    let fixture = RedisFixture::start().await.unwrap();
    let usage = redis_cache(&fixture).await;
    let mut server = docs();
    server.fields.is_byok = true;
    let mounted = Mounted::over(server.clone(), Some(Arc::clone(&usage))).await;
    seed_grant(&mounted, ADMIN_USER).await;
    seed_grant(&mounted, "other-user").await;
    let peer = worker(&mounted.database, Some(Arc::clone(&usage))).await;
    let mcp = McpState::shared(&peer);
    install(&mcp, vec![server]).await;
    let tokens = &mcp.tokens.caches.oauth;
    assert!(tokens.fetch("other-user", "docs").await.unwrap().is_some());
    let cached = tokens.fetch(ADMIN_USER, "docs").await.unwrap().unwrap();
    assert_eq!(cached.access_token.expose_secret(), "original-token");
    let cache = &peer.shared.cache;
    let key = "mcp:per_user_token:default_user_id:docs";
    let other = "mcp:per_user_token:other-user:docs";
    let retained = cache.get_cache(other, true).unwrap();
    assert!(cache.get_cache(key, true).is_some());
    assert!(usage.async_get_cache(key).await.unwrap().is_some());
    assert!(peer.shared.auth_cache.get(key, true).is_none());
    subscribe(&peer, &usage).await;
    send(&mounted.app, method, path, body, StatusCode::OK).await;
    await_revocation(&peer, &usage, key).await;
    assert_eq!(
        peer.shared.auth_cache.get("user", true),
        Some(Json::Bool(true))
    );
    assert_eq!(cache.get_cache("rpm", true), Some(Json::Bool(true)));
    assert_eq!(cache.get_cache(other, true), Some(retained));
    assert!(usage.async_get_cache(key).await.unwrap().is_none());
    assert!(tokens.fetch(ADMIN_USER, "docs").await.unwrap().is_none());
    mounted.close().await;
}

async fn publication(subscription: &mut RedisAuthSubscription) -> Vec<u8> {
    subscription
        .next_message(Duration::from_secs(5))
        .await
        .unwrap()
        .unwrap()
        .data
        .unwrap()
}

// LiteLLM's _invalidate_byok_cred_cache drops only the target user's entry here and sends its key to every peer over the coordination redis
#[tokio::test]
async fn a_byok_delete_drops_only_the_targets_cached_credential() {
    let fixture = RedisFixture::start().await.unwrap();
    let usage = redis_cache(&fixture).await;
    let peers = RedisAuthPubSub {
        cache: Arc::clone(&usage),
    };
    let mut subscription = peers.subscribe().await.unwrap();
    let mounted = Mounted::over(docs(), Some(usage)).await;
    let cache = &mounted.mcp.core.registry.byok_credentials;
    cache.cache_byok_credential(ADMIN_USER, "docs", Some(SecretString::from("cached")));
    cache.cache_byok_credential("other-user", "docs", Some(SecretString::from("kept")));
    let deleted = send(&mounted.app, "DELETE", BYOK_PATH, "", StatusCode::OK).await;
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
    let mut published = [
        publication(&mut subscription).await,
        publication(&mut subscription).await,
    ];
    published.sort_unstable();
    let grant = br#"{"cache_key":"mcp:per_user_token:default_user_id:docs"}"#;
    let byok = br#"{"cache_key":"mcp_byok_credential:default_user_id:docs"}"#;
    assert_eq!(published, [grant.to_vec(), byok.to_vec()]);
    mounted.close().await;
}

// a server with only a database row reaches the store through the db lookup, and the admin list shows the key without its secret
#[tokio::test]
async fn a_stored_byok_server_takes_the_key_its_admin_list_hides() {
    let mounted = Mounted::over(docs(), None).await;
    send(
        &mounted.app,
        "POST",
        "/v1/mcp/server",
        VAULT,
        StatusCode::CREATED,
    )
    .await;
    install(&mounted.mcp, Vec::new()).await;
    let path = "/v1/mcp/server/vault/user-credential";
    let body = r#"{"credential":"byok-secret"}"#;
    let stored = send(&mounted.app, "POST", path, body, StatusCode::OK).await;
    assert_eq!(&*stored, br#"{"server_id":"vault","has_credential":true}"#);
    let list_path = "/v1/mcp/server/vault/user-credentials";
    let answer = send(&mounted.app, "GET", list_path, "", StatusCode::OK).await;
    assert!(!answer.windows(11).any(|window| window == b"byok-secret"));
    let listed: Vec<Listed> = serde_json::from_slice(&answer).unwrap();
    let users: Vec<&str> = listed.iter().map(|item| item.user_id.as_str()).collect();
    assert_eq!(users, [ADMIN_USER]);
    let ids = ["vault".to_owned(), "absent".to_owned()];
    let tables = rows(&mounted).get_mcp_servers(&ids).await.unwrap();
    let found: Vec<&str> = tables
        .iter()
        .map(|table| table.server_id.as_str())
        .collect();
    assert_eq!(found, ["vault"]);
    mounted.close().await;
}
