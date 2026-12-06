#![cfg(test)]

use std::sync::Arc;

use axum::body::{Bytes, to_bytes};
use axum::extract::{Extension, Path, State};
use axum::http::{Method, StatusCode};
use axum::response::Response;
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey, UserIdentity,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType};
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::migration_ledger::baseline::{PACKAGED_CATALOGS, catalog_statements};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use jiff::tz::TimeZoneDatabase;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

use crate::auth::auth_identity::AuthContext;

use super::{BudgetRouteState, read_or_delete, set};

const GROUP: &str = "production-models";
const DATABASE_MISSING: &str = r#"{"detail":{"error":"Database not connected."}}"#;
const INTERNAL_ERROR: &str =
    r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#;

fn route_state(store: Option<PostgresStore>) -> Arc<BudgetRouteState> {
    Arc::new(BudgetRouteState {
        store: store.map(Arc::new),
        availability: Availability::default(),
        settings: BudgetResetSettings::default(),
        timezones: TimeZoneDatabase::from_env(),
    })
}

fn caller() -> Extension<AuthContext> {
    Extension(AuthContext {
        principal: Principal {
            principal_type: PrincipalType::ServiceAccount,
            subject: "user-1".to_owned(),
            issuer: None,
            audience: Vec::new(),
            user: Some(UserIdentity {
                id: "user-1".to_owned(),
                external_id: None,
                user_name: None,
                email: None,
                display_name: None,
            }),
            organization: None,
            teams: Vec::new(),
            project: None,
            end_user: None,
            roles: Vec::new(),
            scopes: Vec::new(),
            auth_method: AuthMethod::ApiKey,
            credential_ref: CredentialRef::default(),
            network: NetworkContext::default(),
            source_key: SourceKey::default(),
        },
    })
}

async fn text_of(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body");
    String::from_utf8(bytes.to_vec()).expect("a UTF-8 body")
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

// a real writer pool behind the route state, with the packaged catalogs as the schema
async fn postgres_state() -> (PostgresFixture, Pool, Arc<BudgetRouteState>) {
    let url = Environment::parse_from(["model-group-budget-route-tests"])
        .url
        .map(SecretString::from);
    let statements = catalog_statements(&PACKAGED_CATALOGS).expect("the migration text");
    let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
        .resolve()
        .await
        .expect("the database fixture");
    let pool = Pool::builder(Manager::new(
        fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("the database url"),
        NoTls,
    ))
    .max_size(1)
    .build()
    .expect("the database pool");
    let state = route_state(Some(PostgresStore {
        pool: Some(pool.clone()),
    }));
    (fixture, pool, state)
}

#[tokio::test]
async fn missing_store_answers_database_not_connected() {
    let get = read_or_delete(
        State(route_state(None)),
        Some(caller()),
        Path(GROUP.to_owned()),
        Method::GET,
    )
    .await;
    assert_eq!(get.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(text_of(get).await, DATABASE_MISSING);

    let delete = read_or_delete(
        State(route_state(None)),
        Some(caller()),
        Path(GROUP.to_owned()),
        Method::DELETE,
    )
    .await;
    assert_eq!(delete.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(text_of(delete).await, DATABASE_MISSING);

    let put = Box::pin(set(
        State(route_state(None)),
        Some(caller()),
        Path(GROUP.to_owned()),
        Bytes::from_static(br#"{"max_budget": 5}"#),
    ))
    .await;
    assert_eq!(put.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(text_of(put).await, DATABASE_MISSING);
}

#[tokio::test]
async fn connected_store_without_a_pool_reports_the_internal_error() {
    let response = read_or_delete(
        State(route_state(Some(PostgresStore { pool: None }))),
        Some(caller()),
        Path(GROUP.to_owned()),
        Method::GET,
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(text_of(response).await, INTERNAL_ERROR);
}

#[tokio::test]
async fn unauthenticated_answers_before_the_database_check() {
    let response = read_or_delete(
        State(route_state(None)),
        None,
        Path(GROUP.to_owned()),
        Method::GET,
    )
    .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = text_of(response).await;
    assert!(body.contains(r#""type":"auth_error""#), "{body}");
    assert!(body.contains(r#""param":"None""#), "{body}");
    assert!(body.contains(r#""code":"401""#), "{body}");
}

const GROUP_DEPLOYMENT: &str = r#"
INSERT INTO "LiteLLM_ProxyModelTable"
    ("model_id", "model_name", "litellm_params", "model_info", "created_by", "updated_by")
    VALUES ('d1', 'gpt-4o', '{}', '{"access_groups": ["production-models"]}', 'seed', 'seed');
"#;

const SEEDED_BUDGET: &str = r#"
INSERT INTO "LiteLLM_BudgetTable"
    ("budget_id", "max_budget", "soft_budget", "budget_duration", "budget_reset_at", "created_by", "updated_by")
    VALUES ('budget-1', 25.0, NULL, NULL, NULL, 'seed', 'seed');
"#;

const SEEDED_LINK: &str = r#"
INSERT INTO "LiteLLM_ModelAccessGroupBudgetTable"
    ("access_group_name", "spend", "budget_id", "created_by", "updated_by")
    VALUES ('production-models', 3.5, 'budget-1', 'seed', 'seed');
"#;

#[tokio::test]
async fn read_and_delete_reach_their_own_queries() {
    let (fixture, pool, state) = postgres_state().await;
    {
        let client = pool.get().await.expect("the database connection");
        client
            .batch_execute(&format!("{GROUP_DEPLOYMENT}{SEEDED_BUDGET}{SEEDED_LINK}"))
            .await
            .expect("the seeded rows")
    };
    let read = read_or_delete(
        State(Arc::clone(&state)),
        Some(caller()),
        Path(GROUP.to_owned()),
        Method::GET,
    )
    .await;
    assert_eq!(read.status(), StatusCode::OK);
    let read_body = text_of(read).await;
    assert!(
        read_body.contains(r#""budget_id":"budget-1""#),
        "{read_body}"
    );
    assert!(read_body.contains(r#""spend":3.5"#), "{read_body}");
    let deleted = read_or_delete(
        State(Arc::clone(&state)),
        Some(caller()),
        Path(GROUP.to_owned()),
        Method::DELETE,
    )
    .await;
    assert_eq!(deleted.status(), StatusCode::OK);
    let deleted_body = text_of(deleted).await;
    assert!(
        deleted_body.contains(r#""budget_deleted":true"#),
        "{deleted_body}"
    );
    pool.close();
    fixture.close_async().await.expect("the fixture teardown");
}
