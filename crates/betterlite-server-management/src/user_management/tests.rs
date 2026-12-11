#![cfg(test)]

use super::fields::{request_fields, response_fields};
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
    assert!(!response.contains_key("token_id"));
    assert!(!response.contains_key("token"));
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
