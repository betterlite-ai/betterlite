use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Extension;
use axum::http::{Request, StatusCode};
use axum::routing::post;
use betterlite_auth::master_database_auth::ports::MasterKeyResolver;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::sql::BASELINE;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;
use tower::ServiceExt as _;

use crate::routes;
use crate::state::ServerState;
use crate::virtual_key_auth::tests::support::*;

async fn echo_token(Extension(token): Extension<UserAPIKeyAuth>) -> String {
    token_view(&token).user_id.unwrap_or_default()
}

fn application(state: Arc<ServerState>) -> Router {
    routes::router(
        state,
        Arc::new(AtomicBool::new(false)),
        Router::new().route("/v1/chat/completions", post(echo_token)),
        Router::new(),
    )
}

fn keyed_state(fields: &[(&str, JsonData)]) -> Arc<ServerState> {
    let mut state = state_yaml("general_settings:\n  master_key: sk-master\n");
    let resolver = Arc::new(FakeResolver::token(token(fields)));
    let port: Arc<dyn MasterKeyResolver> = Arc::<FakeResolver>::clone(&resolver);
    let slot = Arc::get_mut(&mut state).expect("the state is unshared");
    slot.auth_key_validation.has_database = true;
    *slot
        .master_database_auth
        .resolver
        .lock()
        .expect("the resolver slot locks") = Some(port);
    state
}

fn listed_models(models: &[&str]) -> JsonData {
    JsonData::Array(
        models
            .iter()
            .map(|model| JsonData::String((*model).to_owned()))
            .collect(),
    )
}

fn completion(model: &str) -> Request<Body> {
    Request::post("/v1/chat/completions")
        .header("authorization", "Bearer sk-test")
        .header("content-type", "application/json")
        .body(Body::from(format!(r#"{{"model":"{model}"}}"#)))
        .expect("the request builds")
}

async fn body_text(response: axum::response::Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body is readable");
    String::from_utf8(bytes.to_vec()).expect("the body is UTF-8")
}

#[tokio::test]
async fn key_model_grant_denies_an_unlisted_model() {
    let state = keyed_state(&[
        ("token", JsonData::String("sk-test-hash".to_owned())),
        ("user_id", JsonData::String("user-1".to_owned())),
        ("models", listed_models(&["gpt-allowed"])),
    ]);
    let application = application(state);
    let denied = application
        .clone()
        .oneshot(completion("gpt-denied"))
        .await
        .expect("the request reaches the router");
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    let text = body_text(denied).await;
    assert!(text.contains("gpt-denied"), "{text}");

    let allowed = application
        .oneshot(completion("gpt-allowed"))
        .await
        .expect("the request reaches the router");
    assert_eq!(allowed.status(), StatusCode::OK);
    assert_eq!(body_text(allowed).await, "user-1");
}

#[tokio::test]
async fn agent_key_without_a_managed_port_is_refused() {
    let state = keyed_state(&[
        ("token", JsonData::String("sk-test-hash".to_owned())),
        ("user_id", JsonData::String("user-1".to_owned())),
        ("agent_id", JsonData::String("agent-1".to_owned())),
        ("models", listed_models(&["gpt-allowed"])),
    ]);
    let response = application(state)
        .oneshot(completion("gpt-allowed"))
        .await
        .expect("the request reaches the router");
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let text = body_text(response).await;
    assert!(
        text.contains("Managed agent policy requires a database"),
        "{text}"
    );
}

#[tokio::test]
async fn handler_sees_the_admitted_token() {
    let state = keyed_state(&[
        ("token", JsonData::String("sk-test-hash".to_owned())),
        ("user_id", JsonData::String("user-1".to_owned())),
        ("models", listed_models(&["gpt-allowed"])),
    ]);
    let response = application(state)
        .oneshot(completion("gpt-allowed"))
        .await
        .expect("the request reaches the router");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_text(response).await, "user-1");
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn database() -> (PostgresFixture, Pool, String) {
    let url = Environment::parse_from(["virtual-key-admission-tests"])
        .url
        .map(SecretString::from);
    let fixture =
        PostgresFixture::provision_with_statements(url.as_ref(), vec![BASELINE.to_owned()])
            .resolve()
            .await
            .expect("a Postgres database fixture");
    let database_url = fixture.options.url.expose_secret().to_owned();
    let manager = Manager::new(
        fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("the fixture URL parses"),
        NoTls,
    );
    let pool = Pool::builder(manager)
        .max_size(1)
        .build()
        .expect("the fixture pool builds");
    (fixture, pool, database_url)
}

#[tokio::test]
async fn team_models_deny_a_member_key() {
    let (fixture, pool, database_url) = database().await;
    let client = pool.get().await.expect("a fixture connection");
    client
        .batch_execute(
            r#"
        INSERT INTO "LiteLLM_TeamTable" ("team_id", "team_alias", "models")
            VALUES ('team-1', 'Team One', ARRAY['gpt-allowed']);
    "#,
        )
        .await
        .expect("the seeded team inserts");
    drop(client);
    let yaml =
        format!("general_settings:\n  master_key: sk-master\n  database_url: {database_url}\n");
    let mut state = state_yaml(&yaml);
    let resolver = Arc::new(FakeResolver::token(token(&[
        ("token", JsonData::String("sk-test-hash".to_owned())),
        ("user_id", JsonData::String("user-1".to_owned())),
        ("team_id", JsonData::String("team-1".to_owned())),
        ("models", listed_models(&["gpt-allowed"])),
    ])));
    let port: Arc<dyn MasterKeyResolver> = Arc::<FakeResolver>::clone(&resolver);
    let slot = Arc::get_mut(&mut state).expect("the state is unshared");
    slot.auth_key_validation.has_database = true;
    *slot
        .master_database_auth
        .resolver
        .lock()
        .expect("the resolver slot locks") = Some(port);
    let response = application(state)
        .oneshot(completion("gpt-denied"))
        .await
        .expect("the request reaches the router");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let text = body_text(response).await;
    assert!(text.contains("gpt-denied"), "{text}");
    pool.close();
    fixture.close_async().await.expect("the fixture closes");
}
