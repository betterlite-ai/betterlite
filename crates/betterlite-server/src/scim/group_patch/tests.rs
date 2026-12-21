#![cfg(test)]

use super::routes;
use crate::routes::tests::{empty_config, state_for};
use crate::server::{chat_setup::chat_executor, shared_state::shared};
use crate::state::{ServerState, auth_key_lookup::Slot};
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::{Extension, Router};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::Payload;
use betterlite_db::postgres_store::session::{DbSession, PostgresStore};
use betterlite_postgres_fixture::{connection::PostgresFixture, pinned_schema};
use betterlite_server_base::auth_context::testing::master_caller;
use betterlite_server_management::scim_records::group::Group;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use futures_util::future::join;
use rand::{SeedableRng as _, rngs::StdRng};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;
use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::time::timeout;
use tokio_postgres::NoTls;
use tower::ServiceExt as _;
use tracing::{Level, subscriber::set_default};

const SEED: &str = r#"
INSERT INTO "LiteLLM_TeamTable" (team_id,team_alias,members_with_roles,members,metadata)
VALUES ('ops','Admins','[{"role":"user","user_id":"old"},{"role":"user","user_id":"same"}]',
 ARRAY['legacy'],'{"keep":1,"scim_managed":false,"drop":true}');
INSERT INTO "LiteLLM_UserTable" (user_id,user_role,teams,sso_user_id) VALUES
 ('old','proxy_admin',ARRAY['ops'],'A"B'), ('same','internal_user',ARRAY['ops'],NULL),
 ('new','internal_user_viewer','{}',NULL), ('race','internal_user','{}',NULL);
"#;
const DELTA: &str = r#"
 {"op":"REMOVE","path":"MEMBERS[value eq \"A\\\"B\"]"},
 {"op":"add","path":"Members","value":["new","same"]}"#;
const ABSOLUTE: &str = r#"
 {"op":"replace","path":"members","value":["old","same"]},
 {"op":"remove","path":"members","value":"old"},
 {"op":"add","path":"members","value":{"value":"new","type":"User"}}"#;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

struct Database {
    fixture: PostgresFixture,
    store: Arc<PostgresStore>,
    state: Arc<ServerState>,
    app: Router,
}

fn authenticated(state: &Arc<ServerState>) -> Router {
    let identity = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    routes(state).layer(Extension(identity))
}

async fn send(app: &Router, body: &str, status: StatusCode) -> Bytes {
    let request = Request::patch("/scim/v2/Groups/ops")
        .header(header::CONTENT_TYPE, "application/scim+json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let mime = if status == StatusCode::OK {
        "application/scim+json"
    } else {
        "application/json"
    };
    assert_eq!(response.headers()[header::CONTENT_TYPE], mime);
    let actual = response.status();
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    assert_eq!(actual, status, "{}", str::from_utf8(&bytes).unwrap());
    bytes
}

impl Database {
    async fn open() -> Self {
        let url = Environment::parse_from(["group-patch"])
            .url
            .map(SecretString::from);
        let mut statements = pinned_schema::statements().await.unwrap();
        statements.push(SEED.to_owned());
        let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .unwrap();
        let pool = Pool::builder(Manager::new(fixture.options.config.clone(), NoTls))
            .max_size(6)
            .build()
            .unwrap();
        let store = Arc::new(PostgresStore { pool: Some(pool) });
        let state = Self::server(&fixture, &store);
        Slot::install(&state).await.unwrap();
        let app = authenticated(&state);
        Self {
            fixture,
            store,
            state,
            app,
        }
    }

    fn server(fixture: &PostgresFixture, store: &Arc<PostgresStore>) -> Arc<ServerState> {
        let source = format!(
            "general_settings:\n  database_url: {}\nlitellm_settings: {{scim_admin_group: Admins}}",
            fixture.options.url.expose_secret()
        );
        let env = BTreeMap::<String, String>::new();
        let config = ConfigLoader {
            lookup: env.clone(),
        }
        .load(&source)
        .unwrap();
        let executor = chat_executor(&config, &env, StdRng::seed_from_u64(64)).unwrap();
        let mut deps = shared(
            Arc::clone(&executor.bundled_catalog),
            executor.client.clone(),
            env,
        )
        .unwrap();
        deps.db = Some(Arc::clone(store));
        Arc::new(ServerState::new(
            &config,
            Arc::new(executor),
            Arc::new(deps),
        ))
    }

    async fn success(&self, operations: &str) -> Group {
        let body = format!(r#"{{"Operations":[{operations}]}}"#);
        let bytes = send(&self.app, &body, StatusCode::OK).await;
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn failure(&self, operations: &str, status: StatusCode) -> String {
        let body = format!(r#"{{"Operations":[{operations}]}}"#);
        let bytes = send(&self.app, &body, status).await;
        let payload: Payload = serde_json::from_slice(&bytes).unwrap();
        let JsonData::Object(error) = &payload.0["error"] else {
            panic!()
        };
        assert_eq!(error["code"], JsonData::String(status.as_str().to_owned()));
        assert_eq!(
            error["type"],
            JsonData::String("internal_server_error".to_owned())
        );
        assert_eq!(error["param"], JsonData::Null);
        let JsonData::String(message) = &error["message"] else {
            panic!()
        };
        message.clone()
    }

    async fn execute(&self, sql: &str) {
        let session = self.store.session().await.unwrap();
        session.batch_execute(sql).await.unwrap();
    }

    async fn verify(&self, sql: &str) {
        let session = self.store.session().await.unwrap();
        let row = session.query_one(sql, &[]).await.unwrap();
        assert!(row.get::<_, bool>(0), "{sql}");
    }

    async fn concurrent(&self, operations: &str) -> Group {
        let mut client = self.store.session().await.unwrap();
        let writer = client.transaction().await.unwrap();
        writer.batch_execute(r#"
        UPDATE "LiteLLM_TeamTable" SET members_with_roles='[{"role":"user","user_id":"old"},{"role":"user","user_id":"race"}]';
        UPDATE "LiteLLM_UserTable" SET teams='{}' WHERE user_id='same';
        UPDATE "LiteLLM_UserTable" SET teams=ARRAY['ops'] WHERE user_id='race';
        "#).await.unwrap();
        let (group, ()) = timeout(
            Duration::from_secs(15),
            join(self.success(operations), release_when_blocked(writer)),
        )
        .await
        .unwrap();
        group
    }

    async fn close(self) {
        self.state.auth_key_lookup.tasks.close();
        self.state.auth_key_lookup.tasks.wait().await;
        drop(self.app);
        drop(self.state);
        drop(self.store);
        self.fixture.close_async().await.unwrap();
    }
}

// Keep the new roster invisible until PATCH blocks on its metadata UPDATE.
async fn release_when_blocked(writer: DbSession<'_>) {
    let waiting = "SELECT EXISTS(SELECT FROM pg_locks WHERE NOT granted
                   AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))";
    loop {
        let row = writer.query_one(waiting, &[]).await.unwrap();
        if row.get::<_, bool>(0) {
            break;
        }
    }
    writer.commit().await.unwrap();
}

fn ids(group: Group) -> Vec<String> {
    let mut members: Vec<_> = group
        .members
        .unwrap()
        .into_iter()
        .map(|member| member.value)
        .collect();
    members.sort();
    members
}

#[tokio::test]
async fn delta_keeps_concurrent_edits() {
    let db = Database::open().await;
    let group = db.concurrent(DELTA).await;
    assert_eq!(group.id.as_deref(), Some("ops"));
    assert_eq!(ids(group), ["new", "race"]);
    db.verify(r#"SELECT teams='{}' AND user_role='internal_user_viewer' FROM "LiteLLM_UserTable" WHERE user_id='old'"#).await;
    db.verify(r#"SELECT teams=ARRAY['ops'] AND user_role='proxy_admin' FROM "LiteLLM_UserTable" WHERE user_id='new'"#).await;
    db.verify(r#"SELECT teams=ARRAY['ops'] AND user_role='internal_user' FROM "LiteLLM_UserTable" WHERE user_id='race'"#).await;
    db.close().await;
}

#[tokio::test]
async fn replace_uses_final_target() {
    let db = Database::open().await;
    assert_eq!(ids(db.concurrent(ABSOLUTE).await), ["new", "same"]);
    db.verify(r#"SELECT bool_and(teams='{}' AND user_role='internal_user_viewer') FROM "LiteLLM_UserTable" WHERE user_id IN ('old','race')"#).await;
    db.verify(r#"SELECT bool_and(teams=ARRAY['ops'] AND user_role='proxy_admin') FROM "LiteLLM_UserTable" WHERE user_id IN ('same','new')"#).await;
    db.close().await;
}

#[tokio::test]
async fn ordered_values_and_filters() {
    let db = Database::open().await;
    let group = db.success(r#"
      {"op":"add","path":"Members[value eq 'new']"},
      {"op":"remove","path":"members[value eq 'same']","value":[]},
      {"op":"remove","path":"members[value eq 'old']","value":"new"},
      {"op":"remove","path":"members","value":"nobody"},
      {"op":"add","path":"Members.extra","value":[{"type":"Group","value":"nested"},"ivy@example.org"]}"#).await;
    assert_eq!(ids(group), ["ivy@example.org", "old", "same"]);
    db.verify(r#"SELECT teams=ARRAY['ops'] AND metadata->>'created_via'='scim_group_patch' FROM "LiteLLM_UserTable" WHERE user_id='ivy@example.org'"#).await;
    db.verify(r#"SELECT NOT EXISTS(SELECT FROM "LiteLLM_UserTable" WHERE user_id IN ('nested','nobody'))"#).await;
    let cleared = db
        .success(r#"{"op":"replace","path":"members","value":null}"#)
        .await;
    assert!(ids(cleared).is_empty());
    db.close().await;
}

#[tokio::test]
async fn rename_and_metadata() {
    let db = Database::open().await;
    let group = db
        .success(
            r#"
      {"op":"replace","value":{"displayName":"ignored","members":[]}},
      {"op":"remove","path":"DISPLAYNAME"},
      {"op":"Add","path":"DisplayName","value":"Staff"},
      {"op":"replace","path":"ExternalID","value":42},
      {"op":"remove","path":"DROP"},
      {"op":"add","path":"Mixed.Case","value":["a\u0000b",false]},
      {"op":"add","path":"Nil"}"#,
        )
        .await;
    assert_eq!(group.display_name, "Staff");
    assert_eq!(group.external_id, None);
    assert_eq!(ids(group), ["old", "same"]);
    db.verify(r#"SELECT metadata='{"keep":1,"scim_managed":true,"":{"displayName":"ignored","members":[]},"externalId":"42","mixed.case":["ab",false],"nil":null}'::jsonb AND members=ARRAY['legacy'] FROM "LiteLLM_TeamTable""#).await;
    db.verify(r#"SELECT bool_and(user_role='internal_user_viewer') FROM "LiteLLM_UserTable" WHERE 'ops'=ANY(teams)"#).await;
    db.success(r#"{"op":"remove","path":"externalid"},{"op":"remove"}"#)
        .await;
    db.verify(r#"SELECT NOT (metadata ? 'externalId' OR metadata ? '') AND team_alias='Staff' FROM "LiteLLM_TeamTable""#).await;
    db.close().await;
}

#[tokio::test]
async fn same_alias_skips_retained() {
    let db = Database::open().await;
    let group = db.success(r#"{"op":"replace","path":"displayName","value":"Admins"},{"op":"add","path":"members","value":"new"}"#).await;
    assert_eq!(ids(group), ["new", "old", "same"]);
    db.verify(r#"SELECT user_role='internal_user' FROM "LiteLLM_UserTable" WHERE user_id='same'"#)
        .await;
    db.verify(r#"SELECT user_role='proxy_admin' FROM "LiteLLM_UserTable" WHERE user_id='new'"#)
        .await;
    db.close().await;
}

#[tokio::test]
async fn ambiguity_stops_team_writes() {
    let db = Database::open().await;
    db.execute(r#"UPDATE "LiteLLM_UserTable" SET sso_user_id='old' WHERE user_id='same'"#)
        .await;
    db.failure(r#"{"op":"replace","path":"displayName","value":"No"},{"op":"add","path":"members","value":"new"},{"op":"remove","path":"members","value":"old"}"#,StatusCode::BAD_REQUEST).await;
    db.failure(
        r#"{"op":"add","path":"members","value":"old"}"#,
        StatusCode::BAD_REQUEST,
    )
    .await;
    db.verify(r#"SELECT team_alias='Admins' AND metadata->>'scim_managed'='false' AND jsonb_array_length(members_with_roles)=2 FROM "LiteLLM_TeamTable""#).await;
    db.close().await;
}

#[tokio::test]
async fn metadata_survives_write_fault() {
    let db = Database::open().await;
    db.execute(r#"ALTER TABLE "LiteLLM_TeamTable" ADD CHECK (NOT (members_with_roles @> '[{"user_id":"new"}]'))"#).await;
    let message = db.failure(r#"{"op":"replace","path":"displayname","value":"Staff"},{"op":"add","path":"externalId","value":"directory"},{"op":"add","path":"members","value":"new"}"#,StatusCode::INTERNAL_SERVER_ERROR).await;
    assert!(message.contains("add new to ops"));
    db.verify(r#"SELECT team_alias='Staff' AND metadata @> '{"externalId":"directory","scim_managed":true}' AND jsonb_array_length(members_with_roles)=2 FROM "LiteLLM_TeamTable""#).await;
    db.verify(r#"SELECT user_role='proxy_admin' FROM "LiteLLM_UserTable" WHERE user_id='old'"#)
        .await;
    db.close().await;
}

#[tokio::test]
async fn deleted_team_uses_update_row() {
    let db = Database::open().await;
    db.execute(r#"CREATE FUNCTION vanish() RETURNS trigger LANGUAGE plpgsql AS $$
    BEGIN DELETE FROM "LiteLLM_TeamTable" WHERE team_id=NEW.team_id; RETURN NULL; END $$;
    CREATE TRIGGER vanish AFTER UPDATE ON "LiteLLM_TeamTable" FOR EACH ROW EXECUTE FUNCTION vanish()"#).await;
    let group = db
        .success(r#"{"op":"replace","path":"displayName","value":"Staff"}"#)
        .await;
    assert_eq!(group.display_name, "Staff");
    assert_eq!(ids(group), ["old", "same"]);
    db.verify(r#"SELECT bool_and(user_role='internal_user_viewer') FROM "LiteLLM_UserTable" WHERE 'ops'=ANY(teams)"#).await;
    db.failure("", StatusCode::NOT_FOUND).await;
    db.close().await;
}

#[tokio::test]
async fn missing_both_rows_is_not_found() {
    let db = Database::open().await;
    db.execute(r#"CREATE FUNCTION disappear() RETURNS trigger LANGUAGE plpgsql AS $$
    BEGIN DELETE FROM "LiteLLM_TeamTable" WHERE team_id=OLD.team_id; RETURN NULL; END $$;
    CREATE TRIGGER disappear BEFORE UPDATE ON "LiteLLM_TeamTable" FOR EACH ROW EXECUTE FUNCTION disappear()"#).await;
    db.failure("", StatusCode::NOT_FOUND).await;
    db.verify(r#"SELECT NOT EXISTS(SELECT FROM "LiteLLM_TeamTable")"#)
        .await;
    db.close().await;
}

#[tokio::test]
async fn validates_before_lookup() {
    let state = state_for(&empty_config());
    let app = authenticated(&state);
    send(&routes(&state), "{}", StatusCode::UNAUTHORIZED).await;
    let missing = send(&app, "", StatusCode::UNPROCESSABLE_ENTITY).await;
    assert!(str::from_utf8(&missing).unwrap().contains("Field required"));
    let null = send(&app, " null ", StatusCode::UNPROCESSABLE_ENTITY).await;
    assert_eq!(null, missing);
    let invalid = send(
        &app,
        r#"{"Operations":[{"op":"add"},{"op":"move"}]}"#,
        StatusCode::UNPROCESSABLE_ENTITY,
    )
    .await;
    let detail: Payload = serde_json::from_slice(&invalid).unwrap();
    assert_eq!(detail,serde_json::from_str::<Payload>(r#"{"detail":[{"type":"value_error","loc":["body","Operations",1,"op"],"msg":"Value error, op must be add, remove, or replace"}]}"#).unwrap());
    let error = send(
        &app,
        r#"{"Operations":[]}"#,
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    assert!(
        str::from_utf8(&error)
            .unwrap()
            .contains("No database connected")
    );
}

#[rstest]
#[case::missing("{}", "missing")]
#[case::not_a_list(r#"{"Operations":{}}"#, "list_type")]
#[case::not_an_object(r#"{"Operations":[null]}"#, "model_attributes_type")]
#[case::wrong_type(r#"{"Operations":[{"op":3}]}"#, "string_type")]
#[case::syntax("{?", "json_invalid")]
#[case::trailing(r#"{"Operations":[]}?"#, "json_invalid")]
#[tokio::test]
async fn invalid_envelopes(#[case] input: &str, #[case] kind: &str) {
    let app = authenticated(&state_for(&empty_config()));
    let response = send(&app, input, StatusCode::UNPROCESSABLE_ENTITY).await;
    assert!(str::from_utf8(&response).unwrap().contains(kind));
}

#[tokio::test]
async fn syntax_location_spans_lines() {
    let app = authenticated(&state_for(&empty_config()));
    let bytes = send(&app, "{\n  ?", StatusCode::UNPROCESSABLE_ENTITY).await;
    let expected: Payload = serde_json::from_str(
        r#"{"detail":[{"type":"json_invalid","loc":["body",4],"msg":"JSON decode error"}]}"#,
    )
    .unwrap();
    assert_eq!(serde_json::from_slice::<Payload>(&bytes).unwrap(), expected);
}

#[tokio::test]
async fn required_name_cannot_be_lost() {
    let db = Database::open().await;
    db.failure(
        r#"{"op":"add","path":"displayName","value":"Other"},{"op":"remove","path":"displayName"}"#,
        StatusCode::BAD_REQUEST,
    )
    .await;
    db.verify(r#"SELECT team_alias='Admins' AND metadata->>'scim_managed'='false' FROM "LiteLLM_TeamTable""#).await;
    db.close().await;
}

#[tokio::test]
async fn refresh_after_metadata() {
    let db = Database::open().await;
    db.execute(r#"CREATE FUNCTION change_roster() RETURNS trigger LANGUAGE plpgsql AS $$
    BEGIN
      UPDATE "LiteLLM_TeamTable" SET members_with_roles='[{"role":"user","user_id":"new"}]';
      UPDATE "LiteLLM_UserTable" SET teams=ARRAY['ops'] WHERE user_id='new';
      RETURN NULL;
    END $$;
    CREATE TRIGGER change_roster AFTER UPDATE OF metadata ON "LiteLLM_TeamTable"
    FOR EACH ROW WHEN (OLD.metadata IS DISTINCT FROM NEW.metadata) EXECUTE FUNCTION change_roster()"#).await;
    let group = db
        .success(r#"{"op":"replace","path":"members","value":[]}"#)
        .await;
    assert!(ids(group).is_empty());
    db.verify(r#"SELECT teams='{}' FROM "LiteLLM_UserTable" WHERE user_id='new'"#)
        .await;
    db.close().await;
}

#[derive(Default)]
struct Log(Mutex<Vec<u8>>);

impl Write for &Log {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .map_err(|_poisoned| io::Error::other("log capture lock poisoned"))?
            .write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn metadata_stays_out_of_logs() {
    let capture = Arc::new(Log::default());
    let subscriber = tracing_subscriber::fmt()
        .with_writer(Arc::clone(&capture))
        .with_max_level(Level::DEBUG)
        .finish();
    let app = routes(&state_for(&empty_config())).layer(Extension(master_caller()));
    let guard = set_default(subscriber);
    send(
        &app,
        r#"{"Operations":[{"op":"add","path":"private","value":"sentinel-value"}]}"#,
        StatusCode::INTERNAL_SERVER_ERROR,
    )
    .await;
    drop(guard);
    let logged = capture.0.lock().unwrap();
    let text = str::from_utf8(&logged).unwrap();
    assert!(text.contains("SCIM group PATCH"));
    assert!(!text.contains("sentinel-value"));
}

#[tokio::test]
async fn empty_patch_marks_team() {
    let db = Database::open().await;
    let group = db.success("").await;
    assert_eq!(ids(group), ["old", "same"]);
    db.verify(r#"SELECT metadata='{"keep":1,"drop":true,"scim_managed":true}' AND members=ARRAY['legacy'] FROM "LiteLLM_TeamTable""#).await;
    db.verify(r#"SELECT user_role='internal_user' FROM "LiteLLM_UserTable" WHERE user_id='same'"#)
        .await;
    db.close().await;
}

#[tokio::test]
async fn remove_sees_previous_add() {
    let db = Database::open().await;
    db.execute(r#"UPDATE "LiteLLM_UserTable" SET sso_user_id='old' WHERE user_id='new'"#)
        .await;
    db.failure(r#"{"op":"add","path":"members[value eq 'new']"},{"op":"remove","path":"members","value":["old"]}"#,StatusCode::BAD_REQUEST).await;
    let after = db
        .success(r#"{"op":"remove","path":"members","value":"old"}"#)
        .await;
    assert_eq!(ids(after), ["same"]);
    db.close().await;
}
