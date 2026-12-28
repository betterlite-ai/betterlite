#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use axum::{Extension, Router};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_db::auxiliary_repository::bindings::PromptTable;
use betterlite_db::auxiliary_repository::repository::TableBinding as _;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::prompt_spec::PromptSpec;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_client_reuse::pubsub::LiveSubscription;
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_redis::redis_connection_settings::model::settings::RedisOverrides;
use betterlite_redis_fixture::server::RedisFixture;
use betterlite_server_ops::redis_cache_wiring::build::RedisCacheRequest;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use secrecy::SecretString;
use serde::Deserialize;
use tokio_postgres::NoTls;
use tower::ServiceExt as _;
use tracing::Level;
use tracing::subscriber::set_default;

use super::mount_prompts;
use crate::auth::auth_key_lookup::tests::master_caller;
use crate::auth::route_match::admit;
use crate::routes::tests::router;
use crate::routes::tests::state_for;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;
use crate::state::shared::redis::{CacheEvents, connect_redis};

const MASTER: &str = "general_settings: {master_key: oracle-master}";
const CREATE: &str = r#"{"prompt_id":"welcome","litellm_params":{"prompt_integration":"dotprompt","dotprompt_content":"Hello"}}"#;
const PATCH: &str =
    r#"{"litellm_params":{"prompt_integration":"dotprompt","dotprompt_content":"Updated"}}"#;
const PATH: &str = "/prompts/welcome";
const HISTORY: &str = "/prompts/welcome/versions";

#[derive(Deserialize)]
struct Listing {
    prompts: Vec<PromptSpec>,
}

#[derive(Deserialize)]
struct Info {
    prompt_spec: PromptSpec,
    environments: Vec<String>,
}

#[derive(Deserialize)]
struct Failure {
    detail: String,
}

fn config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(MASTER)
    .unwrap()
}

async fn send(app: &Router, method: Method, path: &str, body: &'static str) -> Response {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, "Bearer oracle-master")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    app.clone().oneshot(request).await.unwrap()
}

#[rstest]
#[case::list(Method::GET, "/prompts/list", "")]
#[case::versions(Method::GET, HISTORY, "")]
#[case::info(Method::GET, PATH, "")]
#[case::alias(Method::GET, "/prompts/welcome/info", "")]
#[case::create(Method::POST, "/prompts", CREATE)]
#[case::update(Method::PUT, PATH, CREATE)]
#[case::patch(Method::PATCH, PATH, PATCH)]
#[case::delete(Method::DELETE, PATH, "")]
#[tokio::test]
async fn oneshot_prompt_routes(
    #[case] method: Method,
    #[case] path: &str,
    #[case] body: &'static str,
) {
    let state = state_for(&config());
    let registry = Arc::clone(&state.shared.prompts);
    let app = router(state, Router::new(), Router::new());
    let spec: PromptSpec = serde_json::from_str(CREATE).unwrap();
    let previous = registry
        .write()
        .await
        .in_memory_prompts
        .insert("welcome::development".to_owned(), spec);
    assert!(previous.is_none());
    let anonymous = Request::builder()
        .method(method.clone())
        .uri(path)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();
    let denied = app.clone().oneshot(anonymous).await.unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);

    let response = send(&app, method.clone(), path, body).await;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    if method == Method::GET {
        assert_eq!(status, StatusCode::OK);
        if path == "/prompts/list" {
            let listing: Listing = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(listing.prompts.len(), 1);
            assert_eq!(listing.prompts[0].prompt_id, "welcome");
        }
    } else {
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        let failure: Failure = serde_json::from_slice(&bytes).unwrap();
        assert!(failure.detail.starts_with("DB not connected."));
    }
}

#[tokio::test]
async fn oneshot_unknown_subpath() {
    let path = "/prompts/welcome/extra";
    admit(path, "GET").unwrap_err();
    let app = router(state_for(&config()), Router::new(), Router::new());
    let response = send(&app, Method::GET, path, "").await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn database(usage: Option<Arc<RedisCache>>) -> (PostgresFixture, Arc<ServerState>) {
    let url = Environment::parse_from(["prompts"])
        .url
        .map(SecretString::from);
    let statements = pinned_schema::statements().await.unwrap();
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .unwrap();
    let manager = Manager::new(fixture.options.config.clone(), NoTls);
    let pool = Pool::builder(manager).max_size(1).build().unwrap();
    let loaded = config();
    let executor = chat_executor(&loaded, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let mut memory = shared(
        Arc::clone(&executor.model_cost),
        executor.client.clone(),
        BTreeMap::new(),
    )
    .unwrap();
    memory.db = Some(Arc::new(PostgresStore { pool: Some(pool) }));
    memory.redis.usage = usage;
    let state = ServerState::new(&loaded, Arc::new(executor), Arc::new(memory));
    (fixture, Arc::new(state))
}

async fn success(app: &Router, method: Method, path: &str, body: &'static str) -> PromptSpec {
    let response = send(app, method, path, body).await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn oneshot_shared_writes() {
    let (fixture, state) = database(None).await;
    let app = mount_prompts(Router::new(), &state).layer(Extension(master_caller()));
    let log = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(Arc::new(log.reopen().unwrap()))
        .with_max_level(Level::DEBUG)
        .finish();
    let _guard = set_default(subscriber);
    assert_versions(&app, &state).await;
    assert_history(&app).await;
    let deleted = send(&app, Method::DELETE, PATH, "").await;
    assert_eq!(deleted.status(), StatusCode::OK);
    let registry = state.shared.prompts.read().await;
    assert!(registry.in_memory_prompts.is_empty());
    assert!(registry.prompt_id_to_custom_prompt.is_empty());
    drop(registry);
    assert_eq!(
        send(&app, Method::GET, HISTORY, "").await.status(),
        StatusCode::NOT_FOUND
    );
    let events = fs::read_to_string(log.path()).unwrap();
    assert_eq!(events.matches("registered prompt callback").count(), 3);
    assert_eq!(events.matches("removed prompt callback").count(), 3);
    drop(app);
    drop(state);
    fixture.close_async().await.unwrap();
}

async fn usage_cache(redis: &RedisFixture) -> Arc<RedisCache> {
    let environment = BTreeMap::from([("REDIS_URL".to_owned(), redis.as_ref().to_owned())]);
    let request = RedisCacheRequest {
        overrides: RedisOverrides::default(),
        family: RedisCacheFamily::Standalone,
        namespace: Some("prompts".to_owned()),
        redis_flush_size: None,
    };
    connect_redis(
        &state_for(&config()),
        CacheEvents("prompt sync failed"),
        request,
        &environment,
    )
    .await
    .unwrap()
}

#[rstest]
#[case::create(Method::POST, "/prompts", CREATE, StatusCode::OK)]
#[case::update(Method::PUT, PATH, CREATE, StatusCode::OK)]
#[case::patch(Method::PATCH, PATH, PATCH, StatusCode::OK)]
#[case::delete(Method::DELETE, PATH, "", StatusCode::OK)]
#[case::history(Method::GET, HISTORY, "", StatusCode::OK)]
#[case::rejected(Method::POST, "/prompts", CREATE, StatusCode::INTERNAL_SERVER_ERROR)]
#[tokio::test]
async fn oneshot_config_sync(
    #[case] method: Method,
    #[case] path: &str,
    #[case] body: &'static str,
    #[case] expected: StatusCode,
) {
    let redis = RedisFixture::start().await.unwrap();
    let cache = usage_cache(&redis).await;
    let client = cache.transport.pubsub_client().await.unwrap();
    let channel = "prompts:litellm_proxy.config_change";
    let (fixture, state) = database(Some(cache)).await;
    let app = mount_prompts(Router::new(), &state).layer(Extension(master_caller()));
    if method != Method::POST {
        let seed = send(&app, Method::POST, "/prompts", CREATE).await;
        assert_eq!(seed.status(), StatusCode::OK);
    }
    if expected == StatusCode::INTERNAL_SERVER_ERROR {
        reject_inserts(&state).await;
    }
    let mut subscription = client.subscribe(&[channel.to_owned()]).await.unwrap();
    let publishes = method != Method::GET && expected == StatusCode::OK;
    let response = send(&app, method, path, body).await;
    assert_eq!(response.status(), expected);
    if expected == StatusCode::INTERNAL_SERVER_ERROR {
        let history = send(&app, Method::GET, HISTORY, "").await;
        assert_eq!(history.status(), StatusCode::NOT_FOUND);
    }
    // The marker follows every publication from the request, including unexpected duplicates.
    assert_eq!(client.publish(channel, "end").await.unwrap(), 1);
    if publishes {
        assert_message(
            &mut subscription,
            br#"{"object_type":"litellm_prompttable"}"#,
        )
        .await;
    }
    assert_message(&mut subscription, b"end").await;
    drop(app);
    drop(state);
    fixture.close_async().await.unwrap();
}

async fn assert_message(subscription: &mut LiveSubscription, expected: &[u8]) {
    let message = subscription
        .next_message(Duration::from_secs(2))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(message.payload, expected);
}

async fn reject_inserts(state: &ServerState) {
    // Reject the insert in PostgreSQL after the route has read the next version.
    let db = state.shared.db.as_ref().unwrap();
    let sql = format!(
        r#"ALTER TABLE "{}" ADD CHECK (version > 1)"#,
        PromptTable::TABLE
    );
    db.session()
        .await
        .unwrap()
        .batch_execute(&sql)
        .await
        .unwrap();
}

async fn assert_versions(app: &Router, state: &ServerState) {
    let registry = &state.shared.prompts;
    let created = success(app, Method::POST, "/prompts", CREATE).await;
    assert_eq!(created.prompt_id, "welcome.v1");
    assert_eq!(created.created_by.as_deref(), Some("default_user_id"));
    assert!(created.created_at.is_some());
    let updated = success(app, Method::PUT, PATH, CREATE).await;
    assert_eq!(updated.prompt_id, "welcome.v2");
    let patched = success(app, Method::PATCH, "/prompts/welcome.v1", PATCH).await;
    assert_eq!(patched.version, Some(1));
    let stored = registry
        .read()
        .await
        .resolve_prompt_spec("welcome", Some(1), None)
        .unwrap();
    assert_eq!(
        stored.litellm_params.dotprompt_content.as_deref(),
        Some("Updated")
    );
    assert_latest_info(app).await;
}

async fn assert_latest_info(app: &Router) {
    let info = send(
        app,
        Method::GET,
        "/prompts/welcome/info?environment=development",
        "",
    )
    .await;
    assert_eq!(info.status(), StatusCode::OK);
    let bytes = to_bytes(info.into_body(), 8192).await.unwrap();
    let view: Info = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(view.environments, ["development"]);
    assert_eq!(view.prompt_spec.version, Some(2));
}

async fn assert_history(app: &Router) {
    let history = send(app, Method::GET, HISTORY, "").await;
    let bytes = to_bytes(history.into_body(), 8192).await.unwrap();
    let listing: Listing = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(listing.prompts.len(), 2);
    assert_eq!(listing.prompts[0].version, Some(2));
    assert_eq!(
        listing.prompts[0]
            .litellm_params
            .dotprompt_content
            .as_deref(),
        Some("Hello")
    );
    assert_eq!(
        listing.prompts[1]
            .litellm_params
            .dotprompt_content
            .as_deref(),
        Some("Updated")
    );
}
