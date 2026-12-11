#![cfg(test)]

use super::fields::{Fields, NewUserResponse, request_fields, response_fields};
use crate::proxy_request_contracts::user::NewUserRequest;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::key_fields::decode::decode_key_request;

#[test]
fn request_defaults_and_password422() {
    let input: JsonValue = serde_json::from_str("{}").unwrap();
    let request = NewUserRequest::from_value(&input).unwrap();
    let fields = request_fields(&request).unwrap();
    assert_eq!(fields.get("auto_create_key"), Some(&JsonData::Bool(true)));
    assert_eq!(
        fields.get("spend"),
        Some(&serde_json::from_str::<JsonData>("0.0").unwrap())
    );
    assert_eq!(fields.get("user_id"), Some(&JsonData::Null));
    let password: JsonValue = serde_json::from_str(r#"{"password":"secret"}"#).unwrap();
    assert!(NewUserRequest::from_value(&password).is_err());
}

#[test]
fn response_fields_no_token_id_key_default() {
    let input = decode_key_request(br#"{"user_id":"user","user_email":"x@example.com","teams":["old"],"token_id":"hash","unknown":true}"#).unwrap();
    let response =
        response_fields(input.object().unwrap(), Some(vec!["actual".to_owned()])).unwrap();
    assert_eq!(response.get("key"), Some(&JsonData::String(String::new())));
    assert_eq!(
        response.get("user_email"),
        Some(&JsonData::String("x@example.com".to_owned()))
    );
    assert_eq!(
        response.get("teams"),
        Some(&JsonData::Array(vec![JsonData::String(
            "actual".to_owned()
        )]))
    );
    assert_eq!(response.get("token_id"), Some(&JsonData::Null));
    assert_eq!(response.get("token"), Some(&JsonData::Null));
    assert!(!response.contains_key("unknown"));
    assert_eq!(response.get("model_max_budget"), Some(&JsonData::Null));
}

#[test]
fn present_null_token_is_rejected() {
    let input = decode_key_request(br#"{"token":null}"#).unwrap();
    assert!(response_fields(input.object().unwrap(), None).is_err());
}

mod support;

use self::support::Harness;
use super::error::CreateError;
use crate::user_fields::duplicates::{DuplicateError, DuplicateField};
use betterlite_auth::user_roles::UserRole;
use rstest::rstest;

const IDENTITY: &str = r#"{"user_id":"requested","user_email":"user@example.com"}"#;

#[tokio::test]
async fn no_database400_no_reachable500() {
    let harness = Harness::default();
    let error = harness
        .run(IDENTITY, Some(UserRole::ProxyAdmin), false)
        .await
        .unwrap_err();
    assert!(matches!(error, CreateError::NoDatabase));
    assert!(harness.calls.lock().unwrap().is_empty());
}

#[rstest]
#[case::duration(r#"{"user_id":"requested","user_email":"user@example.com","budget_duration":"invalid"}"#, None, Vec::<String>::new())]
#[case::id(IDENTITY, Some(DuplicateField::Id), vec!["id".to_owned()])]
#[case::email(IDENTITY, Some(DuplicateField::Email), vec!["id".to_owned(), "email".to_owned()])]
#[tokio::test]
async fn duration_before_duplicate_id_before_duplicate_email(
    #[case] input: &str,
    #[case] duplicate: Option<DuplicateField>,
    #[case] calls: Vec<String>,
) {
    let mut harness = Harness::default();
    harness.duplicate = duplicate;
    let error = harness
        .run(input, Some(UserRole::ProxyAdmin), true)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        CreateError::Duration(_) | CreateError::Duplicate(DuplicateError::Conflict(_))
    ));
    assert_eq!(*harness.calls.lock().unwrap(), calls);
}

#[rstest]
#[case::admin("proxy_admin")]
#[case::viewer("proxy_admin_viewer")]
#[tokio::test]
async fn nonadmin_administrative_role403(#[case] role: &str) {
    let harness = Harness::default();
    let input = format!(
        r#"{{"user_id":"requested","user_email":"user@example.com","user_role":"{role}"}}"#
    );
    let error = harness
        .run(&input, Some(UserRole::InternalUser), true)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        CreateError::AdministrativeRole {
            caller: Some(UserRole::InternalUser),
            ..
        }
    ));
    assert_eq!(*harness.calls.lock().unwrap(), ["id", "email"]);
}

#[tokio::test]
async fn permission_delegation_before_any_write() {
    let harness = Harness::default();
    let input = r#"{"user_id":"requested","user_email":"user@example.com","permissions":{}}"#;
    let error = harness
        .run(input, Some(UserRole::InternalUser), true)
        .await
        .unwrap_err();
    assert!(matches!(error, CreateError::Delegation(_)));
    assert_eq!(*harness.calls.lock().unwrap(), ["id", "email"]);
}

#[tokio::test]
async fn object_permission_written_before_generation() {
    let mut harness = Harness::default();
    harness.fail_generation = true;
    let error = harness
        .run(IDENTITY, Some(UserRole::ProxyAdmin), true)
        .await
        .unwrap_err();
    assert!(matches!(error, CreateError::Effect(_)));
    assert_eq!(
        *harness.calls.lock().unwrap(),
        ["id", "email", "object", "generation"]
    );
    assert_eq!(
        harness.sent.lock().unwrap().get("object_permission_id"),
        Some(&JsonData::String("grants".to_owned()))
    );
}

#[rstest]
#[case::absent(IDENTITY, vec!["id", "email", "object", "generation", "team:default", "fetch", "hook"])]
#[case::empty(r#"{"user_id":"requested","user_email":"user@example.com","teams":[]}"#, vec!["id", "email", "object", "generation", "fetch", "hook"])]
#[tokio::test]
async fn teams_none_uses_default_empty_suppresses(#[case] input: &str, #[case] calls: Vec<&str>) {
    let harness = Harness::default();
    let response = harness
        .run(input, Some(UserRole::ProxyAdmin), true)
        .await
        .unwrap();
    assert_eq!(*harness.calls.lock().unwrap(), calls);
    assert_eq!(
        response.get("teams"),
        Some(&JsonData::Array(vec![JsonData::String(
            "actual".to_owned()
        )]))
    );
}

#[tokio::test]
async fn legacy_team_id_precedes_teams() {
    let harness = Harness::default();
    let input = r#"{"user_id":"requested","user_email":"user@example.com","teams":["ignored"],"team_id":"legacy","organizations":["org"]}"#;
    let response = harness
        .run(input, Some(UserRole::ProxyAdmin), true)
        .await
        .unwrap();
    assert_eq!(
        *harness.calls.lock().unwrap(),
        [
            "id",
            "email",
            "object",
            "generation",
            "team:legacy",
            "fetch",
            "org:org",
            "hook"
        ]
    );
    assert_eq!(
        response.get("key"),
        Some(&JsonData::String("raw-key".to_owned()))
    );
    let sent = harness.sent.lock().unwrap();
    assert!(!sent.contains_key("password"));
    assert!(!sent.contains_key("organizations"));
    assert!(!sent.contains_key("teams"));
}

#[tokio::test]
async fn response_validation_before_scheduled_user_hook() {
    let mut harness = Harness::default();
    harness.null_token = true;
    let error = harness
        .run(IDENTITY, Some(UserRole::ProxyAdmin), true)
        .await
        .unwrap_err();
    assert!(matches!(error, CreateError::Fields(_)));
    assert_eq!(
        *harness.calls.lock().unwrap(),
        [
            "id",
            "email",
            "object",
            "generation",
            "team:default",
            "fetch"
        ]
    );
}

#[rstest]
#[case::ordinary(IDENTITY, UserRole::InternalUser)]
#[case::administrator(
    r#"{"user_id":"requested","user_email":"user@example.com","user_role":"proxy_admin"}"#,
    UserRole::ProxyAdmin
)]
#[tokio::test]
async fn native_user_creation_has_no_license_count_or_cap(
    #[case] input: &str,
    #[case] role: UserRole,
) {
    let harness = Harness::default();
    let response = harness.run(input, Some(role), true).await.unwrap();
    assert_eq!(
        response.get("user_id"),
        Some(&JsonData::String("generated".to_owned()))
    );
    assert_eq!(
        *harness.calls.lock().unwrap(),
        [
            "id",
            "email",
            "object",
            "generation",
            "team:default",
            "fetch",
            "hook"
        ]
    );
}

mod database;
use self::database::{DEFAULT_TEAMS, Database, MEMBERSHIP, TEAM, USER};
use axum::http::StatusCode;
use betterlite_auth::auth_user_lookup::lookup::UserLookupRequest;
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
    let outcome = db.state.creation_test_authenticate(raw).await.unwrap();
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
async fn password_removed_and_orgs_not_forwarded() {
    let harness = Harness::default();
    let _response = harness.run(r#"{"user_id":"requested","user_email":"user@example.com","password":null,"organizations":[],"teams":[]}"#, Some(UserRole::ProxyAdmin), true).await.unwrap();
    let fields = harness.sent.lock().unwrap();
    assert!(!fields.contains_key("password"));
    assert!(!fields.contains_key("organizations"));
    assert!(!fields.contains_key("auto_create_key"));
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

#[tokio::test]
async fn organizations_after_team_fetch() {
    let harness = Harness::default();
    let _response = harness.run(r#"{"user_id":"requested","user_email":"user@example.com","organizations":["first","second"]}"#, Some(UserRole::ProxyAdmin), true).await.unwrap();
    assert_eq!(
        *harness.calls.lock().unwrap(),
        [
            "id",
            "email",
            "object",
            "generation",
            "team:default",
            "fetch",
            "org:first",
            "org:second",
            "hook"
        ]
    );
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

#[rstest]
#[case::absent(r#"{"key":"raw","user_role":null,"teams":null}"#, "null")]
#[case::untyped_list(
    r#"{"key":"raw","teams":["id",{"team_id":"id"},7]}"#,
    r#"["id",{"team_id":"id"},7]"#
)]
#[test]
fn reusable_response_contract(#[case] input: &str, #[case] teams: &str) {
    let decoded = NewUserResponse::read(serde_json::from_str(input).unwrap()).unwrap();
    let fields: Fields = serde_json::from_value(serde_json::to_value(decoded).unwrap()).unwrap();
    assert_eq!(
        fields["teams"],
        serde_json::from_str::<JsonData>(teams).unwrap()
    );
    assert_eq!(fields["user_role"], JsonData::Null);
    assert_eq!(fields["model_max_budget"], JsonData::Null);
    assert_eq!(fields["token_id"], JsonData::Null);
}

#[test]
fn response_keeps_declared_values_and_validates() {
    let input = decode_key_request(br#"{"token":"raw-key","key":"ignored","token_id":"stored-hash","user_id":"created","user_alias":"Alias","user_role":"proxy_admin_viewer","max_budget":0,"user_email":"x@example.com","teams":[],"model_max_budget":"{\"model\":{\"max_budget\":2}}","created_at":"2026-01-01T00:00:00Z"}"#).unwrap().object().unwrap();
    let fields = response_fields(input, None).unwrap();
    assert_eq!(fields["key"], JsonData::String("raw-key".to_owned()));
    assert_eq!(
        fields["user_role"],
        JsonData::String("proxy_admin_viewer".to_owned())
    );
    assert_eq!(fields["teams"], JsonData::Array(vec![]));
    assert_eq!(fields["user_alias"], JsonData::String("Alias".to_owned()));
    assert_eq!(
        fields["model_max_budget"],
        serde_json::from_str::<JsonData>(r#"{"model":{"max_budget":2}}"#).unwrap()
    );
    assert_ne!(fields["created_at"], JsonData::Null);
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
