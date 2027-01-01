#![cfg(test)]

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use betterlite_auth::auth_pubsub::endpoint::{
    AuthPubSub as _, AuthPubSubSubscription as _, RedisAuthPubSub, RedisAuthSubscription,
};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::mcp::table_access::store::McpTableStore;
use betterlite_db::mcp_user_credentials::store::get_user_credential;
use betterlite_mcp::byok_consent::store::AuthCodeStore;
use betterlite_mcp::byok_token_exchange::ports::{
    AuthCodeLookup as _, AuthCodeRecord, ByokCredentialSink, SinkError,
};
use betterlite_redis_fixture::server::RedisFixture;
use futures_util::FutureExt as _;
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use redis::cmd;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Serialize;
use tokio::sync::{Barrier, Notify};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};
use tower::ServiceExt as _;
use url::Url;

use super::{Codes, Credentials};
use crate::app::mcp::mount_public;
use crate::app::mcp::oauth_routes::facts::Discovery;
use crate::app::mcp::oauth_routes::tests::configured;
use crate::app::mcp::state::McpState;
use crate::proxy_logging::v3_limiter::tests::support::{raw_connection, redis_cache};
use crate::routes::tests::{state_for, state_over};
use crate::shared_ports::tests::support::{AgentDatabase, dead_store};
use crate::state::ServerState;

const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const FORM: &str = "application/x-www-form-urlencoded";

#[derive(Serialize)]
struct Login {
    exp: i64,
    login_method: &'static str,
    user_id: &'static str,
}

async fn consent_code(routes: &Router) -> String {
    let login = Login {
        exp: 4_102_444_800,
        login_method: "sso",
        user_id: "amy",
    };
    let token = encode(
        &Header::new(Algorithm::HS256),
        &login,
        &EncodingKey::from_secret(b"sk-master"),
    )
    .unwrap();
    let form = format!(
        "redirect_uri=http://localhost:3000/return&code_challenge={CHALLENGE}&server_id=docs&api_key=sk-docs"
    );
    let request = Request::post("/v1/mcp/oauth/authorize")
        .header(header::COOKIE, format!("token={token}"))
        .header(header::CONTENT_TYPE, FORM)
        .body(Body::from(form))
        .unwrap();
    let response = routes.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FOUND);
    let redirect = Url::parse(response.headers()[header::LOCATION].to_str().unwrap()).unwrap();
    redirect
        .query_pairs()
        .find(|(name, _)| name == "code")
        .unwrap()
        .1
        .into_owned()
}

async fn redeem(routes: &Router, code: &str) -> Response {
    let form = format!("grant_type=authorization_code&code={code}&code_verifier={VERIFIER}");
    let request = Request::post("/v1/mcp/oauth/token")
        .header(header::CONTENT_TYPE, FORM)
        .body(Body::from(form))
        .unwrap();
    let response = routes.clone().oneshot(request).await.unwrap();
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    assert_eq!(response.headers()[header::PRAGMA], "no-cache");
    response
}

#[tokio::test]
async fn consent_code_works_once() {
    let state = state_for(&configured());
    let routes = mount_public(Router::new(), &state);
    let code = consent_code(&routes).await;
    let grant = redeem(&routes, &code).await;
    assert_eq!(grant.status(), StatusCode::OK);
    let replay = redeem(&routes, &code).await;
    assert_eq!(replay.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(replay.into_body(), 512).await.unwrap();
    assert_eq!(&bytes[..], br#"{"error":"invalid_grant"}"#);
}

#[rstest]
#[case::at_limit(0x0010_0000, StatusCode::UNPROCESSABLE_ENTITY)]
#[case::oversize(0x0010_0001, StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn form_read_limit(#[case] size: usize, #[case] status: StatusCode) {
    let routes = mount_public(Router::new(), &state_for(&configured()));
    let request = Request::post("/v1/mcp/oauth/token")
        .header(header::CONTENT_TYPE, FORM)
        .body(Body::from("a".repeat(size)))
        .unwrap();
    let reply = routes.oneshot(request).await.unwrap();
    assert_eq!(reply.status(), status);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_redemption() {
    const ATTEMPTS: usize = 8;
    let routes = mount_public(Router::new(), &state_for(&configured()));
    let code = consent_code(&routes).await;
    let wrong = format!("grant_type=authorization_code&code={code}&code_verifier=wrong");
    let request = Request::post("/v1/mcp/oauth/token")
        .header(header::CONTENT_TYPE, FORM)
        .body(Body::from(wrong))
        .unwrap();
    let failed = routes.clone().oneshot(request).await.unwrap();
    assert_eq!(failed.status(), StatusCode::BAD_REQUEST);

    let barrier = Arc::new(Barrier::new(ATTEMPTS));
    let tasks: JoinSet<_> = (0..ATTEMPTS)
        .map(|_| {
            let client = routes.clone();
            let pending = code.clone();
            let ready = Arc::clone(&barrier);
            async move {
                ready.wait().await;
                redeem(&client, &pending).await.status()
            }
        })
        .collect();
    let mut statuses = tasks.join_all().await;
    statuses.sort_unstable();
    let mut expected = [StatusCode::BAD_REQUEST; ATTEMPTS];
    expected[0] = StatusCode::OK;
    assert_eq!(statuses, expected);
}

#[test]
fn purge_expires_consent_codes() {
    let store = Arc::new(AuthCodeStore::new());
    let codes = Codes(Arc::clone(&store));
    store.insert(
        "pending".to_owned(),
        AuthCodeRecord {
            api_key: SecretString::from("sk-key"),
            user_id: "amy".to_owned(),
            server_id: "docs".to_owned(),
            client_id: String::new(),
            redirect_uri: String::new(),
            code_challenge: CHALLENGE.to_owned(),
            expires_at: 20.0_f64,
        },
    );
    codes.purge_expired(20.0_f64);
    assert_eq!(codes.get("pending").unwrap().user_id, "amy");
    codes.purge_expired(21.0_f64);
    assert_eq!(store.count(), 0);
}

#[derive(Clone, Default)]
struct DelayedWrite {
    started: Arc<AtomicBool>,
    release: Arc<Notify>,
}

impl ByokCredentialSink for DelayedWrite {
    async fn store_credential(
        &self,
        _user_id: &str,
        _server_id: &str,
        _credential: &SecretString,
    ) -> Result<(), SinkError> {
        if !self.started.swap(true, Ordering::SeqCst) {
            self.release.notified().await;
        }
        Ok(())
    }

    async fn invalidate_cache(&self, _user_id: &str, _server_id: &str) -> Result<(), SinkError> {
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn slow_write_allows_other_code() {
    let server = state_for(&configured());
    let mcp = McpState::shared(&server);
    let facts = Discovery {
        server,
        settings: Arc::clone(&mcp.core.settings),
    };
    let sink = DelayedWrite::default();
    let routes = super::router(&facts, "", Some(sink.clone()));
    let first = consent_code(&routes).await;
    let second = consent_code(&routes).await;
    let mut delayed = std::pin::pin!(redeem(&routes, &first));
    assert!(delayed.as_mut().now_or_never().is_none());
    assert!(sink.started.load(Ordering::SeqCst));
    let limit = Duration::from_secs(1);
    let replay = timeout(limit, redeem(&routes, &first)).await.unwrap();
    assert_eq!(replay.status(), StatusCode::BAD_REQUEST);
    let grant = timeout(limit, redeem(&routes, &second)).await.unwrap();
    assert_eq!(grant.status(), StatusCode::OK);
    sink.release.notify_one();
    assert_eq!(delayed.await.status(), StatusCode::OK);
}

fn with_cache(db: &AgentDatabase) -> Arc<ServerState> {
    let stores = RoutedStores::writer_only(Arc::new(db.store()));
    let state = state_over(&configured(), Some(stores));
    let cache = &state.shared.mcp_registry.byok_credentials;
    cache.cache_byok_credential("amy", "docs", None);
    cache.cache_byok_credential("amy", "other", None);
    state
}

#[tokio::test]
async fn stored_key_evicts_cached_miss() {
    let db = AgentDatabase::start().await;
    let state = with_cache(&db);
    let routes = mount_public(Router::new(), &state);
    let code = consent_code(&routes).await;
    let response = redeem(&routes, &code).await;
    assert_eq!(response.status(), StatusCode::OK);
    let cache = &state.shared.mcp_registry.byok_credentials;
    assert!(cache.get_cached_byok_credential("amy", "docs").is_none());
    assert!(cache.get_cached_byok_credential("amy", "other").is_some());
    let mcp = McpState::shared(&state);
    let credentials = &mcp.tokens.credentials;
    let client = credentials.stores.as_ref().unwrap().client();
    let publish = Arc::clone(&mcp.oauth.flows.0.dcr.store.publish);
    let rows = McpTableStore::new(Some(client), publish).unwrap();
    let stored = get_user_credential(&rows, &credentials.cipher, "amy", "docs")
        .await
        .unwrap();
    assert_eq!(stored.unwrap().expose_secret(), "sk-docs");
    db.close().await;
}

#[tokio::test]
async fn failed_store_keeps_cached_miss() {
    let db = AgentDatabase::start().await;
    let state = with_cache(&db);
    let routes = mount_public(Router::new(), &state);
    let code = consent_code(&routes).await;
    db.store().pool.unwrap().close();
    let response = redeem(&routes, &code).await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let bytes = to_bytes(response.into_body(), 512).await.unwrap();
    assert_eq!(&bytes[..], br#"{"error":"server_error"}"#);
    let cache = &state.shared.mcp_registry.byok_credentials;
    assert!(cache.get_cached_byok_credential("amy", "docs").is_some());
    db.close().await;
}

async fn dispose_redis(fixture: RedisFixture) {
    let mut teardown = JoinSet::new();
    teardown.spawn_blocking(move || drop(fixture));
    teardown.join_next().await.unwrap().unwrap();
}

async fn expect_invalidation(subscription: &mut RedisAuthSubscription) {
    let published = subscription
        .next_message(Duration::from_secs(3))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        published.data.unwrap(),
        br#"{"cache_key":"mcp_byok_credential:amy:docs"}"#
    );
}

async fn publishing_routes(
    db: &AgentDatabase,
    fixture: &RedisFixture,
) -> (Arc<ServerState>, Router, RedisAuthSubscription) {
    let cache = redis_cache(fixture).await;
    let state = with_cache(db);
    state
        .shared
        .cache
        .attach_redis_cache(Some(Arc::clone(&cache)), None);
    let mut subscription = RedisAuthPubSub { cache }.subscribe().await.unwrap();
    let routes = mount_public(Router::new(), &state);
    let code = consent_code(&routes).await;
    assert_eq!(redeem(&routes, &code).await.status(), StatusCode::OK);
    expect_invalidation(&mut subscription).await;
    (state, routes, subscription)
}

#[tokio::test]
async fn publishes_only_persisted_keys() {
    let db = AgentDatabase::start().await;
    let fixture = RedisFixture::start().await.unwrap();
    let (state, routes, mut subscription) = publishing_routes(&db, &fixture).await;
    let retry = consent_code(&routes).await;
    db.store().pool.unwrap().close();
    let failed = redeem(&routes, &retry).await;
    assert_eq!(failed.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let unexpected = subscription
        .next_message(Duration::from_millis(250))
        .await
        .unwrap();
    assert_eq!(unexpected, None);
    subscription.close().await.unwrap();
    state.shared.shutdown.start_shutdown();
    state
        .shared
        .http
        .drain(Duration::from_secs(3))
        .await
        .unwrap();
    dispose_redis(fixture).await;
    db.close().await;
}

#[tokio::test]
async fn publishes_during_shutdown() {
    use futures_util::future::{join, try_join_all};

    let db = AgentDatabase::start().await;
    let fixture = RedisFixture::start().await.unwrap();
    let (state, routes, mut subscription) = publishing_routes(&db, &fixture).await;
    let code = consent_code(&routes).await;
    let pool = db.store().pool.unwrap();
    let connections = try_join_all((0..pool.status().max_size).map(|_| pool.get()))
        .await
        .unwrap();
    let shutdown = async {
        while pool.status().waiting == 0 {
            sleep(Duration::from_millis(10)).await;
        }
        state.shared.shutdown.start_shutdown();
        // Keep the write waiting for a connection across two drain watcher polls.
        sleep(Duration::from_millis(200)).await;
        drop(connections);
    };
    let (reply, ()) = timeout(
        Duration::from_secs(3),
        join(redeem(&routes, &code), shutdown),
    )
    .await
    .unwrap();
    assert_eq!(reply.status(), StatusCode::OK);
    expect_invalidation(&mut subscription).await;
    subscription.close().await.unwrap();
    state
        .shared
        .http
        .drain(Duration::from_secs(3))
        .await
        .unwrap();
    dispose_redis(fixture).await;
    db.close().await;
}

async fn pause_publications(fixture: &RedisFixture) {
    let mut connection = raw_connection(fixture).await;
    cmd("CLIENT")
        .arg("PAUSE")
        .arg(30_000_u32)
        .arg("ALL")
        .query_async::<()>(&mut connection)
        .await
        .unwrap();
}

async fn redis_sink(fixture: &RedisFixture) -> (Arc<ServerState>, Credentials) {
    let cache = redis_cache(fixture).await;
    let stores = RoutedStores::writer_only(Arc::new(dead_store()));
    let state = state_over(&configured(), Some(stores));
    state.shared.cache.attach_redis_cache(Some(cache), None);
    let mcp = McpState::shared(&state);
    let sink = Credentials::from_state(&mcp, &state).unwrap();
    pause_publications(fixture).await;
    (state, sink)
}

#[tokio::test]
async fn first_write_after_http_drain() {
    let fixture = RedisFixture::start().await.unwrap();
    let (state, sink) = redis_sink(&fixture).await;
    state
        .shared
        .http
        .drain(Duration::from_secs(3))
        .await
        .unwrap();
    sink.cache.cache_byok_credential("amy", "docs", None);
    let late = sink.invalidate_cache("amy", "docs");
    late.now_or_never().unwrap().unwrap();
    assert!(
        sink.cache
            .get_cached_byok_credential("amy", "docs")
            .is_none()
    );
    assert!(state.shared.http.tracker.is_empty());
    assert_eq!(Arc::strong_count(sink.peers.endpoint.as_ref().unwrap()), 1);
    dispose_redis(fixture).await;
}

#[tokio::test]
async fn cancelled_late_publication() {
    let fixture = RedisFixture::start().await.unwrap();
    let (state, sink) = redis_sink(&fixture).await;
    let endpoint = sink.peers.endpoint.as_ref().unwrap();
    state.shared.shutdown.start_shutdown();
    let mut late = Box::pin(sink.invalidate_cache("amy", "docs"));
    assert!(late.as_mut().now_or_never().is_none());
    state.shared.http.tracker.close();
    timeout(Duration::from_secs(2), async {
        while !sink.producers.is_closed() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(Arc::strong_count(endpoint), 2);
    drop(late);
    state
        .shared
        .http
        .drain(Duration::from_secs(3))
        .await
        .unwrap();
    assert_eq!(Arc::strong_count(endpoint), 1);
    dispose_redis(fixture).await;
}

#[rstest]
#[case::server(true)]
#[case::http(false)]
#[tokio::test]
async fn drains_pending_publication(#[case] server_shutdown: bool) {
    let fixture = RedisFixture::start().await.unwrap();
    let (state, sink) = redis_sink(&fixture).await;
    let endpoint = sink.peers.endpoint.as_ref().unwrap();
    sink.invalidate_cache("amy", "docs").await.unwrap();
    assert_eq!(Arc::strong_count(endpoint), 2);
    assert_eq!(Arc::strong_count(&sink.peers), 2);
    if server_shutdown {
        state.shared.shutdown.start_shutdown();
        sleep(Duration::from_millis(200)).await;
        assert!(!sink.producers.is_closed());
        assert_eq!(Arc::strong_count(endpoint), 2);
    }
    state
        .shared
        .http
        .drain(Duration::from_secs(3))
        .await
        .unwrap();
    assert_eq!(Arc::strong_count(&sink.peers), 1);
    assert_eq!(Arc::strong_count(endpoint), 1);
    // After the drain the local eviction must finish without yielding to another publisher.
    sink.cache.cache_byok_credential("amy", "late", None);
    let late = sink.invalidate_cache("amy", "late");
    late.now_or_never().unwrap().unwrap();
    assert!(
        sink.cache
            .get_cached_byok_credential("amy", "late")
            .is_none()
    );
    assert_eq!(Arc::strong_count(endpoint), 1);
    dispose_redis(fixture).await;
}
