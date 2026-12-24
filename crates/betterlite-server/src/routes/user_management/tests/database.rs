#![cfg(test)]

use super::assembly;
use crate::app::spend::cli_writer_store;
use crate::routes::tests::{state_for, state_over};
use crate::state::ServerState;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::{Extension, Router};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_postgres_fixture::{connection::PostgresFixture, pinned_schema};
use betterlite_server_management::user_management::fields::Fields;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio_postgres::{Config, NoTls, types::ToSql};
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(super) struct Database {
    pub(super) fixture: PostgresFixture,
    pub(super) pool: Pool,
    pub(super) state: Arc<ServerState>,
    pub(super) router: Router,
    pub(super) tasks: TaskTracker,
}

impl Database {
    pub(super) async fn open(settings: &str) -> Self {
        let url = Environment::parse_from(["user-creation-tests"])
            .url
            .map(SecretString::from);
        let statements = pinned_schema::statements().await.unwrap();
        let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .unwrap();
        let connection: Config = fixture.options.url.expose_secret().parse().unwrap();
        let pool = Pool::builder(Manager::new(connection, NoTls))
            .max_size(4)
            .build()
            .unwrap();
        let text = format!(
            "general_settings:\n  master_key: test-user-master\n  database_url: {}\n{settings}",
            fixture.options.url.expose_secret()
        );
        let config = ConfigLoader {
            lookup: BTreeMap::<String, String>::new(),
        }
        .load(&text)
        .unwrap();
        let store = cli_writer_store(&state_for(&config));
        let state = state_over(&config, store.map(RoutedStores::writer_only));
        let tasks = TaskTracker::new();
        let router = assembly::creation_test_router(&state)
            .await
            .unwrap()
            .layer(Extension(tasks.clone()));
        Self {
            fixture,
            pool,
            state,
            router,
            tasks,
        }
    }

    pub(super) async fn request(&self, body: &str, role: &str) -> (StatusCode, Fields) {
        post(self.router.clone(), "/user/new", body, role).await
    }

    pub(super) async fn flag(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> bool {
        self.pool
            .get()
            .await
            .unwrap()
            .query_one(sql, params)
            .await
            .unwrap()
            .get(0)
    }

    pub(super) async fn drain(&self) {
        self.tasks.close();
        self.tasks.wait().await;
    }

    pub(super) async fn close(self) {
        self.tasks.close();
        self.tasks.wait().await;
        self.pool.close();
        self.fixture.close_async().await.unwrap();
    }
}

pub(super) const DEFAULT_TEAMS: &str =
    "litellm_settings:\n  default_internal_user_params:\n    teams: [default-team]\n";
pub(super) const TEAM: &str = r#"INSERT INTO "LiteLLM_TeamTable" (team_id, members_with_roles) VALUES ('default-team', '[]')"#;
pub(super) const MEMBERSHIP: &str = r#"SELECT EXISTS(SELECT 1 FROM "LiteLLM_TeamMembership" WHERE team_id='default-team' AND user_id=$1)"#;
pub(super) const USER: &str =
    r#"SELECT EXISTS(SELECT 1 FROM "LiteLLM_UserTable" WHERE user_id=$1)"#;

// one caller for every creation route, so a test of another route on this database posts the same way
pub(super) async fn post(
    router: Router,
    path: &str,
    body: &str,
    role: &str,
) -> (StatusCode, Fields) {
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(Fields::from([
        ("user_role".to_owned(), JsonData::String(role.to_owned())),
        (
            "user_id".to_owned(),
            JsonData::String("test-admin".to_owned()),
        ),
    ])))
    .unwrap();
    let request = Request::post(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let response = router
        .layer(Extension(auth))
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}
