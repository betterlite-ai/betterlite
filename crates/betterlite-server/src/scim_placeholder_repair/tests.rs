#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Request, StatusCode, header};
use betterlite_config::loader::ConfigLoader;
use betterlite_db::identity_rows::user::ScimPlaceholder;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::pinned_schema;
use betterlite_server_management::scim_records::placeholder_merge_result::PlaceholderMergeResult;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;
use tokio_postgres::NoTls;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;
use tracing::subscriber::set_default;

use super::routes;
use crate::routes::router;
use crate::routes::tests::{empty_config, state_for};
use crate::server::chat_setup::chat_executor;
use crate::server::inputs::StartupOutputs;
use crate::server::shared_state::shared_from_startup;
use crate::state::ServerState;
use crate::state::auth_key_lookup::Slot;

const LIST: &str = "/scim/v2/placeholders";
const MERGE: &str = "/scim/v2/placeholders/old/merge";
const SEED: &str = r#"
INSERT INTO "LiteLLM_UserTable" (user_id, sso_user_id, teams, user_role) VALUES
 ('old', NULL, '{zeta,alpha,beta}', 'internal_user'),
 ('actual', 'old', '{alpha}', 'internal_user');
INSERT INTO "LiteLLM_TeamTable" (team_id, members, members_with_roles) VALUES
 ('zeta', '{old,other}', '[{"user_id":"old","role":"user"}]'),
 ('alpha', '{}', '[{"user_id":"actual","role":"admin"},{"user_id":"old","role":"user"}]'),
 ('beta', '{old}', '[]');
UPDATE "LiteLLM_TeamTable" SET admins='{}', models='{}';
INSERT INTO "LiteLLM_TeamMembership" (user_id, team_id) VALUES
 ('old','zeta'), ('old','alpha'), ('actual','alpha'), ('old','beta');
"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Fixture {
    database: PostgresFixture,
    pool: Pool,
    app: Router,
}

impl Fixture {
    async fn open() -> Self {
        let url = Environment::parse_from(["placeholder-repair"])
            .url
            .map(SecretString::from);
        let schema = pinned_schema::statements().await.unwrap();
        let database = PostgresFixture::provision_with_statements(url.as_ref(), schema)
            .resolve()
            .await
            .unwrap();
        let address = database.options.url.expose_secret();
        let pool = Pool::builder(Manager::new(address.parse().unwrap(), NoTls))
            .build()
            .unwrap();
        let app = mounted(address, pool.clone()).await;
        let fixture = Self {
            database,
            pool,
            app,
        };
        fixture.execute(SEED).await;
        fixture
    }

    async fn execute(&self, sql: &str) {
        let client = self.pool.get().await.unwrap();
        client.batch_execute(sql).await.unwrap();
    }

    async fn check(&self, sql: &str) {
        let client = self.pool.get().await.unwrap();
        let row = client.query_one(sql, &[]).await.unwrap();
        assert!(row.get::<_, bool>(0), "{sql}");
    }

    async fn close(self) {
        drop(self.app);
        self.pool.close();
        self.database.close_async().await.unwrap();
    }
}

async fn mounted(address: &str, pool: Pool) -> Router {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&format!("general_settings:\n  database_url: '{address}'\n"))
    .unwrap();
    let executor = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let mut startup = StartupOutputs::in_memory().unwrap();
    startup.db = Some(Arc::new(PostgresStore { pool: Some(pool) }));
    let proxy = Arc::get_mut(&mut startup.proxy_config).unwrap();
    proxy
        .litellm_settings
        .load_yaml(serde_json::from_str(r#"{"scim_admin_group":"zeta"}"#).unwrap());
    proxy.general_settings.load_yaml(
        serde_json::from_str(
            r#"{"default_internal_user_params":{"user_role":"proxy_admin_viewer"}}"#,
        )
        .unwrap(),
    );
    let shared = shared_from_startup(
        &executor,
        startup,
        Arc::default(),
        &TaskTracker::new(),
        false,
    )
    .await
    .unwrap();
    let state = Arc::new(ServerState::new(&config, Arc::new(executor), shared));
    Slot::install(&state).await.unwrap();
    routes(&state)
}

async fn send(app: &Router, path: &str, status: StatusCode) -> Bytes {
    let request = if path == LIST {
        Request::get(path)
    } else {
        Request::post(path)
    };
    let response = app
        .clone()
        .oneshot(request.body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/json"
    );
    let actual = response.status();
    let body = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    assert_eq!(actual, status, "{body:?}");
    body
}

#[derive(Deserialize)]
struct FailureBody {
    error: Failure,
}

#[derive(Deserialize)]
struct Failure {
    message: String,
    #[serde(rename = "type")]
    kind: String,
    code: String,
    #[serde(rename = "param")]
    _param: (),
}

async fn refusal(app: &Router, path: &str, status: StatusCode) -> String {
    let body = send(app, path, status).await;
    let FailureBody { error } = serde_json::from_slice(&body).unwrap();
    assert_eq!(error.code, status.as_str());
    assert_eq!(error.kind, "internal_server_error");
    error.message
}

#[tokio::test]
async fn lists_only_unused_accounts() {
    let fixture = Fixture::open().await;
    fixture.execute(r#"
        INSERT INTO "LiteLLM_UserTable" (user_id,sso_user_id,user_email,teams) VALUES
        ('own','','own@example.org','{}'), ('keyed',NULL,NULL,'{}'), ('solo',NULL,NULL,'{}'),
        ('keyed-target','keyed',NULL,'{}'), ('own-target','own',NULL,'{}'),
        ('another',NULL,'OLD','{}');
        INSERT INTO "LiteLLM_VerificationToken" (token,user_id,blocked) VALUES ('owned','keyed',true);
    "#).await;
    let bytes = send(&fixture.app, LIST, StatusCode::OK).await;
    let rows: Vec<ScimPlaceholder> = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        rows,
        [ScimPlaceholder {
            placeholder_user_id: "old".to_owned(),
            resolved_user_ids: vec!["actual".to_owned(), "another".to_owned()],
            team_ids: vec!["zeta".to_owned(), "alpha".to_owned(), "beta".to_owned()],
        }]
    );
    fixture.close().await;
}

#[tokio::test]
async fn guards_precede_roster_changes() {
    let fixture = Fixture::open().await;
    fixture
        .execute(
            r#"
        UPDATE "LiteLLM_UserTable" SET sso_user_id = '' WHERE user_id = 'old';
        INSERT INTO "LiteLLM_VerificationToken" (token,user_id,blocked) VALUES
        ('blocked','old',true), ('active','old',false), ('unset','old',NULL);
    "#,
        )
        .await;
    let conflict = StatusCode::CONFLICT;
    let signed = refusal(&fixture.app, MERGE, conflict).await;
    assert!(signed.contains("SSO identity"));
    fixture
        .check(r#"SELECT teams='{alpha}' FROM "LiteLLM_UserTable" WHERE user_id='actual'"#)
        .await;
    fixture
        .execute(r#"UPDATE "LiteLLM_UserTable" SET sso_user_id = NULL"#)
        .await;
    let all_keys = refusal(&fixture.app, MERGE, conflict).await;
    assert!(all_keys.contains("3 virtual keys"));
    fixture
        .execute(r#"DELETE FROM "LiteLLM_VerificationToken" WHERE blocked IS NOT TRUE"#)
        .await;
    let blocked = refusal(&fixture.app, MERGE, conflict).await;
    assert!(blocked.contains("1 virtual key"));
    fixture
        .check(r#"SELECT count(*)=1 AND bool_and(blocked) FROM "LiteLLM_VerificationToken" WHERE user_id='old'"#)
        .await;
    fixture
        .check(r#"SELECT count(*)=3 FROM "LiteLLM_TeamMembership" WHERE user_id='old'"#)
        .await;
    fixture.close().await;
}

#[tokio::test]
async fn requires_one_other_account() {
    let fixture = Fixture::open().await;
    let conflict = StatusCode::CONFLICT;
    fixture
        .execute(
            r#"
        UPDATE "LiteLLM_UserTable" SET sso_user_id = NULL;
        UPDATE "LiteLLM_UserTable" SET user_email = 'old' WHERE user_id = 'old';
    "#,
        )
        .await;
    assert!(
        refusal(&fixture.app, MERGE, conflict)
            .await
            .contains("no other account")
    );
    fixture.execute(r#"
        UPDATE "LiteLLM_UserTable" SET sso_user_id = 'old' WHERE user_id = 'actual';
        INSERT INTO "LiteLLM_UserTable" (user_id,user_email) VALUES ('second','OLD'), ('third','Old');
    "#).await;
    assert!(
        refusal(&fixture.app, MERGE, conflict)
            .await
            .contains("3 accounts (actual, second, third)")
    );
    fixture.check(r#"SELECT teams = '{alpha}' AND user_role = 'internal_user' FROM "LiteLLM_UserTable" WHERE user_id='actual'"#).await;
    fixture
        .check(r#"SELECT count(*) = 3 FROM "LiteLLM_TeamMembership" WHERE user_id='old'"#)
        .await;
    fixture.close().await;
}

#[tokio::test]
async fn migrates_all_rosters_in_order() {
    let fixture = Fixture::open().await;
    let response = send(&fixture.app, MERGE, StatusCode::OK).await;
    let result: PlaceholderMergeResult = serde_json::from_slice(&response).unwrap();
    assert_eq!(result.placeholder_user_id, "old");
    assert_eq!(result.merged_into_user_id, "actual");
    assert_eq!(result.team_ids, ["zeta", "alpha", "beta"]);
    fixture.check(r#"SELECT teams = '{alpha,zeta,beta}' AND user_role = 'proxy_admin' FROM "LiteLLM_UserTable" WHERE user_id='actual'"#).await;
    fixture
        .check(
            r#"SELECT count(*) = 3 AND bool_and(user_id='actual') FROM "LiteLLM_TeamMembership""#,
        )
        .await;
    fixture.check(r#"SELECT bool_and(
        NOT ('old' = ANY(members)) AND jsonb_array_length(roster)=1
        AND roster->0->>'user_id'='actual'
        AND roster->0->>'role'=CASE WHEN team_id='alpha' THEN 'admin' ELSE 'user' END)
        FROM (SELECT team_id, members, (members_with_roles #>> '{}')::jsonb AS roster FROM "LiteLLM_TeamTable") AS teams"#).await;
    fixture
        .check(r#"SELECT members = '{other}' FROM "LiteLLM_TeamTable" WHERE team_id='zeta'"#)
        .await;
    assert!(
        refusal(&fixture.app, MERGE, StatusCode::NOT_FOUND)
            .await
            .contains("old")
    );
    fixture.close().await;
}

#[tokio::test]
async fn logs_the_completed_merge() {
    let fixture = Fixture::open().await;
    let log = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(Arc::new(log.reopen().unwrap()))
        .with_ansi(false)
        .finish();
    let guard = set_default(subscriber);
    let _body = send(&fixture.app, MERGE, StatusCode::OK).await;
    drop(guard);
    let records = fs::read_to_string(log.path()).unwrap();
    let merged = records
        .lines()
        .find(|line| line.contains("SCIM: merged placeholder user"))
        .unwrap();
    assert!(merged.contains("user_id=old"));
    assert!(merged.contains("target=actual"));
    assert!(merged.contains(r#"team_ids=["zeta", "alpha", "beta"]"#));
    fixture.close().await;
}

#[tokio::test]
async fn folds_email_and_excludes_self() {
    let fixture = Fixture::open().await;
    fixture
        .execute(
            r#"
        INSERT INTO "LiteLLM_UserTable" (user_id, user_email, teams) VALUES
        (' Person@example.org ', 'person@example.org', '{}'),
        ('recipient', 'PERSON@EXAMPLE.ORG', '{}');
    "#,
        )
        .await;
    let path = "/scim/v2/placeholders/%20Person@example.org%20/merge";
    let response = send(&fixture.app, path, StatusCode::OK).await;
    let result: PlaceholderMergeResult = serde_json::from_slice(&response).unwrap();
    assert_eq!(result.placeholder_user_id, " Person@example.org ");
    assert_eq!(result.merged_into_user_id, "recipient");
    assert!(result.team_ids.is_empty());
    fixture.check(r#"SELECT user_role='proxy_admin_viewer' FROM "LiteLLM_UserTable" WHERE user_id='recipient'"#).await;
    fixture.close().await;
}

#[tokio::test]
async fn missing_team_stops_at_first_error() {
    let fixture = Fixture::open().await;
    fixture
        .execute(r#"UPDATE "LiteLLM_UserTable" SET teams='{zeta,gone,beta}' WHERE user_id='old'"#)
        .await;
    assert!(
        refusal(&fixture.app, MERGE, StatusCode::NOT_FOUND)
            .await
            .contains("gone")
    );
    fixture.check(r#"SELECT teams='{alpha,zeta}' AND user_role='internal_user' FROM "LiteLLM_UserTable" WHERE user_id='actual'"#).await;
    fixture
        .check(r#"SELECT count(*)=3 FROM "LiteLLM_TeamMembership" WHERE user_id='old'"#)
        .await;
    fixture.close().await;
}

#[tokio::test]
async fn failed_delete_keeps_the_adds() {
    let fixture = Fixture::open().await;
    fixture
        .execute(
            r#"
        CREATE TABLE reference_guard (id TEXT REFERENCES "LiteLLM_UserTable" (user_id));
        INSERT INTO reference_guard VALUES ('old');
    "#,
        )
        .await;
    let message = refusal(&fixture.app, MERGE, StatusCode::INTERNAL_SERVER_ERROR).await;
    assert!(message.contains("user row"));
    fixture.check(r#"SELECT teams='{alpha,zeta,beta}' AND user_role='internal_user' FROM "LiteLLM_UserTable" WHERE user_id='actual'"#).await;
    fixture
        .check(r#"SELECT count(*)=1 FROM "LiteLLM_UserTable" WHERE user_id='old'"#)
        .await;
    fixture
        .check(r#"SELECT count(*)=0 FROM "LiteLLM_TeamMembership" WHERE user_id='old'"#)
        .await;
    fixture.close().await;
}

#[tokio::test]
async fn role_failure_follows_deletion() {
    let fixture = Fixture::open().await;
    fixture.execute(r#"ALTER TABLE "LiteLLM_UserTable" ADD CONSTRAINT refuse_admin CHECK (user_role <> 'proxy_admin')"#).await;
    let message = refusal(&fixture.app, MERGE, StatusCode::INTERNAL_SERVER_ERROR).await;
    assert!(message.contains("role"));
    fixture
        .check(r#"SELECT count(*)=0 FROM "LiteLLM_UserTable" WHERE user_id='old'"#)
        .await;
    fixture.check(r#"SELECT teams='{alpha,zeta,beta}' AND user_role='internal_user' FROM "LiteLLM_UserTable" WHERE user_id='actual'"#).await;
    fixture.close().await;
}

#[tokio::test]
async fn database_is_required() {
    let app = routes(&state_for(&empty_config()));
    let status = StatusCode::INTERNAL_SERVER_ERROR;
    assert!(refusal(&app, LIST, status).await.contains("database"));
    assert!(refusal(&app, MERGE, status).await.contains("database"));
}

#[tokio::test]
async fn failed_add_keeps_first_team() {
    let fixture = Fixture::open().await;
    fixture
        .execute(
            r#"ALTER TABLE "LiteLLM_TeamMembership" ADD CONSTRAINT refuse_target
        CHECK (user_id <> 'actual' OR team_id <> 'beta')"#,
        )
        .await;
    let message = refusal(&fixture.app, MERGE, StatusCode::INTERNAL_SERVER_ERROR).await;
    assert!(message.contains("add actual to beta"));
    fixture.check(r#"SELECT teams='{alpha,zeta}' AND user_role='internal_user' FROM "LiteLLM_UserTable" WHERE user_id='actual'"#).await;
    fixture
        .check(r#"SELECT count(*)=3 FROM "LiteLLM_TeamMembership" WHERE user_id='old'"#)
        .await;
    fixture.check(r#"SELECT count(*)=1 FROM "LiteLLM_TeamMembership" WHERE user_id='actual' AND team_id='zeta'"#).await;
    fixture.close().await;
}

#[tokio::test]
async fn reads_keys_before_rejecting() {
    let fixture = Fixture::open().await;
    fixture
        .execute(
            r#"UPDATE "LiteLLM_UserTable" SET sso_user_id='own' WHERE user_id='old';
        ALTER TABLE "LiteLLM_VerificationToken" RENAME TO inaccessible_keys"#,
        )
        .await;
    let status = StatusCode::INTERNAL_SERVER_ERROR;
    assert!(
        refusal(&fixture.app, MERGE, status)
            .await
            .contains("verification tokens")
    );
    assert!(
        refusal(&fixture.app, LIST, status)
            .await
            .contains("placeholders")
    );
    let missing = "/scim/v2/placeholders/absent/merge";
    assert!(
        refusal(&fixture.app, missing, StatusCode::NOT_FOUND)
            .await
            .contains("absent")
    );
    fixture.close().await;
}

#[rstest]
#[case::list(LIST)]
#[case::merge(MERGE)]
#[tokio::test]
async fn rejects_anonymous_requests(#[case] path: &str) {
    let mut config = empty_config();
    config.general_settings.master_key = Some(SecretString::from("sk-scim-master"));
    let application = router(state_for(&config), Router::new(), Router::new());
    let body = send(&application, path, StatusCode::UNAUTHORIZED).await;
    assert!(
        String::from_utf8(body.to_vec())
            .unwrap()
            .contains("auth_error")
    );
}
