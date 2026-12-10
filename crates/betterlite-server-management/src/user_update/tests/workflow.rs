use betterlite_db::budget_permission_rows::JsonData;
use rstest::rstest;

use crate::key_patch_fields::Row;
use crate::proxy_request_contracts::ContractError;
use crate::proxy_request_contracts::user::UpdateUserRequest;
use crate::user_update::effects::UserUpdateEffects;
use crate::user_update::error::{UpdateDetail, UserUpdateError};
use crate::user_update::tests::fixtures::{Scripted, Step};

use super::support::{admin, json, postgres_effects, row, run};

fn http_failure(failure: UserUpdateError) -> (u16, UpdateDetail) {
    let UserUpdateError::Http { status, detail } = failure else {
        panic!("expected an HTTPException, found {failure:?}");
    };
    (status, detail)
}

fn deleted_keys(effects: &Scripted) -> Vec<String> {
    effects
        .steps()
        .into_iter()
        .filter_map(|step| match step {
            Step::DeleteKey { key } => Some(key),
            Step::Hash { .. }
            | Step::FindFirst { .. }
            | Step::PrepareMetadata { .. }
            | Step::UpsertPermission { .. }
            | Step::Update { .. }
            | Step::Insert { .. }
            | Step::Revoke { .. }
            | Step::Audit { .. }
            | Step::InvalidateSpend { .. }
            | Step::Evict { .. }
            | Step::EmailMatches { .. }
            | Step::Reread { .. } => None,
        })
        .collect()
}

fn update_count(effects: &Scripted) -> usize {
    effects
        .steps()
        .iter()
        .filter(|step| step.name() == "update")
        .count()
}

#[rstest]
#[case::absent("{}")]
#[case::explicit_null(r#"{"user_id":null,"user_email":null}"#)]
#[tokio::test]
async fn selectors_absent_vs_empty(#[case] body: &str) {
    both_selectors_null_rejected(body);
    empty_selectors_rejected_by_helper().await;
    empty_id_falls_back_to_email().await;
}

fn both_selectors_null_rejected(body: &str) {
    let failure = UpdateUserRequest::from_value(&json(body))
        .expect_err("both selectors null fails the contract");
    let ContractError::Validation { message } = failure else {
        panic!("expected a value error");
    };
    assert_eq!(message, "Either user id or user email must be provided");
}

async fn empty_selectors_rejected_by_helper() {
    let effects = Scripted::connected();
    let helper_failure = run(r#"{"user_id":"","user_email":""}"#, &admin(), &effects)
        .await
        .expect_err("empty selectors reach the helper");
    assert!(matches!(
        helper_failure,
        UserUpdateError::Plain(message)
            if message == "Either user id or user email must be provided"
    ));
    assert!(effects.order().is_empty());
}

async fn empty_id_falls_back_to_email() {
    let fallback = Scripted::connected();
    run(
        r#"{"user_id":"","user_email":"x@example.com"}"#,
        &admin(),
        &fallback,
    )
    .await
    .expect("an empty id falls back to the email selector");
    let selected = first_selector(&fallback).expect("the lookup ran");
    assert_eq!(selected.0, None);
    assert_eq!(selected.1, Some(String::from("x@example.com")));
}

fn first_selector(effects: &Scripted) -> Option<(Option<String>, Option<String>)> {
    effects.steps().into_iter().find_map(|step| match step {
        Step::FindFirst { user_id, email } => Some((user_id, email)),
        Step::Hash { .. }
        | Step::PrepareMetadata { .. }
        | Step::UpsertPermission { .. }
        | Step::Update { .. }
        | Step::Insert { .. }
        | Step::Revoke { .. }
        | Step::Audit { .. }
        | Step::InvalidateSpend { .. }
        | Step::Evict { .. }
        | Step::DeleteKey { .. }
        | Step::EmailMatches { .. }
        | Step::Reread { .. } => None,
    })
}

#[tokio::test]
async fn database_first() {
    let effects = Scripted::default();
    let failure = run(r#"{"user_id":"u-1"}"#, &admin(), &effects)
        .await
        .expect_err("the connection is checked first");
    assert!(matches!(
        failure,
        UserUpdateError::Plain(message) if message == "Not connected to DB!"
    ));
    assert!(effects.order().is_empty());
}

#[tokio::test]
async fn permission_upsert_before_user_write() {
    let mut effects = Scripted::connected();
    effects.rows = vec![row(
        r#"{"user_id":"u-1","object_permission_id":"perm-old"}"#,
    )];
    effects.permission_id = Some(String::from("perm-new"));
    run(
        r#"{"user_id":"u-1","object_permission":{"mcp_servers":["github"]}}"#,
        &admin(),
        &effects,
    )
    .await
    .expect("the permission row is upserted before the user write");

    assert_permission_order(&effects);
    assert_permission_link(&effects);
}

fn assert_permission_order(effects: &Scripted) {
    assert_eq!(
        effects.order(),
        vec![
            "hash",
            "find_first",
            "prepare_metadata",
            "upsert_permission",
            "update",
            "reread",
            "delete_key",
            "delete_key",
            "delete_key",
            "delete_key",
        ]
    );
}

fn assert_permission_link(effects: &Scripted) {
    assert_eq!(
        upsert_existing(effects),
        Some(Some(String::from("perm-old")))
    );

    let values = effects.values().expect("the update payload");
    assert!(!values.contains_key("object_permission"));
    assert_eq!(
        values.get("object_permission_id"),
        Some(&JsonData::String(String::from("perm-new")))
    );
}

fn upsert_existing(effects: &Scripted) -> Option<Option<String>> {
    effects.steps().into_iter().find_map(|step| match step {
        Step::UpsertPermission { existing_id } => Some(existing_id),
        Step::Hash { .. }
        | Step::FindFirst { .. }
        | Step::PrepareMetadata { .. }
        | Step::Update { .. }
        | Step::Insert { .. }
        | Step::Revoke { .. }
        | Step::Audit { .. }
        | Step::InvalidateSpend { .. }
        | Step::Evict { .. }
        | Step::DeleteKey { .. }
        | Step::EmailMatches { .. }
        | Step::Reread { .. } => None,
    })
}

#[rstest]
#[case::null(r#"{"user_id":"u-1","object_permission":null}"#)]
#[case::empty_object(r#"{"user_id":"u-1","object_permission":{}}"#)]
#[tokio::test]
async fn permission_omit_clear_empty_list(#[case] body: &str) {
    assert_omitted_permission_preserved().await;
    assert_cleared_permission_drops_link(body).await;
    assert_listed_empty_model_upserts().await;
}

async fn assert_omitted_permission_preserved() {
    let mut omitted = Scripted::connected();
    omitted.rows = vec![row(r#"{"user_id":"u-1","object_permission_id":"perm-1"}"#)];
    run(r#"{"user_id":"u-1","user_alias":"A"}"#, &admin(), &omitted)
        .await
        .expect("an omitted permission is preserved");
    assert!(!omitted.executed("upsert_permission"));
    let omitted_values = omitted.values().expect("the update payload");
    assert!(!omitted_values.contains_key("object_permission_id"));
    assert!(deleted_keys(&omitted).is_empty());
}

async fn assert_cleared_permission_drops_link(body: &str) {
    let mut cleared = Scripted::connected();
    cleared.rows = vec![row(r#"{"user_id":"u-1","object_permission_id":"perm-1"}"#)];
    run(body, &admin(), &cleared)
        .await
        .expect("an explicit empty grant set clears the link");
    assert!(!cleared.executed("upsert_permission"));
    let cleared_values = cleared.values().expect("the update payload");
    assert_eq!(
        cleared_values.get("object_permission_id"),
        Some(&JsonData::Null)
    );
    assert_eq!(
        deleted_keys(&cleared),
        vec![
            String::from("object_permission_id:perm-1"),
            String::from("user_object_permission_id:u-1"),
            String::from("u-1"),
        ]
    );
}

async fn assert_listed_empty_model_upserts() {
    let mut listed = Scripted::connected();
    listed.rows = vec![row(r#"{"user_id":"u-1","object_permission_id":"perm-1"}"#)];
    listed.permission_id = Some(String::from("perm-2"));
    run(
        r#"{"user_id":"u-1","object_permission":{"mcp_servers":[]}}"#,
        &admin(),
        &listed,
    )
    .await
    .expect("an explicit empty list is not an empty model dump");
    assert!(listed.executed("upsert_permission"));
    let listed_values = listed.values().expect("the update payload");
    assert_eq!(
        listed_values.get("object_permission_id"),
        Some(&JsonData::String(String::from("perm-2")))
    );
    assert_eq!(
        deleted_keys(&listed),
        vec![
            String::from("object_permission_id:perm-1"),
            String::from("object_permission_id:perm-2"),
            String::from("user_object_permission_id:u-1"),
            String::from("u-1"),
        ]
    );
}

#[tokio::test]
async fn id_update_precedence() {
    let mut effects = Scripted::connected();
    effects.rows = vec![
        row(r#"{"user_id":"u-1","user_email":"shared@example.com"}"#),
        row(r#"{"user_id":"u-2","user_email":"shared@example.com"}"#),
    ];
    run(
        r#"{"user_id":"u-1","user_email":"shared@example.com","user_alias":"A"}"#,
        &admin(),
        &effects,
    )
    .await
    .expect("the id branch wins over the email branch");

    assert!(!effects.executed("email_matches"));
    let values = effects.values().expect("the update payload");
    assert_eq!(
        values.get("user_id"),
        Some(&JsonData::String(String::from("u-1")))
    );
    assert_eq!(
        values.get("user_email"),
        Some(&JsonData::String(String::from("shared@example.com")))
    );
}

#[tokio::test]
async fn email_first_match_only() {
    let mut effects = Scripted::connected();
    effects.rows = vec![
        row(r#"{"user_id":"u-1","user_email":"same@example.com"}"#),
        row(r#"{"user_id":"u-2","user_email":"same@example.com"}"#),
    ];
    run(
        r#"{"user_email":"same@example.com","user_alias":"A"}"#,
        &admin(),
        &effects,
    )
    .await
    .expect("only the first match is updated");

    assert!(effects.executed("email_matches"));
    assert_eq!(update_count(&effects), 1);
    let values = effects.values().expect("the update payload");
    assert_eq!(
        values.get("user_id"),
        Some(&JsonData::String(String::from("u-1")))
    );
}

#[tokio::test]
async fn email_missing_insert() {
    let effects = Scripted::connected();
    run(
        r#"{"user_email":"new@example.com","user_alias":"N"}"#,
        &admin(),
        &effects,
    )
    .await
    .expect("a missing email inserts a user");

    assert!(effects.executed("insert"));
    assert!(!effects.executed("update"));
    let values = effects.values().expect("the insert payload");
    let Some(JsonData::String(user_id)) = values.get("user_id") else {
        panic!("the insert carries a generated user id");
    };
    uuid::Uuid::parse_str(user_id).expect("a generated uuid");
    assert_eq!(
        values.get("user_email"),
        Some(&JsonData::String(String::from("new@example.com")))
    );
}

#[tokio::test]
async fn email_race_second_read() {
    let mut effects = Scripted::connected();
    effects.rows = vec![row(r#"{"user_id":"u-1","user_email":"race@example.com"}"#)];
    effects.second_read = Some(Vec::new());
    run(
        r#"{"user_email":"race@example.com","user_alias":"A"}"#,
        &admin(),
        &effects,
    )
    .await
    .expect("the second read's empty result inserts a new user");

    assert!(effects.executed("insert"));
    assert!(!effects.executed("update"));
    let values = effects.values().expect("the insert payload");
    let Some(JsonData::String(user_id)) = values.get("user_id") else {
        panic!("the insert carries a generated user id");
    };
    assert_ne!(user_id, "u-1");
    assert_eq!(
        values.get("user_email"),
        Some(&JsonData::String(String::from("race@example.com")))
    );
}

#[tokio::test]
async fn callback_vars_encrypted() {
    let effects = postgres_effects(None);
    let metadata: JsonData =
        serde_json::from_str(r#"{"logging":[{"callback_vars":{"api_key":"sk-secret"}}]}"#)
            .expect("a metadata document");
    let mut values = Row::new();
    values.insert("metadata".to_owned(), metadata);
    effects
        .prepare_metadata(&Row::new(), &mut values, &Row::new())
        .await
        .expect("B894 encrypts the callback variables");

    let Some(JsonData::Object(fields)) = values.get("metadata") else {
        panic!("the prepared metadata is an object");
    };
    let Some(JsonData::Array(logging)) = fields.get("logging") else {
        panic!("the logging slot survives");
    };
    let Some(JsonData::Object(entry)) = logging.first() else {
        panic!("the logging entry survives");
    };
    let Some(JsonData::Object(vars)) = entry.get("callback_vars") else {
        panic!("the callback variables survive");
    };
    let Some(JsonData::String(sealed)) = vars.get("api_key") else {
        panic!("the api key is sealed");
    };
    assert_ne!(sealed, "sk-secret");
    assert!(sealed.starts_with("litellm_enc:"));
}

#[tokio::test]
async fn metadata_reserved_failure() {
    let mut effects = Scripted::connected();
    effects.metadata_error = Some(UserUpdateError::http(
        400,
        "service_account_id is immutable once set and cannot be changed via update.",
    ));
    let failure = run(
        r#"{"user_id":"u-1","metadata":{"service_account_id":"sa-2"}}"#,
        &admin(),
        &effects,
    )
    .await
    .expect_err("the reserved metadata field is rejected");

    let (status, detail) = http_failure(failure);
    assert_eq!(status, 400);
    assert_eq!(
        detail,
        UpdateDetail::Text(String::from(
            "service_account_id is immutable once set and cannot be changed via update."
        ))
    );
    assert!(!effects.executed("upsert_permission"));
    assert!(!effects.executed("update"));
}
