#![cfg(test)]

use super::{GROUPS, creation_identity, defaults::team_request, routes};
use crate::server::{chat_setup::chat_executor, shared_state::tests::shared_for};
use crate::state::{ServerState, auth_key_lookup::Slot};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use betterlite_auth::auth_key_lookup::key_identity;
use betterlite_auth::sso_types::records::DefaultTeamSsoParams;
use betterlite_config::loader::{ConfigError, ConfigLoader};
use betterlite_config::scim_role_settings::{ScimUserRole, Settings, load_scim_role_settings};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_rows::member::MemberRole;
use betterlite_postgres_fixture::{connection::PostgresFixture, pinned_schema};
use betterlite_server_base::key_fields::decode::to_object;
use betterlite_server_management::microsoft_group_sync::defaults::TeamDefaults;
use betterlite_server_management::scim_records::group::Group;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rand::{SeedableRng as _, rngs::StdRng};
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;
use std::str;
use std::sync::Arc;
use tokio_postgres::NoTls;
use tower::ServiceExt as _;
use uuid::Uuid;
#[test]
fn scim_settings_are_registered() {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let defaults = loader.load("{}").unwrap().sections.scim_role_settings.roles;
    assert!(defaults.scim_upsert_user);
    assert_eq!(defaults, Settings::default());
    let config = loader
        .load("litellm_settings: {scim_upsert_user: false, scim_admin_group: Owners}")
        .unwrap();
    let settings = config.sections.scim_role_settings.roles;
    assert!(!settings.scim_upsert_user);
    assert_eq!(settings.scim_admin_group.as_deref(), Some("Owners"));
    let error = loader
        .load("litellm_settings: {scim_upsert_user: false, scim_other: 1}")
        .unwrap_err();
    assert!(
        matches!(error,ConfigError::Unsupported {paths} if paths == ["litellm_settings.scim_other"])
    );
}

#[test]
fn standalone_role_settings() {
    let settings = load_scim_role_settings(
        "litellm_settings: {scim_upsert_user: false}
general_settings: {default_internal_user_params: {user_role: internal_user}}",
        &BTreeMap::<String, String>::new(),
    )
    .unwrap();
    assert!(!settings.scim_upsert_user);
    assert_eq!(settings.default_user_role, Some(ScimUserRole::InternalUser));
}

#[test]
fn defaults_resolve_at_load() {
    let loader = ConfigLoader {
        lookup: BTreeMap::from([
            ("ROLE".to_owned(), "internal_user".to_owned()),
            ("DEPT".to_owned(), "ops".to_owned()),
        ]),
    };
    let config = loader
        .load(
            "litellm_settings:
  default_internal_user_params: {user_role: os.environ/ROLE}
  default_team_params: {metadata: {dept: os.environ/DEPT}}",
        )
        .unwrap();
    let settings = config.sections.scim_role_settings;
    assert_eq!(
        settings.roles.default_user_role,
        Some(ScimUserRole::InternalUser)
    );
    let JsonData::Object(metadata) = &settings.default_team_params["metadata"] else {
        panic!()
    };
    assert_eq!(metadata["dept"], JsonData::String("ops".to_owned()));
    let role = loader
        .load("litellm_settings: {default_internal_user_params: {user_role: bogus}}")
        .unwrap_err();
    assert!(
        matches!(role,ConfigError::InvalidScalar{path,..} if path=="litellm_settings.default_internal_user_params.user_role")
    );
    let missing = loader
        .load("litellm_settings: {default_team_params: {metadata: {dept: os.environ/ABSENT}}}")
        .unwrap_err();
    assert!(matches!(missing,ConfigError::MissingEnvironment{variable,..} if variable=="ABSENT"));
}

#[test]
fn gateway_role_validation() {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let config = loader
        .load("litellm_settings: {default_internal_user_params: {user_role: null}}")
        .unwrap();
    assert_eq!(
        config.sections.scim_role_settings.roles.default_user_role,
        None
    );
    let error = loader
        .load("litellm_settings: {default_internal_user_params: {user_role: true}}")
        .unwrap_err();
    assert!(matches!(
        error,
        ConfigError::InvalidScalar { path, value: true }
            if path == "litellm_settings.default_internal_user_params.user_role"
    ));
}

#[test]
fn typed_and_mapping_nulls() {
    let params = DefaultTeamSsoParams::default();
    let request = team_request(TeamDefaults::Typed(&params), "id", "alias", &[]).unwrap();
    let JsonData::Object(raw) = request.raw else {
        panic!()
    };
    assert!(!raw.contains_key("max_budget"));
    assert_eq!(raw["models"], JsonData::Array(Vec::new()));
    let defaults = BTreeMap::from([
        ("max_budget".to_owned(), JsonData::Null),
        ("metadata".to_owned(), JsonData::Bool(false)),
    ]);
    let mapped = team_request(
        TeamDefaults::Dictionary(&defaults),
        "id",
        "alias",
        &["A".to_owned()],
    )
    .unwrap();
    let JsonData::Object(values) = mapped.raw else {
        panic!()
    };
    assert_eq!(values["max_budget"], JsonData::Null);
    assert_eq!(
        mapped.team.metadata.unwrap()["scim_managed"],
        JsonData::Bool(true)
    );
    assert_eq!(mapped.team.members_with_roles[0].role, MemberRole::User);
    assert_eq!(defaults["metadata"], JsonData::Bool(false));
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}
struct Groups {
    server: Arc<ServerState>,
    fixture: PostgresFixture,
    store: Arc<PostgresStore>,
    app: Router,
}
const DEFAULTS: &str = "
  scim_admin_group: Owners
  default_team_params:
    models: [chat]
    team_alias: ignored
    team_id: ignored
    members_with_roles: [{user_id: ignored, role: admin}]
    metadata: {dept: ops, scim_managed: false}";
const CREATE: &str = r#"{"schemas":[],"id":"staff","externalId":"other","displayName":"Owners","members":[{"value":"ivy@example.com"},{"type":"Group","value":"nested"}]}"#;
const STAFF: &str = "/scim/v2/Groups/staff";
const SEED: &str = r#"
INSERT INTO "LiteLLM_UserTable" (user_id,user_role,teams) VALUES
 ('old','proxy_admin',ARRAY['other','staff']),
 ('same','proxy_admin',ARRAY['staff']),('new','internal_user_viewer','{}');
INSERT INTO "LiteLLM_TeamTable" (team_id,team_alias,members_with_roles,metadata) VALUES
 ('staff','Owners','[{"role":"user","user_id":"old"},{"role":"user","user_id":"same"}]','{"keep":1,"scim_managed":false}');
"#;
impl Groups {
    async fn open(settings: &str, seed: &str) -> Self {
        let url = Environment::parse_from(["groups"])
            .url
            .map(SecretString::from);
        let mut statements = pinned_schema::statements().await.unwrap();
        if !seed.is_empty() {
            statements.push(seed.to_owned());
        }
        let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .unwrap();
        let (state, store) = Self::state(&fixture, settings);
        Slot::install(&state).await.unwrap();
        Self {
            app: routes(&state),
            server: state,
            fixture,
            store,
        }
    }
    fn state(fixture: &PostgresFixture, settings: &str) -> (Arc<ServerState>, Arc<PostgresStore>) {
        let db_url = fixture.options.url.expose_secret();
        let env = BTreeMap::<String, String>::new();
        let source = format!(
            "general_settings:\n  master_key: test-scim-master\n  database_url: {db_url}\nlitellm_settings:\n  drop_params: false{settings}\n"
        );
        let config = ConfigLoader {
            lookup: env.clone(),
        }
        .load(&source)
        .unwrap();
        let executor = chat_executor(&config, &env, StdRng::seed_from_u64(4)).unwrap();
        let pool = Pool::builder(Manager::new(fixture.options.config.clone(), NoTls))
            .build()
            .unwrap();
        let store = Arc::new(PostgresStore { pool: Some(pool) });
        let shared_state = shared_for(
            &config,
            Arc::clone(&executor.bundled_catalog),
            executor.client.clone(),
            env,
            Some(RoutedStores::writer_only(Arc::clone(&store))),
        )
        .unwrap();
        let state = Arc::new(ServerState::new(
            &config,
            Arc::new(executor),
            Arc::new(shared_state),
        ));
        (state, store)
    }

    async fn send(&self, request: Request<Body>, status: StatusCode) -> Response {
        let response = self.app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), status);
        response
    }

    async fn create(&self, body: &'static str, status: StatusCode) -> Response {
        let request = Request::post(GROUPS)
            .header(header::CONTENT_TYPE, "application/scim+json")
            .body(Body::from(body))
            .unwrap();
        self.send(request, status).await
    }

    async fn replace(&self, body: &'static str, status: StatusCode) -> Response {
        let request = Request::put(STAFF)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .unwrap();
        self.send(request, status).await
    }

    async fn delete(&self, status: StatusCode) -> Response {
        let request = Request::delete(STAFF).body(Body::empty()).unwrap();
        self.send(request, status).await
    }

    async fn verify(&self, sql: &str) {
        let row = self
            .store
            .session()
            .await
            .unwrap()
            .query_one(sql, &[])
            .await
            .unwrap();
        assert!(row.get::<_, bool>(0), "{sql}");
    }

    async fn close(self) {
        self.server.auth_key_lookup.tasks.close();
        self.server.auth_key_lookup.tasks.wait().await;
        drop(self.app);
        drop(self.server);
        drop(self.store);
        self.fixture.close_async().await.unwrap();
    }
}

async fn group(response: Response) -> Group {
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "application/scim+json"
    );
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn defaults_and_admission() {
    let db = Groups::open(DEFAULTS, "").await;
    let created = group(db.create(CREATE, StatusCode::CREATED).await).await;
    assert_eq!(created.id.as_deref(), Some("staff"));
    assert_eq!(created.display_name, "Owners");
    let members = created.members.unwrap();
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].value, "ivy@example.com");
    db.verify(r#"SELECT models=ARRAY['chat'] AND jsonb_typeof(metadata)='string' AND (metadata #>> '{}')::jsonb @> '{"dept":"ops","scim_managed":true}'
    AND members_with_roles @> '[{"role":"user","user_id":"ivy@example.com"}]' FROM "LiteLLM_TeamTable" WHERE team_id='staff'"#).await;
    db.verify(r#"SELECT user_role='proxy_admin' AND teams=ARRAY['staff'] AND metadata->>'created_via'='scim_group_membership' FROM "LiteLLM_UserTable" WHERE user_id='ivy@example.com'"#).await;
    db.verify(r#"SELECT NOT EXISTS(SELECT FROM "LiteLLM_UserTable" WHERE user_id IN ('nested','ignored'))"#).await;
    let conflict = db
        .create(
            r#"{"schemas":[],"id":"staff","displayName":"X","members":[{"value":"extra"}]}"#,
            StatusCode::CONFLICT,
        )
        .await;
    let body = to_bytes(conflict.into_body(), 4096).await.unwrap();
    let text = str::from_utf8(&body).unwrap();
    assert!(text.contains(r#""type":"internal_server_error""#));
    assert!(text.contains(r#""code":"409""#));
    assert!(text.contains("Group already exists with ID: staff"));
    assert!(text.contains(r#""param":null"#));
    db.verify(r#"SELECT NOT EXISTS(SELECT FROM "LiteLLM_UserTable" WHERE user_id='extra')"#)
        .await;
    db.close().await;
}

#[tokio::test]
async fn id_fallbacks() {
    let db = Groups::open("", "").await;
    let external = db
        .create(
            r#"{"schemas":[],"displayName":"External","externalId":"ext"}"#,
            StatusCode::CREATED,
        )
        .await;
    assert_eq!(group(external).await.id.as_deref(), Some("ext"));
    let generated = db
        .create(
            r#"{"schemas":[],"displayName":"Generated"}"#,
            StatusCode::CREATED,
        )
        .await;
    let id = group(generated).await.id.unwrap();
    assert_eq!(Uuid::parse_str(&id).unwrap().get_version_num(), 4);
    db.close().await;
}

#[tokio::test]
async fn placeholder_audit() {
    let db = Groups::open("\n  store_audit_logs: true", "").await;
    db.create(CREATE, StatusCode::CREATED).await;
    let tasks = &db.server.auth_key_lookup.tasks;
    tasks.close();
    tasks.wait().await;
    db.verify(
        r#"SELECT count(*)=1 FROM "LiteLLM_AuditLog"
        WHERE object_id='ivy@example.com' AND action='created'"#,
    )
    .await;
    db.close().await;
}

#[tokio::test]
async fn placeholder_outlives_failure() {
    let db = Groups::open(
        DEFAULTS,
        r#"ALTER TABLE "LiteLLM_TeamTable" ADD CHECK (team_id <> 'staff')"#,
    )
    .await;
    db.create(CREATE, StatusCode::INTERNAL_SERVER_ERROR).await;
    db.verify(r#"SELECT user_role='internal_user_viewer' AND cardinality(teams)=0 FROM "LiteLLM_UserTable" WHERE user_id='ivy@example.com'"#).await;
    db.verify(r#"SELECT NOT EXISTS(SELECT FROM "LiteLLM_TeamTable" WHERE team_id='staff')"#)
        .await;
    db.close().await;
}

const CHANGE: &str = r#"{"schemas":["schema"],"id":"payload","externalId":"directory","displayName":"Staff","members":[{"value":"same"},{"value":"new"}]}"#;
const TEAM_KEY: &str = "sk-existing-team-key";

#[tokio::test]
async fn rename_and_stale_roster() {
    let db = Groups::open(
        &format!("{DEFAULTS}\n  default_internal_user_params: {{user_role: internal_user}}"),
        SEED,
    )
    .await;
    let result = group(db.replace(CHANGE, StatusCode::OK).await).await;
    assert_eq!(result.display_name, "Staff");
    assert_eq!(result.id.as_deref(), Some("staff"));
    let ids: Vec<_> = result
        .members
        .unwrap()
        .into_iter()
        .map(|member| member.value)
        .collect();
    assert_eq!(ids, ["old", "same"]);
    db.verify(r#"SELECT jsonb_typeof(metadata)='object' AND metadata @> '{"keep":1,"scim_managed":true,"scim_data":{"id":"payload","schemas":["schema"],"displayName":"Staff","externalId":"directory","meta":null,"members":[{"value":"same","type":null,"display":null},{"value":"new","type":null,"display":null}]}}'
    AND jsonb_typeof(members_with_roles)='string' AND (members_with_roles #>> '{}')::jsonb @> '[{"user_id":"new"},{"user_id":"same"}]' AND jsonb_array_length((members_with_roles #>> '{}')::jsonb)=2 FROM "LiteLLM_TeamTable" WHERE team_id='staff'"#).await;
    db.verify(r#"SELECT count(*)=3 AND bool_and(user_role='internal_user') FROM "LiteLLM_UserTable" WHERE user_id IN ('old','same','new')"#).await;
    db.verify(r#"SELECT teams=ARRAY['staff'] FROM "LiteLLM_UserTable" WHERE user_id='new'"#)
        .await;
    db.close().await;
}

#[tokio::test]
async fn existing_team_key_reads_after_replacement() {
    let seed = format!(
        "{SEED}
INSERT INTO \"LiteLLM_VerificationToken\" (token,user_id,team_id,blocked,models)
VALUES ('{}','old','staff',false,ARRAY[]::TEXT[]);",
        hash_token(TEAM_KEY)
    );
    let db = Groups::open(DEFAULTS, &seed).await;
    group(
        db.replace(
            r#"{"schemas":[],"displayName":"Staff","members":[{"value":"old"},{"value":"same"}]}"#,
            StatusCode::OK,
        )
        .await,
    )
    .await;
    let authenticator = Slot::install(&db.server).await.unwrap();
    let outcome = authenticator.authenticate(TEAM_KEY).await.unwrap();
    let identity = key_identity(&outcome.auth);
    assert_eq!(identity.team_id.as_deref(), Some("staff"));
    let fields = to_object(&outcome.auth).unwrap();
    let JsonData::Object(metadata) = &fields["team_metadata"] else {
        panic!()
    };
    assert_eq!(metadata.get("scim_managed"), Some(&JsonData::Bool(true)));
    assert!(metadata.contains_key("scim_data"));
    db.close().await;
}

#[tokio::test]
async fn unchanged_alias_delta() {
    let db = Groups::open(DEFAULTS, SEED).await;
    db.store
        .session()
        .await
        .unwrap()
        .batch_execute(
            r#"UPDATE "LiteLLM_UserTable" SET user_role='internal_user' WHERE user_id='same'"#,
        )
        .await
        .unwrap();
    db.replace(
        r#"{"schemas":[],"displayName":"Owners","members":[{"value":"same"},{"value":"new"}]}"#,
        StatusCode::OK,
    )
    .await;
    db.verify(r#"SELECT user_role='internal_user' FROM "LiteLLM_UserTable" WHERE user_id='same'"#)
        .await;
    db.verify(r#"SELECT user_role='proxy_admin' FROM "LiteLLM_UserTable" WHERE user_id='new'"#)
        .await;
    db.verify(
        r#"SELECT user_role='internal_user_viewer' FROM "LiteLLM_UserTable" WHERE user_id='old'"#,
    )
    .await;
    db.close().await;
}

#[tokio::test]
async fn admission_before_alias() {
    let db = Groups::open(DEFAULTS, SEED).await;
    db.replace(
        r#"{"schemas":[],"displayName":"Bad","members":[{"value":""}]}"#,
        StatusCode::BAD_REQUEST,
    )
    .await;
    db.verify(r#"SELECT team_alias='Owners' AND NOT metadata ? 'scim_data' FROM "LiteLLM_TeamTable" WHERE team_id='staff'"#).await;
    db.close().await;
}

#[tokio::test]
async fn alias_outlives_roster_failure() {
    let db = Groups::open(DEFAULTS, SEED).await;
    db.store.session().await.unwrap().batch_execute(r#"ALTER TABLE "LiteLLM_TeamTable" ADD CHECK (NOT (members_with_roles @> '[{"user_id":"new"}]'))"#).await.unwrap();
    db.replace(CHANGE, StatusCode::INTERNAL_SERVER_ERROR).await;
    db.verify(r#"SELECT team_alias='Staff' AND jsonb_typeof(metadata)='object' AND metadata @> '{"scim_managed":true,"scim_data":{"id":"payload"}}' FROM "LiteLLM_TeamTable" WHERE team_id='staff'"#).await;
    db.verify(r#"SELECT user_role='proxy_admin' FROM "LiteLLM_UserTable" WHERE user_id='same'"#)
        .await;
    db.close().await;
}

#[tokio::test]
async fn deletion_order() {
    let db = Groups::open(DEFAULTS, SEED).await;
    db.store.session().await.unwrap().batch_execute(r#"UPDATE "LiteLLM_UserTable" SET teams=array_append(teams,'staff') WHERE user_id='old'; CREATE TABLE hold_group(id TEXT REFERENCES "LiteLLM_TeamTable"(team_id)); INSERT INTO hold_group VALUES ('staff')"#).await.unwrap();
    db.delete(StatusCode::INTERNAL_SERVER_ERROR).await;
    db.verify(r#"SELECT user_role='internal_user_viewer' AND teams=ARRAY['other'] FROM "LiteLLM_UserTable" WHERE user_id='old'"#).await;
    db.verify(r#"SELECT user_role='internal_user_viewer' AND cardinality(teams)=0 FROM "LiteLLM_UserTable" WHERE user_id='same'"#).await;
    db.store
        .session()
        .await
        .unwrap()
        .batch_execute("DELETE FROM hold_group")
        .await
        .unwrap();
    let response = db.delete(StatusCode::NO_CONTENT).await;
    assert!(!response.headers().contains_key(header::CONTENT_TYPE));
    assert!(
        to_bytes(response.into_body(), 1024)
            .await
            .unwrap()
            .is_empty()
    );
    db.delete(StatusCode::NOT_FOUND).await;
    db.replace(CHANGE, StatusCode::NOT_FOUND).await;
    db.close().await;
}

#[test]
fn team_creation_identity() {
    let (caller, _principal) = creation_identity().unwrap();
    let fields = to_object(&caller).unwrap();
    assert_eq!(
        fields["user_role"],
        JsonData::String("proxy_admin".to_owned())
    );
    assert_eq!(
        fields["request_route"],
        JsonData::String("/scim/v2/Groups".to_owned())
    );
}

#[tokio::test]
async fn strict_mode() {
    let db = Groups::open("\n  scim_upsert_user: false", "").await;
    db.create(CREATE, StatusCode::BAD_REQUEST).await;
    db.verify(
        r#"SELECT NOT EXISTS(SELECT FROM "LiteLLM_UserTable" WHERE user_id='ivy@example.com')"#,
    )
    .await;
    db.verify(r#"SELECT NOT EXISTS(SELECT FROM "LiteLLM_TeamTable" WHERE team_id='staff')"#)
        .await;
    db.close().await;
}
