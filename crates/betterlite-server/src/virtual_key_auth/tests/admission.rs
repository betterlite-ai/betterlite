use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Extension;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use axum::routing::post;
use betterlite_auth::master_database_auth::ports::MasterKeyResolver;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;
use tower::ServiceExt as _;

use crate::routes;
use crate::state::ServerState;
use crate::virtual_key_auth::ports::CustomAuth;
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
    keyed_state_with("general_settings:\n  master_key: sk-master\n", fields)
}

fn keyed_state_with(source: &str, fields: &[(&str, JsonData)]) -> Arc<ServerState> {
    let mut state = state_yaml(source);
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

async fn body_text(response: Response) -> String {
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
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let text = body_text(denied).await;
    assert!(text.contains("gpt-denied"), "{text}");
    assert!(text.contains("key_model_access_denied"), "{text}");

    let allowed = application
        .oneshot(completion("gpt-allowed"))
        .await
        .expect("the request reaches the router");
    assert_eq!(allowed.status(), StatusCode::OK);
    assert_eq!(body_text(allowed).await, "user-1");
}

// the metrics exemption skips the admission only for /metrics itself, never for another route
#[tokio::test]
async fn metrics_exemption_does_not_skip_other_routes() {
    let state = keyed_state_with(
        "general_settings:\n  master_key: sk-master\nlitellm_settings:\n  require_auth_for_metrics_endpoint: false\n",
        &[
            ("token", JsonData::String("sk-test-hash".to_owned())),
            ("models", listed_models(&["gpt-allowed"])),
        ],
    );
    let response = application(state)
        .oneshot(completion("gpt-denied"))
        .await
        .expect("the request reaches the router");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let text = body_text(response).await;
    assert!(text.contains("key_model_access_denied"), "{text}");
}

#[tokio::test]
async fn provider_wildcard_grant_admits_a_listed_provider_model() {
    let state = keyed_state(&[
        ("token", JsonData::String("sk-test-hash".to_owned())),
        ("user_id", JsonData::String("user-1".to_owned())),
        ("models", listed_models(&["openai/*"])),
    ]);
    let response = application(state)
        .oneshot(completion("gpt-4o"))
        .await
        .expect("the request reaches the router");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_text(response).await, "user-1");
}

#[tokio::test]
async fn access_group_grant_is_denied_without_router_deployments() {
    let source = "model_list:\n  - model_name: gpt-4o\n    litellm_params:\n      \
                  model: openai/gpt-4o\n      api_key: dummy\n    model_info:\n      \
                  access_groups: [team-a-group]\ngeneral_settings:\n  master_key: sk-master\n";
    let state = keyed_state_with(
        source,
        &[
            ("token", JsonData::String("sk-test-hash".to_owned())),
            ("user_id", JsonData::String("user-1".to_owned())),
            ("models", listed_models(&["team-a-group"])),
        ],
    );
    let response = application(state)
        .oneshot(completion("gpt-4o"))
        .await
        .expect("the request reaches the router");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let text = body_text(response).await;
    assert!(text.contains("key_model_access_denied"), "{text}");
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
    let statements =
        catalog_statements(&PACKAGED_CATALOGS).expect("the packaged catalogs provide statements");
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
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

async fn seed_team(pool: &Pool) {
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
}

#[tokio::test]
async fn team_models_deny_a_member_key() {
    let (fixture, pool, database_url) = database().await;
    seed_team(&pool).await;
    // the custom hook resolves the caller the way B052's key validation cannot yet: its teams port is still None
    let yaml = format!(
        "general_settings:\n  master_key: sk-master\n  database_url: {database_url}\n  \
         custom_auth_run_common_checks: true\n"
    );
    let mut state = state_yaml(&yaml);
    let port: Arc<dyn CustomAuth> = Arc::new(CustomAnswer::fields(vec![
        ("user_id", JsonData::String("user-1".to_owned())),
        ("team_id", JsonData::String("team-1".to_owned())),
        ("models", listed_models(&["gpt-denied"])),
    ]));
    Arc::get_mut(&mut state)
        .expect("the state is unshared")
        .virtual_key_auth
        .custom = Some(port);
    let response = application(state)
        .oneshot(completion("gpt-denied"))
        .await
        .expect("the request reaches the router");
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let text = body_text(response).await;
    assert!(text.contains("gpt-denied"), "{text}");
    assert!(text.contains("team_model_access_denied"), "{text}");
    pool.close();
    fixture.close_async().await.expect("the fixture closes");
}
