#![cfg(test)]

use super::super::fields::Fields;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::{Extension, Router};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_config::loader::ConfigLoader;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_postgres_fixture::{connection::PostgresFixture, pinned_schema};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server::server::chat_setup::chat_executor;
use betterlite_server::state::{ServerState, shared::Shared};
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rand::{SeedableRng as _, rngs::StdRng};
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

pub struct Database {
    fixture: PostgresFixture,
    pub pool: Pool,
    pub state: Arc<ServerState>,
    router: Router,
    tasks: TaskTracker,
}

impl Database {
    pub async fn open(settings: &str) -> Self {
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
        let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(56)).unwrap();
        let shared = Shared {
            bundled_catalog: Arc::clone(&chat.bundled_catalog),
            client: chat.client.clone(),
            aws_credentials: AwsCredentialChain::from_environment(
                BTreeMap::new(),
                &chat.client,
                Arc::new(SecretLookup::environment_only()),
            )
            .unwrap(),
            environment: BTreeMap::new(),
        };
        let state = Arc::new(ServerState::new(&config, Arc::new(chat), Arc::new(shared)));
        let tasks = TaskTracker::new();
        let router = state
            .creation_test_router()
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

    pub async fn request(&self, body: &str, role: &str) -> (StatusCode, Fields) {
        let auth = UserAPIKeyAuth::construct(AuthInput::Dict(Fields::from([
            ("user_role".to_owned(), JsonData::String(role.to_owned())),
            (
                "user_id".to_owned(),
                JsonData::String("test-admin".to_owned()),
            ),
        ])))
        .unwrap();
        let request = Request::post("/user/new")
            .header("content-type", "application/json")
            .body(Body::from(body.to_owned()))
            .unwrap();
        let response = self
            .router
            .clone()
            .layer(Extension(auth))
            .oneshot(request)
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    pub async fn exec(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) {
        self.pool
            .get()
            .await
            .unwrap()
            .execute(sql, params)
            .await
            .unwrap();
    }

    pub async fn flag(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> bool {
        self.pool
            .get()
            .await
            .unwrap()
            .query_one(sql, params)
            .await
            .unwrap()
            .get(0)
    }

    pub async fn drain(&self) {
        self.tasks.close();
        self.tasks.wait().await;
    }

    pub async fn close(self) {
        self.tasks.close();
        self.tasks.wait().await;
        self.pool.close();
        self.fixture.close_async().await.unwrap();
    }
}

pub const DEFAULT_TEAMS: &str =
    "litellm_settings:\n  default_internal_user_params:\n    teams: [default-team]\n";
pub const TEAM: &str = r#"INSERT INTO "LiteLLM_TeamTable" (team_id, members_with_roles) VALUES ('default-team', '[]')"#;
pub const MEMBERSHIP: &str = r#"SELECT EXISTS(SELECT 1 FROM "LiteLLM_TeamMembership" WHERE team_id='default-team' AND user_id=$1)"#;
pub const USER: &str = r#"SELECT EXISTS(SELECT 1 FROM "LiteLLM_UserTable" WHERE user_id=$1)"#;
