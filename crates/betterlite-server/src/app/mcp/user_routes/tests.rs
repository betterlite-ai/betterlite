#![cfg(test)]

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Request, StatusCode, header};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry};
use betterlite_mcp::server_record::MCPServer;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis_fixture::server::RedisFixture;
use betterlite_server_base::auth_context::testing::caller_through_key_stage;
use futures_util::stream;
use rstest::rstest;
use secrecy::SecretString;
use tokio::time::{sleep, timeout};
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::invalidation::watch_tokens;
use crate::app::mcp::state::McpState;
use crate::auth::route_match::admit;
use crate::budget_services::tests::support::redis_cache;
use crate::routes::tests::{router, state_for, state_from};
use crate::server::inputs::StartupOutputs;
use crate::shared_ports::tests::support::AgentDatabase;
use crate::state::ServerState;

const MASTER_KEY: &str = "sk-user-routes-master";
// the key's user id when the master key authenticates, LiteLLM's litellm_proxy_admin_name
pub(super) const ADMIN_USER: &str = "default_user_id";
const RESPONSE_LIMIT: usize = 0x0001_0000;
const NO_DATABASE: &[u8] =
    br#"{"detail":{"error":"Database not connected. Connect a database to your proxy"}}"#;

fn config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings: {master_key: sk-user-routes-master}")
    .unwrap()
}

pub(super) async fn send(
    app: &Router,
    method: &str,
    path: &str,
    body: &str,
    expected: StatusCode,
) -> Bytes {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let answer = app.clone().oneshot(request).await.unwrap();
    let status = answer.status();
    let bytes = to_bytes(answer.into_body(), RESPONSE_LIMIT).await.unwrap();
    assert_eq!(status, expected, "{method} {path} {bytes:?}");
    bytes
}

pub(super) async fn install(mcp: &McpState, servers: Vec<MCPServer>) {
    let settings = RegistrySettings {
        public_mcp_servers: Vec::new(),
        public_hub_strict: false,
        internal_ip_ranges: None,
    };
    *mcp.core.registry.servers.write().await = ServerRegistry::new(settings, servers, Vec::new());
}

pub(super) struct Mounted {
    pub(super) app: Router,
    pub(super) mcp: Arc<McpState>,
    pub(super) database: AgentDatabase,
    tasks: TaskTracker,
}

pub(super) async fn worker(
    database: &AgentDatabase,
    usage: Option<Arc<RedisCache>>,
) -> Arc<ServerState> {
    let mut loaded = config();
    loaded.general_settings.cipher.signing_key = Some(SecretString::from("user-routes-key"));
    let mut startup = StartupOutputs::in_memory(&Arc::default()).unwrap();
    let writer = Arc::new(database.store());
    startup.db = Some(Arc::clone(&writer));
    startup.routed_db = Some(RoutedStores::writer_only(writer));
    startup.redis.usage = usage;
    state_from(&loaded, startup).await
}

impl Mounted {
    // the app over a fixture database, with one registry server the master key may manage and the coordination redis, if any
    pub(super) async fn over(server: MCPServer, usage: Option<Arc<RedisCache>>) -> Self {
        let database = AgentDatabase::start().await;
        let state = worker(&database, usage).await;
        let mcp = McpState::shared(&state);
        install(&mcp, vec![server]).await;
        let tasks = state.shared.audit.tasks.lock().unwrap().clone();
        Self {
            app: router(state, Router::new(), Router::new()),
            mcp,
            database,
            tasks,
        }
    }

    pub(super) async fn close(self) {
        self.tasks.close();
        timeout(Duration::from_secs(5), self.tasks.wait())
            .await
            .unwrap();
        drop(self.app);
        drop(self.mcp);
        self.database.close().await;
    }
}

#[tokio::test]
async fn local_start_needs_no_token_subscriber() {
    let state = state_for(&config());
    let tasks = state.shared.audit.tasks.lock().unwrap().clone();
    let before = tasks.len();
    watch_tokens(&state);
    assert_eq!(tasks.len(), before);
}

#[tokio::test]
async fn releasing_the_server_stops_its_token_subscriber() {
    let fixture = RedisFixture::start().await.unwrap();
    let mut startup = StartupOutputs::in_memory(&Arc::default()).unwrap();
    startup.redis.usage = Some(redis_cache(&fixture).await);
    let state = state_from(&config(), startup).await;
    let tasks = state.shared.audit.tasks.lock().unwrap().clone();
    assert!(tasks.is_empty());
    watch_tokens(&state);
    assert_eq!(tasks.len(), 1);
    drop(state);
    timeout(Duration::from_secs(5), async {
        while !tasks.is_empty() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

// each path answers from its handler's database check, so a 404 would mean the router never merged
#[rstest]
#[case::byok_store("POST", "/v1/mcp/server/docs/user-credential", r#"{"credential":"k"}"#)]
#[case::byok_delete("DELETE", "/v1/mcp/server/docs/user-credential", "")]
#[case::oauth_store(
    "POST",
    "/v1/mcp/server/docs/oauth-user-credential",
    r#"{"access_token":"t"}"#
)]
#[case::oauth_delete("DELETE", "/v1/mcp/server/docs/oauth-user-credential", "")]
#[case::oauth_status("GET", "/v1/mcp/server/docs/oauth-user-credential/status", "")]
#[case::server_list("GET", "/v1/mcp/server/docs/user-credentials", "")]
#[case::credential_list("GET", "/v1/mcp/user-credentials", "")]
#[case::env_status_list("GET", "/v1/mcp/user-env-vars/status", "")]
#[case::env_read("GET", "/v1/mcp/server/docs/user-env-vars", "")]
#[case::env_store("POST", "/v1/mcp/server/docs/user-env-vars", r#"{"values":{}}"#)]
#[case::env_clear("DELETE", "/v1/mcp/server/docs/user-env-vars", "")]
#[tokio::test]
async fn both_routers_answer_behind_key_auth(
    #[case] method: &str,
    #[case] path: &str,
    #[case] body: &'static str,
) {
    let app = router(state_for(&config()), Router::new(), Router::new());
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    let unauthorized = app.clone().oneshot(request).await.unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
    let answer = send(&app, method, path, body, StatusCode::INTERNAL_SERVER_ERROR).await;
    assert_eq!(&*answer, NO_DATABASE);
}

// the route gate answers 404 for a path no area admits, so the handler's database check proves it let the list through
#[rstest]
#[case::credential_list("/v1/mcp/user-credentials")]
#[case::env_status_list("/v1/mcp/user-env-vars/status")]
#[tokio::test]
async fn an_internal_user_reaches_both_list_handlers(#[case] path: &str) {
    admit(path, "GET").unwrap();
    admit(path, "POST").unwrap_err();
    let app = router(state_for(&config()), Router::new(), Router::new());
    let caller = caller_through_key_stage(r#"{"user_id":"reader","user_role":"internal_user"}"#);
    let request = Request::get(path)
        .extension(caller)
        .body(Body::empty())
        .unwrap();
    let answer = app.oneshot(request).await.unwrap();
    assert_eq!(answer.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let bytes = to_bytes(answer.into_body(), RESPONSE_LIMIT).await.unwrap();
    assert_eq!(&*bytes, NO_DATABASE);
}

// FastAPI registers both lists for GET alone, so HEAD and POST answer 405 with Allow: GET before any handler runs
#[rstest]
#[case::credential_head("HEAD", "/v1/mcp/user-credentials")]
#[case::credential_post("POST", "/v1/mcp/user-credentials")]
#[case::env_status_head("HEAD", "/v1/mcp/user-env-vars/status")]
#[case::env_status_post("POST", "/v1/mcp/user-env-vars/status")]
#[tokio::test]
async fn a_list_path_refuses_other_methods_as_fastapi_does(
    #[case] method: &str,
    #[case] path: &str,
) {
    let app = router(state_for(&config()), Router::new(), Router::new());
    let caller = caller_through_key_stage(r#"{"user_id":"reader","user_role":"internal_user"}"#);
    let request = Request::builder()
        .method(method)
        .uri(path)
        .extension(caller)
        .body(Body::empty())
        .unwrap();
    let answer = app.oneshot(request).await.unwrap();
    assert_eq!(answer.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(answer.headers()[header::ALLOW], "GET");
}

// key auth buffers the body before any handler runs, so an upload that never ends meets the route gate's 30 second deadline
#[rstest]
#[case::byok_store("POST", "/v1/mcp/server/docs/user-credential")]
#[case::byok_delete("DELETE", "/v1/mcp/server/docs/user-credential")]
#[case::oauth_store("POST", "/v1/mcp/server/docs/oauth-user-credential")]
#[case::oauth_status("GET", "/v1/mcp/server/docs/oauth-user-credential/status")]
#[case::server_list("GET", "/v1/mcp/server/docs/user-credentials")]
#[case::credential_list("GET", "/v1/mcp/user-credentials")]
#[case::env_status_list("GET", "/v1/mcp/user-env-vars/status")]
#[case::env_store("POST", "/v1/mcp/server/docs/user-env-vars")]
#[tokio::test(start_paused = true)]
async fn a_stalled_upload_answers_408_through_key_auth(#[case] method: &str, #[case] path: &str) {
    let app = router(state_for(&config()), Router::new(), Router::new());
    let stalled = Body::from_stream(stream::pending::<Result<Bytes, Infallible>>());
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(stalled)
        .unwrap();
    let answer = timeout(Duration::from_secs(31), app.oneshot(request))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(answer.status(), StatusCode::REQUEST_TIMEOUT);
}
