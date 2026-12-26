#![cfg(test)]

use super::projection::{Changes, PatchError, apply_patch};
use super::validation::decode;
use super::{MemberPath, decode_scim_member_path, parse_member_entries, routes};
use crate::routes::tests::{empty_config, state_for};
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;
use crate::state::auth_key_lookup::Slot;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::{Extension, Router};
use betterlite_auth::auth_user_lookup::cache::UserCache as _;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::identity_rows::Payload;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::{connection::PostgresFixture, pinned_schema};
use betterlite_server_management::scim_projections::lookups::ScimLookups;
use betterlite_server_management::scim_records::patch::Patch;
use clap::Parser;
use deadpool_postgres::{Manager, Pool};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::{fs, path::PathBuf};
use tokio_postgres::NoTls;
use tower::ServiceExt as _;

#[rstest]
#[case::unquoted("groups[value eq id]")]
#[case::mismatch("groups[value eq 'id\"]")]
#[case::empty("groups[value eq '']")]
#[case::escaped_end(r"groups[value eq 'id\']")]
#[case::trailing("groups[value eq 'id'].value")]
#[case::leading("extra groups[value eq 'id']")]
#[case::attribute("members[value eq 'id']")]
#[case::field("groups[display eq 'id']")]
#[case::space("groups[value eq'id']")]
#[case::newline("groups[value eq 'a\\\nb']")]
#[case::missing("groups")]
fn rejects_malformed_filters(#[case] path: &str) {
    assert!(decode_scim_member_path(path.as_bytes(), MemberPath::Groups).is_empty());
}

#[test]
fn filters_keep_case_and_unescape() {
    let path = br#" gROups [ VaLue  EQ "My\"Id\\a\!" ] "#;
    assert_eq!(
        decode_scim_member_path(path, MemberPath::Groups),
        ["My\"Id\\a!"]
    );
    let member = "\u{1c}MEMBER\u{17f}[VALUE\teq\n'\u{fc}\\'ser']";
    assert_eq!(
        decode_scim_member_path(member.as_bytes(), MemberPath::Members),
        ["\u{fc}'ser"]
    );
    assert!(decode_scim_member_path(path, MemberPath::Members).is_empty());
    assert!(decode_scim_member_path(b"groups[value ne 'id']", MemberPath::Groups).is_empty());
    assert!(decode_scim_member_path(b"\xff", MemberPath::Groups).is_empty());
}

#[rstest]
fn replays_the_scim_member_path_corpus(#[files("fuzz/corpus/scim_member_path/*")] path: PathBuf) {
    let bytes = fs::read(path).unwrap();
    drop(decode_scim_member_path(&bytes, MemberPath::Members));
    drop(decode_scim_member_path(&bytes, MemberPath::Groups));
}

#[test]
fn parses_members_and_preserves_group_types() {
    let entries = serde_json::from_str(
        r#"["a","",{"value":7,"display":false,"type":"Group"},
        {"value":true,"type":3,"display":null},{"value":["a",true,null]},null,false,2,[],
        {"value":0},{"value":""},{"value":false},{"value":[]},{"value":{}},{}]"#,
    )
    .unwrap();
    let members = parse_member_entries(&entries).unwrap();
    let ids: Vec<_> = members.iter().map(|member| member.value.as_str()).collect();
    assert_eq!(ids, ["a", "", "7", "True", "['a', True, None]"]);
    assert_eq!(members[2].display.as_deref(), Some("False"));
    assert_eq!(members[2].kind.0.as_deref(), Some("Group"));
    assert_eq!(members[3].kind.0, None);
    assert_eq!(members[3].display, None);
    let single = serde_json::from_str(r#"{"value":"U","display":"Name"}"#).unwrap();
    assert_eq!(
        parse_member_entries(&single).unwrap()[0].display.as_deref(),
        Some("Name")
    );
}

fn project(ops: &str) -> Result<Changes, PatchError> {
    let patch: Patch = serde_json::from_str(&format!(r#"{{"Operations":{ops}}}"#))?;
    let metadata = serde_json::from_str(
        r#"{"scim_metadata":{"familyName":"Old","other":1},"custom":4,"scim_roles":[{"value":"old"}]}"#,
    )?;
    apply_patch(metadata, &["team".to_owned()], &patch)
}

#[test]
fn pathless_fields_and_named_metadata() {
    let result = project(r#"[
        {"op":"Add","value":{"Groups":["bad"],"ignored":3,"name.givenName":"bad","roles.foo":"bad",
            "NAME":{"familyName":"new","formatted":"bad"},"Active":"true","displayName":2,"externalId":"id"}},
        {"op":"add","value":{"name":"ignored"}},
        {"op":"remove","path":"CUSTOM"},
        {"op":"replace","path":"Foo.Bar","value":{"nested":false}},
        {"op":"add","path":"NAME.givenName","value":true},
        {"op":"remove","path":"displayName"}
    ]"#).unwrap();
    assert_eq!(result.teams, ["team"]);
    assert_eq!(result.user_alias.unwrap().0, None);
    assert_eq!(result.sso_user_id.unwrap().0.as_deref(), Some("id"));
    let expected: Payload = serde_json::from_str(r#"{"scim_metadata":{"familyName":"new","givenName":"True","other":1},"scim_active":true,"foo.bar":{"nested":false},"scim_roles":[{"value":"old"}]}"#).unwrap();
    assert_eq!(result.metadata, expected);
}

#[test]
fn removes_names_and_columns() {
    let result = project(
        r#"[
        {"op":"replace","path":"displayName","value":"Alias"},
        {"op":"remove","path":"externalID"},
        {"op":"remove","value":{"name":{"givenName":null,"familyName":null},"roles":null}},
        {"op":"replace","path":"active","value":"true "},
        {"op":"add","value":2}
    ]"#,
    )
    .unwrap();
    assert_eq!(result.user_alias.unwrap().0.as_deref(), Some("Alias"));
    assert_eq!(result.sso_user_id.unwrap().0, None);
    assert_eq!(
        result.metadata,
        serde_json::from_str::<Payload>(
            r#"{"scim_metadata":{"other":1},"scim_active":false,"custom":4,"":2}"#
        )
        .unwrap()
    );
}

#[test]
fn active_and_directory_defaults() {
    let changes = project(
        r#"[
        {"op":"add","path":"active","value":2},
        {"op":"add","path":"roles","value":"after"},
        {"op":"add","path":"entitlements","value":"read"},
        {"op":"remove","path":"entitlements"},
        {"op":"replace","path":"scim_metadata","value":null}
    ]"#,
    )
    .unwrap();
    let expected: Payload = serde_json::from_str(r#"{"scim_metadata":{"familyName":"Old","other":1},"custom":4,"scim_roles":[{"value":"old"},{"value":"after"}],"scim_active":true}"#).unwrap();
    assert_eq!(changes.metadata, expected);
    assert!(changes.sso_user_id.is_none());
    assert!(changes.user_alias.is_none());
}

#[rstest]
#[case::null("null")]
#[case::list("[]")]
#[case::string("\"Ada\"")]
fn names_require_a_stored_object(#[case] stored: &str) {
    let metadata: Payload =
        serde_json::from_str(&format!(r#"{{"scim_metadata":{stored}}}"#)).unwrap();
    let patch: Patch = serde_json::from_str(
        r#"{"Operations":[{"op":"add","path":"name.givenName","value":"Ada"}]}"#,
    )
    .unwrap();
    assert_eq!(
        apply_patch(metadata, &[], &patch).unwrap_err().to_string(),
        "stored SCIM names must be an object"
    );
}

#[test]
fn groups_use_filters_only_without_values() {
    let result = project(
        r#"[
        {"op":"replace","path":"externalId","value":false},
        {"op":"add","path":"groups","value":["A","A",{"value":"B"}]},
        {"op":"remove","path":"groups[value eq 'A']","value":[]},
        {"op":"remove","path":"GrOups[value eq 'B']"},
        {"op":"remove","path":"groups[value eq 'team']","value":"missing"},
        {"op":"add","path":"groups","value":"c"}
    ]"#,
    )
    .unwrap();
    assert_eq!(result.teams, ["A", "c", "team"]);
    assert_eq!(result.sso_user_id.unwrap().0.as_deref(), Some("False"));
}

#[test]
fn last_group_replace_wins() {
    let result = project(
        r#"[
        {"op":"replace","path":"groups","value":["first"]},
        {"op":"replace","path":"Groups","value":"last"},
        {"op":"remove","path":"groups","value":"last"},
        {"op":"add","path":"groups","value":"later"}
    ]"#,
    )
    .unwrap();
    assert_eq!(result.teams, ["last"]);
    assert!(
        project(r#"[{"op":"replace","path":"groups"}]"#)
            .unwrap()
            .teams
            .is_empty()
    );
}

#[test]
fn whole_attributes_normalize_and_keep_duplicates() {
    let result = project(r#"[
        {"op":"add","path":"roles","value":["old",{"primary":"yes","value":null,"extra":2,"drop":null}]},
        {"op":"add","value":{"entitlements":"old"}},
        {"op":"replace","path":"ENTITLEMENTS","value":[]}
    ]"#).unwrap();
    assert_eq!(
        result.metadata.0["scim_roles"],
        serde_json::from_str::<JsonData>(
            r#"[{"value":"old"},{"value":"old"},{"primary":true,"extra":2}]"#
        )
        .unwrap()
    );
    assert_eq!(
        result.metadata.0["scim_entitlements"],
        JsonData::Array(Vec::new())
    );
}

#[rstest]
#[case::filtered(r#"[{"op":"remove","path":"roles[value eq 'x']"}]"#)]
#[case::subfield(r#"[{"op":"replace","path":"entitlements.value","value":"x"}]"#)]
#[case::no_add(r#"[{"op":"add","path":"roles"}]"#)]
#[case::no_replace(r#"[{"op":"replace","value":{"entitlements":null}}]"#)]
#[case::bad_scalar(r#"[{"op":"replace","path":"roles","value":false}]"#)]
#[case::bad_list(r#"[{"op":"add","value":{"roles":["ok",1]}}]"#)]
#[case::bad_entry(r#"[{"op":"add","path":"entitlements","value":{"value":true}}]"#)]
fn rejects_invalid_attributes(#[case] operations: &str) {
    project(operations).unwrap_err();
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

fn authenticated(state: &Arc<ServerState>) -> Router {
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    routes(state).layer(Extension(caller))
}

async fn send(router: &Router, ops: &str, status: StatusCode) -> Payload {
    let response = router
        .clone()
        .oneshot(
            Request::patch("/scim/v2/Users/subject")
                .header(header::CONTENT_TYPE, "application/scim+json")
                .body(Body::from(format!(r#"{{"Operations":[{ops}]}}"#)))
                .unwrap(),
        )
        .await
        .unwrap();
    let mime = if status == StatusCode::OK {
        "application/scim+json"
    } else {
        "application/json"
    };
    assert_eq!(response.status(), status);
    assert_eq!(response.headers()[header::CONTENT_TYPE], mime);
    serde_json::from_slice(&to_bytes(response.into_body(), 8192).await.unwrap()).unwrap()
}

#[tokio::test]
async fn validation_precedes_user_lookup() {
    let state = state_for(&empty_config());
    let router = authenticated(&state);
    send(&routes(&state), "", StatusCode::UNAUTHORIZED).await;
    let invalid = send(
        &router,
        r#"{"op":"move"}"#,
        StatusCode::UNPROCESSABLE_ENTITY,
    )
    .await;
    assert_eq!(invalid, serde_json::from_str::<Payload>(r#"{"detail":[{"type":"value_error","loc":["body","Operations",0,"op"],"msg":"Value error, op must be add, remove, or replace"}]}"#).unwrap());
    let error = send(&router, "", StatusCode::INTERNAL_SERVER_ERROR).await;
    let JsonData::Object(fields) = &error.0["error"] else {
        panic!("missing proxy error")
    };
    assert_eq!(fields["param"], JsonData::Null);
    assert_eq!(
        fields["type"],
        JsonData::String("internal_server_error".to_owned())
    );
    assert_eq!(fields["code"], JsonData::String("500".to_owned()));
}

#[rstest]
#[case::required(
    "{}",
    r#"{"type":"missing","loc":["body","Operations",0,"op"],"msg":"Field required"}"#
)]
#[case::string(r#"{"op":"add","path":4}"#, r#"{"type":"string_type","loc":["body","Operations",0,"path"],"msg":"Input should be a valid string"}"#)]
#[case::object("null", r#"{"type":"model_attributes_type","loc":["body","Operations",0],"msg":"Input should be a valid dictionary or object to extract fields from"}"#)]
#[tokio::test]
async fn operation_errors_name_the_field(#[case] op: &str, #[case] detail: &str) {
    let router = authenticated(&state_for(&empty_config()));
    let response = send(&router, op, StatusCode::UNPROCESSABLE_ENTITY).await;
    assert_eq!(
        response.0["detail"],
        JsonData::Array(vec![serde_json::from_str(detail).unwrap()])
    );
}

#[rstest]
#[case::missing(
    "{}",
    r#"{"type":"missing","loc":["body","Operations"],"msg":"Field required"}"#
)]
#[case::wrong_list(
    r#"{"Operations":{}}"#,
    r#"{"type":"list_type","loc":["body","Operations"],"msg":"Input should be a valid list"}"#
)]
#[case::syntax(
    "{?",
    r#"{"type":"json_invalid","loc":["body",1],"msg":"JSON decode error"}"#
)]
#[case::trailing(
    r#"{"Operations":[]}x"#,
    r#"{"type":"json_invalid","loc":["body",17],"msg":"JSON decode error"}"#
)]
#[tokio::test]
async fn malformed_patch_body(#[case] input: &str, #[case] detail: &str) {
    let response = decode(input.as_bytes()).unwrap_err();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    let body: Payload = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        body.0["detail"],
        JsonData::Array(vec![serde_json::from_str(detail).unwrap()])
    );
}

struct Database {
    fixture: PostgresFixture,
    state: Arc<ServerState>,
    store: Arc<PostgresStore>,
    router: Router,
}

impl Database {
    async fn provision() -> PostgresFixture {
        let url = Environment::parse_from(["scim-patch"])
            .url
            .map(SecretString::from);
        let schema = pinned_schema::statements().await.unwrap();
        PostgresFixture::provision_with_statements(url.as_ref(), schema)
            .resolve()
            .await
            .unwrap()
    }

    async fn open(admin: Option<&str>) -> Self {
        let fixture = Self::provision().await;
        let roles = admin.map_or_else(String::new, |group| {
            format!("litellm_settings:\n  scim_admin_group: {group}\n")
        });
        let config = ConfigLoader {
            lookup: BTreeMap::<String, String>::new(),
        }
        .load(&format!(
            "general_settings:\n  database_url: {}\n{roles}",
            fixture.options.url.expose_secret()
        ))
        .unwrap();
        let executor = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
        let mut deps = shared(
            Arc::clone(&executor.bundled_catalog),
            executor.client.clone(),
            BTreeMap::new(),
        )
        .unwrap();
        let pool = Pool::builder(Manager::new(fixture.options.config.clone(), NoTls))
            .build()
            .unwrap();
        let store = Arc::new(PostgresStore { pool: Some(pool) });
        deps.db = Some(Arc::clone(&store));
        let state = Arc::new(ServerState::new(
            &config,
            Arc::new(executor),
            Arc::new(deps),
        ));
        Slot::install(&state).await.unwrap();
        let router = authenticated(&state);
        Self {
            fixture,
            state,
            store,
            router,
        }
    }

    async fn cache_user(&self) {
        let stores = RoutedStores::writer_only(Arc::clone(&self.store));
        let lookup = ScimLookups { stores: &stores };
        let before = lookup.check_user_exists("subject").await.unwrap();
        let ports = Slot::composed(&self.state.auth_key_lookup).unwrap();
        let cache = ports.cache.as_ref();
        cache
            .write("subject", &before, cache.management_ttl())
            .await
            .unwrap();
        assert!(cache.read("subject").await.unwrap().is_some());
    }

    async fn sql(&self, statements: &str) {
        let client = self.store.session().await.unwrap();
        client.batch_execute(statements).await.unwrap();
    }

    async fn flag(&self, query: &str) -> bool {
        let client = self.store.session().await.unwrap();
        client.query_one(query, &[]).await.unwrap().get(0)
    }

    async fn close(self) {
        self.state.auth_key_lookup.tasks.close();
        self.state.auth_key_lookup.tasks.wait().await;
        drop(self.router);
        drop(self.state);
        drop(self.store);
        self.fixture.close_async().await.unwrap();
    }
}

const USER: &str = r#"INSERT INTO "LiteLLM_UserTable" (user_id,user_role,teams,models) VALUES ('subject','internal_user','{}','{}')"#;
const KEY: &str = r#"INSERT INTO "LiteLLM_VerificationToken" (user_id,token,models) VALUES ('subject','hash','{}')"#;
const BLOCKED: &str = r#"SELECT blocked AND metadata @> '{"scim_blocked":true}' FROM "LiteLLM_VerificationToken" WHERE user_id='subject'"#;
const DISABLE: &str = r#"{"op":"replace","path":"Active","value":false}"#;
const ENABLE: &str = r#"{"op":"replace","path":"Active","value":true}"#;

#[tokio::test]
async fn active_changes_after_user_write() {
    let db = Database::open(None).await;
    send(&db.router, DISABLE, StatusCode::NOT_FOUND).await;
    db.sql(USER).await;
    db.sql(KEY).await;
    db.cache_user().await;
    let ports = Slot::composed(&db.state.auth_key_lookup).unwrap();
    let cache = ports.cache.as_ref();
    let disabled = send(&db.router, DISABLE, StatusCode::OK).await;
    assert_eq!(disabled.0["active"], JsonData::Bool(false));
    assert!(db.flag(BLOCKED).await);
    assert!(cache.read("subject").await.unwrap().is_none());
    let removed = send(
        &db.router,
        r#"{"op":"remove","path":"active"}"#,
        StatusCode::OK,
    )
    .await;
    assert_eq!(removed.0["active"], JsonData::Bool(true));
    assert!(db.flag(BLOCKED).await);
    send(&db.router, ENABLE, StatusCode::OK).await;
    assert!(db.flag(BLOCKED).await);
    send(&db.router, DISABLE, StatusCode::OK).await;
    send(&db.router, ENABLE, StatusCode::OK).await;
    assert!(db.flag(r#"SELECT NOT blocked AND NOT (metadata ? 'scim_blocked') FROM "LiteLLM_VerificationToken""#).await);
    assert!(
        db.flag(r#"SELECT user_role='internal_user' FROM "LiteLLM_UserTable""#)
            .await
    );
    drop(ports);
    db.close().await;
}

#[tokio::test]
async fn role_follows_final_roster() {
    let db = Database::open(Some("Admins")).await;
    db.sql(USER).await;
    db.sql(r#"INSERT INTO "LiteLLM_TeamTable" (team_id,team_alias,members_with_roles,members,admins,models) VALUES ('a','Admins','[]','{}','{}','{}')"#).await;
    send(&db.router, r#"{"op":"add","path":"groups","value":"a"},{"op":"add","value":{"displayName":"Alias","externalId":"id"}}"#, StatusCode::OK).await;
    assert!(db.flag(r#"SELECT user_role='proxy_admin' AND teams=ARRAY['a'] AND user_alias='Alias' AND sso_user_id='id' FROM "LiteLLM_UserTable""#).await);
    assert!(
        db.flag(r#"SELECT jsonb_array_length(members_with_roles)=1 FROM "LiteLLM_TeamTable""#)
            .await
    );
    send(
        &db.router,
        r#"{"op":"remove","path":"groups[value eq 'a']"},{"op":"remove","path":"externalId"}"#,
        StatusCode::OK,
    )
    .await;
    assert!(db.flag(r#"SELECT user_role='internal_user_viewer' AND teams='{}' AND user_alias='Alias' AND sso_user_id IS NULL FROM "LiteLLM_UserTable""#).await);
    assert!(
        db.flag(
            r#"SELECT jsonb_typeof(members_with_roles)='string' AND (members_with_roles #>> '{}')::jsonb='[]' FROM "LiteLLM_TeamTable""#
        )
        .await
    );
    db.close().await;
}

#[tokio::test]
async fn failures_respect_write_order() {
    let db = Database::open(None).await;
    db.sql(USER).await;
    db.sql(KEY).await;
    send(
        &db.router,
        r#"{"op":"remove","path":"roles.value"}"#,
        StatusCode::BAD_REQUEST,
    )
    .await;
    db.cache_user().await;
    let ports = Slot::composed(&db.state.auth_key_lookup).unwrap();
    db.sql(r#"ALTER TABLE "LiteLLM_UserTable" ADD CONSTRAINT refuse CHECK (metadata='{}')"#)
        .await;
    send(&db.router, DISABLE, StatusCode::INTERNAL_SERVER_ERROR).await;
    assert!(
        db.flag(r#"SELECT blocked IS NULL FROM "LiteLLM_VerificationToken""#)
            .await
    );
    assert!(ports.cache.read("subject").await.unwrap().is_some());
    db.sql(r#"ALTER TABLE "LiteLLM_UserTable" DROP CONSTRAINT refuse; ALTER TABLE "LiteLLM_VerificationToken" ADD CONSTRAINT refuse CHECK (blocked IS NULL)"#).await;
    send(&db.router, DISABLE, StatusCode::INTERNAL_SERVER_ERROR).await;
    assert!(
        db.flag(r#"SELECT metadata @> '{"scim_active":false}' FROM "LiteLLM_UserTable""#)
            .await
    );
    assert!(ports.cache.read("subject").await.unwrap().is_none());
    drop(ports);
    db.close().await;
}

#[tokio::test]
async fn roster_failure_prevents_user_write() {
    let db = Database::open(None).await;
    db.sql(USER).await;
    db.sql(r#"UPDATE "LiteLLM_UserTable" SET teams=ARRAY['missing']"#)
        .await;
    send(&db.router, r#"{"op":"remove","path":"groups","value":"missing"},{"op":"add","path":"displayName","value":"changed"}"#, StatusCode::BAD_REQUEST).await;
    assert!(
        db.flag(r#"SELECT teams=ARRAY['missing'] AND user_alias IS NULL FROM "LiteLLM_UserTable""#)
            .await
    );
    db.close().await;
}

#[tokio::test]
async fn metadata_drops_nul_bytes_before_the_write() {
    let db = Database::open(None).await;
    db.sql(USER).await;
    send(
        &db.router,
        r#"{"op":"add","path":"custom","value":"a\u0000b"}"#,
        StatusCode::OK,
    )
    .await;
    assert!(
        db.flag(r#"SELECT metadata->>'custom' = 'ab' FROM "LiteLLM_UserTable""#)
            .await
    );
    db.close().await;
}
