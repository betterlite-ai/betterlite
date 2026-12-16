#![cfg(test)]

use super::fields::{Fields, NewUserResponse, request_fields, response_fields};
use crate::proxy_request_contracts::user::NewUserRequest;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::key_fields::decode::decode_key_request;
use std::sync::Mutex;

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
    NewUserRequest::from_value(&password).unwrap_err();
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
    response_fields(input.object().unwrap(), None).unwrap_err();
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
    let harness = Harness {
        calls: Mutex::new(Vec::new()),
        sent: Mutex::new(Fields::new()),
        fail_generation: false,
        null_token: false,
        duplicate,
    };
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
    let harness = Harness {
        calls: Mutex::new(Vec::new()),
        sent: Mutex::new(Fields::new()),
        fail_generation: true,
        null_token: false,
        duplicate: None,
    };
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
    drop(sent);
}

#[tokio::test]
async fn response_validation_before_scheduled_user_hook() {
    let harness = Harness {
        calls: Mutex::new(Vec::new()),
        sent: Mutex::new(Fields::new()),
        fail_generation: false,
        null_token: true,
        duplicate: None,
    };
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

#[tokio::test]
async fn password_removed_and_orgs_not_forwarded() {
    let harness = Harness::default();
    let _response = harness.run(r#"{"user_id":"requested","user_email":"user@example.com","password":null,"organizations":[],"teams":[]}"#, Some(UserRole::ProxyAdmin), true).await.unwrap();
    let fields = harness.sent.lock().unwrap();
    assert!(!fields.contains_key("password"));
    assert!(!fields.contains_key("organizations"));
    assert!(!fields.contains_key("auto_create_key"));
    drop(fields);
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
