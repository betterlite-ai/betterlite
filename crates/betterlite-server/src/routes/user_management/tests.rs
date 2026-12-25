#![cfg(test)]

use super::input::generate_input;
use crate::key_persistence::input::{RequestType, TableName};
use betterlite_server_base::key_fields::decode::decode_key_request;

#[test]
fn generation_input_preserves_identity() {
    let fields = decode_key_request(br#"{"user_id":"user","table_name":"user","user_email":"x@example.com","max_budget":5,"models":["model"],"user_alias":"Alias","user_role":"internal_user","sso_user_id":"sso","send_invite_email":true,"object_permission_id":"grants","metadata":{"probe":true}}"#).unwrap().object().unwrap();
    let input = generate_input(&fields).unwrap();
    assert_eq!(input.request_type, RequestType::User);
    assert_eq!(input.table_name, Some(TableName::User));
    assert_eq!(input.user_email.as_deref(), Some("x@example.com"));
    assert_eq!(input.models, ["model"]);
    assert!(input.router_settings.is_none());
    assert_eq!(input.user_alias.as_deref(), Some("Alias"));
    assert_eq!(input.user_role.as_deref(), Some("internal_user"));
    assert_eq!(input.sso_user_id.as_deref(), Some("sso"));
    assert_eq!(input.send_invite_email, Some(true));
    assert_eq!(input.object_permission_id.as_deref(), Some("grants"));
    assert_eq!(input.metadata.0.unwrap()["probe"], JsonData::Bool(true));
}

#[path = "fixtures/assembly.rs"]
mod assembly;

use super::error::{RouteError, exception};
use super::routes;
use crate::key_persistence::error::KeyPersistenceError;
use crate::routes::tests::{empty_config, state_for};
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::{Extension, Router};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_server_management::user_management::error::CreateError;
use betterlite_server_management::user_management::fields::Fields;
use std::collections::BTreeMap;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

#[test]
fn existing_proxy_exception_is_preserved() {
    let state = state_for(&empty_config());
    let proxy = ProxyException::new(ProxyExceptionInit {
        message: "alias required".to_owned(),
        error_type: "alias_error".to_owned(),
        code: ExceptionCode::Status(400),
        param: Some("key_alias".to_owned()),
        headers: BTreeMap::from([("retry-after".to_owned(), "7".to_owned())]),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    });
    let error = CreateError::Effect(RouteError::Generation(KeyPersistenceError::RotationAlias(
        Box::new(proxy.clone()),
    )));
    assert_eq!(exception(&state, &error), proxy);
}

#[tokio::test]
async fn no_database400_no_reachable500() {
    let state = state_for(&empty_config());
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(Fields::new())).unwrap();
    let router = routes(&state)
        .layer(Extension(TaskTracker::new()))
        .layer(Extension(auth));
    let response = router
        .oneshot(
            Request::post("/user/new")
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
    let fields: Fields = serde_json::from_slice(&bytes).unwrap();
    assert!(fields.contains_key("error"));
}

#[tokio::test]
async fn route_requires_auth_and_rejects_password() {
    let state = state_for(&empty_config());
    let router: Router = routes(&state).layer(Extension(TaskTracker::new()));
    let missing = router
        .clone()
        .oneshot(Request::post("/user/new").body(Body::from("{}")).unwrap())
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(Fields::new())).unwrap();
    let rejected = router
        .layer(Extension(auth))
        .oneshot(
            Request::post("/user/new")
                .body(Body::from(r#"{"password":"secret"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rejected.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

use super::enrollment::RequestEnrollment;
use crate::routes::team_member_writes::enrollment;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_management::user_fields::membership::TeamAddError;
use std::sync::Mutex;

#[test]
fn enrollment_failure_preserves_proxy_fields() {
    let state = state_for(&empty_config());
    let (native, _audit) = enrollment(&state);
    let proxy = ProxyException::new(ProxyExceptionInit {
        message: "membership denied".to_owned(),
        error_type: "team_denial".to_owned(),
        code: ExceptionCode::Status(401),
        param: Some("/team/member_add".to_owned()),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    });
    let adder = RequestEnrollment {
        inner: &native,
        proxy: Mutex::new(Some(proxy.clone())),
    };
    let failure = adder
        .finish(Err(CreateError::Team(TeamAddError::Proxy {
            error_type: proxy.error_type.clone(),
            message: proxy.message.clone(),
        })))
        .unwrap_err();
    assert_eq!(exception(&state, &failure), proxy);
    // A swallowed duplicate must never turn a successful response into a failure.
    let duplicate = RequestEnrollment {
        inner: &native,
        proxy: Mutex::new(Some(proxy)),
    };
    let success = Fields::from([("key".to_owned(), JsonData::String("raw".to_owned()))]);
    assert_eq!(duplicate.finish(Ok(success.clone())).unwrap(), success);
}

use rstest::rstest;

mod database;
use self::database::{DEFAULT_TEAMS, Database, MEMBERSHIP, TEAM, USER, post};
use crate::routes::team_create::routes as team_routes;
use betterlite_auth::auth_user_lookup::lookup::UserLookupRequest;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_db::team_rows::member::{Member, MemberRole};

#[tokio::test]
async fn upserted_user_joins_default_teams() {
    let db = Database::open(DEFAULT_TEAMS).await;
    db.pool
        .get()
        .await
        .unwrap()
        .execute(TEAM, &[])
        .await
        .unwrap();
    let lookup = db
        .state
        .auth_key_validation
        .user_lookup(&db.state, None)
        .unwrap();
    let user = lookup
        .get_user_object(UserLookupRequest {
            user_id: Some("upserted"),
            user_email: Some("upserted@example.com"),
            user_id_upsert: true,
            check_db_only: Some(true),
            sso_user_id: None,
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(user.user_id, "upserted");
    assert!(db.flag(MEMBERSHIP, &[&"upserted"]).await);
    let row = db.pool.get().await.unwrap().query_one(r#"SELECT members_with_roles::TEXT FROM "LiteLLM_TeamTable" WHERE team_id='default-team'"#, &[]).await.unwrap();
    let roster: Vec<Member> = serde_json::from_str(&row.get::<_, String>(0)).unwrap();
    assert_eq!(
        roster[0].base.user_email.as_deref(),
        Some("upserted@example.com")
    );
    db.close().await;
}

#[tokio::test]
async fn generated_key_authenticates_hash_only_storage() {
    let db = Database::open("").await;
    let (status, fields) = db
        .request(
            r#"{"user_id":"key-user","user_email":"key@example.com"}"#,
            "proxy_admin",
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let JsonData::String(raw) = &fields["key"] else {
        panic!("a generated key")
    };
    assert!(raw.starts_with("sk-"));
    let outcome = assembly::creation_test_authenticate(&db.state, raw)
        .await
        .unwrap();
    let hash = hash_token(raw);
    assert_eq!(outcome.hashed_token, hash);
    assert!(db.flag(r#"SELECT EXISTS(SELECT 1 FROM "LiteLLM_VerificationToken" WHERE token=$1 AND user_id='key-user')"#, &[&hash]).await);
    assert!(
        !db.flag(
            r#"SELECT EXISTS(SELECT 1 FROM "LiteLLM_VerificationToken" WHERE token=$1)"#,
            &[&raw]
        )
        .await
    );
    assert_eq!(fields.get("token"), Some(&JsonData::Null));
    assert_eq!(fields.get("token_id"), Some(&JsonData::Null));
    db.close().await;
}

#[tokio::test]
async fn failure_keeps_prior_rows() {
    let db = Database::open(DEFAULT_TEAMS).await;
    db.pool
        .get()
        .await
        .unwrap()
        .execute(TEAM, &[])
        .await
        .unwrap();
    let (status, fields) = db
        .request(
            r#"{"user_id":"partial","organizations":["missing-org"],"auto_create_key":false}"#,
            "proxy_admin",
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fields["key"], JsonData::String(String::new()));
    assert!(db.flag(USER, &[&"partial"]).await);
    assert!(db.flag(MEMBERSHIP, &[&"partial"]).await);
    db.pool.get().await.unwrap().execute(r#"ALTER TABLE "LiteLLM_UserTable" ADD CONSTRAINT fail_create CHECK (user_id != 'rejected')"#, &[]).await.unwrap();
    let (failed, _) = db
        .request(
            r#"{"user_id":"rejected","object_permission":{"mcp_servers":[]}}"#,
            "proxy_admin",
        )
        .await;
    assert_eq!(failed, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        db.flag(
            r#"SELECT EXISTS(SELECT 1 FROM "LiteLLM_ObjectPermissionTable")"#,
            &[]
        )
        .await
    );
    assert!(!db.flag(USER, &[&"rejected"]).await);
    db.close().await;
}

#[tokio::test]
async fn generation_user_type_router_none() {
    let db = Database::open("").await;
    let (status, fields) = db.request(r#"{"user_id":"no-key","auto_create_key":false,"models":["not-a-router-model"],"max_budget":17}"#, "proxy_admin").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fields["key"], JsonData::String(String::new()));
    assert!(db.flag(r#"SELECT EXISTS(SELECT 1 FROM "LiteLLM_UserTable" WHERE user_id='no-key' AND max_budget=17)"#, &[]).await);
    assert!(
        !db.flag(
            r#"SELECT EXISTS(SELECT 1 FROM "LiteLLM_VerificationToken" WHERE user_id='no-key')"#,
            &[]
        )
        .await
    );
    db.close().await;
}

#[tokio::test]
async fn enrollment_user_role_and_null_member_budget() {
    let db = Database::open("").await;
    db.pool
        .get()
        .await
        .unwrap()
        .execute(TEAM, &[])
        .await
        .unwrap();
    let (status, _) = db.request(r#"{"user_id":"legacy","team_id":"default-team","user_email":"legacy@example.com","auto_create_key":false}"#, "proxy_admin").await;
    assert_eq!(status, StatusCode::OK);
    assert!(db.flag(r#"SELECT EXISTS(SELECT 1 FROM "LiteLLM_TeamMembership" WHERE user_id='legacy' AND team_id='default-team' AND budget_id IS NULL)"#, &[]).await);
    let client = db.pool.get().await.unwrap();
    let row = client.query_one(r#"SELECT members_with_roles::TEXT FROM "LiteLLM_TeamTable" WHERE team_id='default-team'"#, &[]).await.unwrap();
    let roster: Vec<Member> = serde_json::from_str(&row.get::<_, String>(0)).unwrap();
    assert_eq!(roster[0].role, MemberRole::User);
    assert_eq!(
        roster[0].base.user_email.as_deref(),
        Some("legacy@example.com")
    );
    drop(client);
    db.close().await;
}

#[tokio::test]
async fn actual_teams_refetched() {
    let db = Database::open(DEFAULT_TEAMS).await;
    db.pool
        .get()
        .await
        .unwrap()
        .execute(TEAM, &[])
        .await
        .unwrap();
    let (status, response) = db.request(r#"{"user_id":"partial-teams","auto_create_key":false,"teams":["missing-team","default-team"]}"#, "proxy_admin").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        response["teams"],
        JsonData::Array(vec![JsonData::String("default-team".to_owned())])
    );
    let (empty_status, suppressed) = db
        .request(
            r#"{"user_id":"empty-teams","auto_create_key":false,"teams":[]}"#,
            "proxy_admin",
        )
        .await;
    assert_eq!(empty_status, StatusCode::OK);
    assert_eq!(suppressed["teams"], JsonData::Array(vec![]));
    assert!(!db.flag(MEMBERSHIP, &[&"empty-teams"]).await);
    db.close().await;
}

use std::fs::read_to_string;
use std::sync::Arc;
use tempfile::NamedTempFile;
use tracing::subscriber::set_default;
use tracing_subscriber::fmt;

#[rstest]
#[case::role(r#"{"user_role":"proxy_admin"}"#, "internal_user", 403)]
#[case::delegation(r#"{"permissions":{}}"#, "internal_user", 403)]
#[case::duration(r#"{"budget_duration":"invalid"}"#, "proxy_admin", 400)]
#[case::failure(r#"{"duration":"invalid"}"#, "proxy_admin", 500)]
#[tokio::test]
async fn route_logs_and_maps_each_error_class(
    #[case] input: &str,
    #[case] role: &str,
    #[case] code: u16,
) {
    let db = Database::open("").await;
    let log = NamedTempFile::new().unwrap();
    let subscriber = fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(Arc::new(log.reopen().unwrap()))
        .finish();
    let guard = set_default(subscriber);
    let (status, response) = db.request(input, role).await;
    assert_eq!(status.as_u16(), code);
    let JsonData::Object(error) = &response["error"] else {
        panic!("a proxy error")
    };
    assert_eq!(
        error["type"],
        JsonData::String("internal_server_error".to_owned())
    );
    assert_eq!(error["code"], JsonData::String(code.to_string()));
    assert_eq!(error["param"], JsonData::Null);
    let logs = read_to_string(log.path()).unwrap();
    assert_eq!(logs.matches("/user/new: creation failed").count(), 1);
    drop(guard);
    db.close().await;
}

#[tokio::test]
async fn scheduled_hook_persists_created_user_audit() {
    let db = Database::open("litellm_settings:\n  store_audit_logs: true\n").await;
    let (status, _) = db
        .request(
            r#"{"user_id":"audited","auto_create_key":false}"#,
            "proxy_admin",
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    db.drain().await;
    assert!(db.flag(r#"SELECT EXISTS(SELECT 1 FROM "LiteLLM_AuditLog" WHERE object_id='audited' AND action='created' AND changed_by='test-admin')"#, &[]).await);
    db.close().await;
}

#[tokio::test]
async fn legacy_http_denial_keeps_created_user() {
    let db = Database::open("").await;
    db.pool
        .get()
        .await
        .unwrap()
        .execute(TEAM, &[])
        .await
        .unwrap();
    let (status, response) = db
        .request(
            r#"{"user_id":"denied-enrollment","team_id":"default-team","auto_create_key":false}"#,
            "internal_user",
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response["teams"], JsonData::Array(vec![]));
    assert!(db.flag(USER, &[&"denied-enrollment"]).await);
    assert!(!db.flag(MEMBERSHIP, &[&"denied-enrollment"]).await);
    db.close().await;
}

#[tokio::test]
async fn explicit_team_record_preserves_role_and_budget() {
    let db = Database::open("").await;
    db.pool
        .get()
        .await
        .unwrap()
        .execute(TEAM, &[])
        .await
        .unwrap();
    let (status, response) = db.request(r#"{"user_id":"team-admin","auto_create_key":false,"teams":[{"team_id":"default-team","user_role":"admin","max_budget_in_team":0}]}"#, "proxy_admin").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        response["teams"],
        JsonData::Array(vec![JsonData::String("default-team".to_owned())])
    );
    assert!(db.flag(r#"SELECT EXISTS(SELECT 1 FROM "LiteLLM_TeamMembership" m JOIN "LiteLLM_BudgetTable" b ON m.budget_id=b.budget_id WHERE m.user_id='team-admin' AND b.max_budget=0)"#, &[]).await);
    db.close().await;
}

#[rstest]
#[case::admin("proxy_admin", true)]
#[case::ordinary("internal_user", false)]
#[tokio::test]
async fn organization_enrollment_respects_access(#[case] role: &str, #[case] enrolled: bool) {
    let db = Database::open("").await;
    db.pool.get().await.unwrap().execute(r#"INSERT INTO "LiteLLM_BudgetTable" (budget_id,created_by,updated_by) VALUES ('org-budget','test','test')"#, &[]).await.unwrap();
    db.pool.get().await.unwrap().execute(r#"INSERT INTO "LiteLLM_OrganizationTable" (organization_id,organization_alias,budget_id,models,created_by,updated_by) VALUES ('org','Org','org-budget','{}','test','test')"#, &[]).await.unwrap();
    db.pool.get().await.unwrap().execute(r#"INSERT INTO "LiteLLM_UserTable" (user_id,user_role) VALUES ('test-admin','internal_user')"#, &[]).await.unwrap();
    let (status, _) = db
        .request(
            r#"{"user_id":"org-member","organizations":["org"],"auto_create_key":false}"#,
            role,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(db.flag(r#"SELECT EXISTS(SELECT 1 FROM "LiteLLM_OrganizationMembership" WHERE user_id='org-member' AND organization_id='org' AND user_role='internal_user')"#, &[]).await, enrolled);
    db.close().await;
}

#[tokio::test]
async fn invitation_delivery_failure_is_background_only() {
    let db = Database::open("  alerting: [email]\n").await;
    let log = NamedTempFile::new().unwrap();
    let subscriber = fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(Arc::new(log.reopen().unwrap()))
        .finish();
    let guard = set_default(subscriber);
    let (status, _) = db.request(r#"{"user_id":"invited","user_email":"invited@example.com","send_invite_email":true,"auto_create_key":false}"#, "proxy_admin").await;
    assert_eq!(status, StatusCode::OK);
    db.drain().await;
    assert!(
        db.flag(
            r#"SELECT EXISTS(SELECT 1 FROM "LiteLLM_InvitationLink" WHERE user_id='invited')"#,
            &[]
        )
        .await
    );
    let messages = read_to_string(log.path()).unwrap();
    assert!(messages.contains("Error sending email alert: the email could not be sent"));
    drop(guard);
    db.close().await;
}

const STORED_ALIAS: &str =
    r#"SELECT EXISTS(SELECT 1 FROM "LiteLLM_UserTable" WHERE user_id=$1 AND user_alias='stored')"#;

// a stored litellm_settings row, the value /config/update hands RuntimeOverrides
fn store(db: &Database, key: &'static str, raw: &str) {
    let value: JsonValue = serde_json::from_str(raw).unwrap();
    db.state
        .shared
        .config_sync
        .runtime_overrides
        .set(key, value);
}

// new_user reads litellm.default_internal_user_params per request, so a stored row reaches the next /user/new
#[tokio::test]
async fn db_override_default_internal_user_params_route() {
    let db = Database::open(
        "litellm_settings:\n  default_internal_user_params:\n    user_alias: configured\n",
    )
    .await;
    store(
        &db,
        "default_internal_user_params",
        r#"{"user_alias": "stored"}"#,
    );
    let (status, _) = db
        .request(
            r#"{"user_id":"stored-defaults","auto_create_key":false}"#,
            "proxy_admin",
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert!(db.flag(STORED_ALIAS, &[&"stored-defaults"]).await);
    db.close().await;
}

// get_user_object and check_if_default_team_set read the stored row, so a key-auth user gets its defaults and teams
#[tokio::test]
async fn db_override_default_internal_user_params_lookup() {
    let db = Database::open(
        "litellm_settings:\n  default_internal_user_params:\n    user_alias: configured\n    teams: [configured-team]\n",
    )
    .await;
    db.pool
        .get()
        .await
        .unwrap()
        .execute(TEAM, &[])
        .await
        .unwrap();
    store(
        &db,
        "default_internal_user_params",
        r#"{"user_alias": "stored", "teams": ["default-team"]}"#,
    );
    let lookup = db
        .state
        .auth_key_validation
        .user_lookup(&db.state, None)
        .unwrap();
    let user = lookup
        .get_user_object(UserLookupRequest {
            user_id: Some("stored-upsert"),
            user_email: Some("stored-upsert@example.com"),
            user_id_upsert: true,
            check_db_only: Some(true),
            sso_user_id: None,
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(user.user_id, "stored-upsert");
    assert!(db.flag(STORED_ALIAS, &[&"stored-upsert"]).await);
    assert!(db.flag(MEMBERSHIP, &[&"stored-upsert"]).await);
    db.close().await;
}

// new_team reads litellm.default_team_params per call, so a stored row reaches the next /team/new; the switch keeps the admin caller off the roster
#[tokio::test]
async fn db_override_default_team_params() {
    let db = Database::open(
        "  disable_auto_add_proxy_admin_to_teams: true\nlitellm_settings:\n  default_team_params:\n    tpm_limit: 30\n",
    )
    .await;
    store(&db, "default_team_params", r#"{"tpm_limit": 70}"#);
    let router = team_routes(&db.state).layer(Extension(db.tasks.clone()));
    let (status, _) = post(
        router,
        "/team/new",
        r#"{"team_id":"stored-params"}"#,
        "proxy_admin",
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(db.flag(r#"SELECT EXISTS(SELECT 1 FROM "LiteLLM_TeamTable" WHERE team_id='stored-params' AND tpm_limit=70)"#, &[]).await);
    db.close().await;
}
