use betterlite_policy::pipeline::json_value::JsonValue;
use betterlite_policy::records::JsonObject;
use betterlite_policy::registry::PolicySource;

use super::support::{Case, condition, fixed_now, row};

fn pipeline() -> JsonObject {
    JsonObject::from([
        (
            String::from("mode"),
            JsonValue::String(String::from("post_call")),
        ),
        (
            String::from("steps"),
            JsonValue::Array(vec![JsonValue::Object(JsonObject::from([(
                String::from("guardrail"),
                JsonValue::String(String::from("guard-x")),
            )]))]),
        ),
    ])
}

#[tokio::test]
async fn create_clones_the_production_version_into_a_draft() {
    let case = Case::start().await;
    case.insert(row("v1", "shared", 1, "production", true))
        .await;

    let created = case
        .service()
        .create_new_version("shared", None, Some("alice"))
        .await
        .expect("the draft is created");

    assert!(!created.policy_id.is_empty());
    assert_ne!(created.policy_id, "v1");
    assert_eq!(created.policy_name, "shared");
    assert_eq!(created.version_number, 2);
    assert_eq!(created.version_status, "draft");
    assert_eq!(created.parent_version_id.as_deref(), Some("v1"));
    assert!(created.is_latest);
    assert_eq!(created.published_at, None);
    assert_eq!(created.production_at, None);
    assert_eq!(created.inherit.as_deref(), Some("base-model"));
    assert_eq!(created.description.as_deref(), Some("the base policy"));
    assert_eq!(created.guardrails_add, ["guard-a"]);
    assert_eq!(created.guardrails_remove, ["guard-b"]);
    assert_eq!(created.condition, Some(condition("gpt-4")));
    assert_eq!(created.pipeline, None);
    assert_eq!(created.created_at, Some(fixed_now()));
    assert_eq!(created.updated_at, Some(fixed_now()));
    assert_eq!(created.created_by.as_deref(), Some("alice"));
    assert_eq!(created.updated_by.as_deref(), Some("alice"));
    assert_eq!(created.definition_location, PolicySource::Db);

    let stored = case.row(&created.policy_id).await;
    assert_eq!(stored.parent_version_id.as_deref(), Some("v1"));
    assert_eq!(stored.condition, Some(condition("gpt-4")));
    case.close().await;
}

#[tokio::test]
async fn create_moves_is_latest_to_the_new_draft() {
    let case = Case::start().await;
    case.insert(row("v1", "shared", 1, "production", false))
        .await;
    case.insert(row("v2", "shared", 2, "published", true)).await;

    let created = case
        .service()
        .create_new_version("shared", None, Some("alice"))
        .await
        .expect("the draft is created");

    let rows = case.rows("shared").await;
    let latest: Vec<bool> = rows
        .iter()
        .map(|stored| stored.is_latest.unwrap_or_default())
        .collect();
    assert_eq!(latest, [true, false, false]);
    let newest = rows.first().expect("the newest version");
    assert_eq!(newest.policy_id, created.policy_id);
    case.close().await;
}

#[tokio::test]
async fn create_uses_the_next_number_after_the_highest_row() {
    let case = Case::start().await;
    case.insert(row("v1", "shared", 1, "production", false))
        .await;
    case.insert(row("v2", "shared", 2, "published", false))
        .await;
    case.insert(row("v3", "shared", 3, "draft", true)).await;

    let created = case
        .service()
        .create_new_version("shared", Some("v1"), Some("alice"))
        .await
        .expect("the draft is created");

    assert_eq!(created.version_number, 4);
    assert_eq!(created.parent_version_id.as_deref(), Some("v1"));
    case.close().await;
}

#[tokio::test]
async fn create_from_an_explicit_source_needs_no_production_row() {
    let case = Case::start().await;
    case.insert(row("v1", "shared", 1, "published", false))
        .await;
    case.insert(row("v2", "shared", 2, "draft", true)).await;

    let created = case
        .service()
        .create_new_version("shared", Some("v1"), Some("alice"))
        .await
        .expect("the draft is created");

    assert_eq!(created.parent_version_id.as_deref(), Some("v1"));
    assert_eq!(created.version_number, 3);
    case.close().await;
}

#[tokio::test]
async fn create_reports_a_missing_source() {
    let case = Case::start().await;

    let error = case
        .service()
        .create_new_version("shared", Some("missing"), Some("alice"))
        .await
        .expect_err("the source is gone");

    assert_eq!(
        error.to_string(),
        "Error creating new version: Source policy missing not found"
    );
    case.close().await;
}

#[tokio::test]
async fn create_reports_a_source_of_another_name() {
    let case = Case::start().await;
    case.insert(row("other", "other", 1, "production", true))
        .await;

    let error = case
        .service()
        .create_new_version("shared", Some("other"), Some("alice"))
        .await
        .expect_err("the source names another policy");

    assert_eq!(
        error.to_string(),
        "Error creating new version: Source policy name 'other' does not match 'shared'"
    );
    case.close().await;
}

#[tokio::test]
async fn create_reports_a_name_without_a_production_row() {
    let case = Case::start().await;
    case.insert(row("d1", "shared", 1, "draft", true)).await;

    let error = case
        .service()
        .create_new_version("shared", None, Some("alice"))
        .await
        .expect_err("the name has no production row");

    assert_eq!(
        error.to_string(),
        "Error creating new version: No production version found for policy 'shared'"
    );
    case.close().await;
}

#[tokio::test]
async fn create_copies_the_condition_and_the_pipeline_when_present() {
    let case = Case::start().await;
    let mut source = row("v1", "shared", 1, "production", true);
    source.insert(
        String::from("condition"),
        JsonValue::Object(JsonObject::from([(
            String::from("model"),
            JsonValue::Array(vec![
                JsonValue::String(String::from("gpt-4o")),
                JsonValue::String(String::from("gpt-4")),
            ]),
        )])),
    );
    source.insert(String::from("pipeline"), JsonValue::Object(pipeline()));
    case.insert(source).await;

    let created = case
        .service()
        .create_new_version("shared", None, Some("alice"))
        .await
        .expect("the draft is created");

    assert_eq!(created.condition, Some(source_condition()));
    assert_eq!(created.pipeline, Some(pipeline()));
    case.close().await;
}

fn source_condition() -> JsonObject {
    JsonObject::from([(
        String::from("model"),
        JsonValue::Array(vec![
            JsonValue::String(String::from("gpt-4o")),
            JsonValue::String(String::from("gpt-4")),
        ]),
    )])
}

#[tokio::test]
async fn create_stores_the_default_condition_when_the_source_has_none() {
    let case = Case::start().await;
    let mut source = row("v1", "shared", 1, "production", true);
    source.insert(String::from("condition"), JsonValue::Null);
    case.insert(source).await;

    let created = case
        .service()
        .create_new_version("shared", None, Some("alice"))
        .await
        .expect("the draft is created");

    assert_eq!(created.condition, Some(JsonObject::new()));
    assert_eq!(created.pipeline, None);
    case.close().await;
}

#[tokio::test]
async fn create_reports_a_database_failure_with_its_prefix() {
    let case = Case::start().await;
    case.drop_policy_table().await;

    let error = case
        .service()
        .create_new_version("shared", None, Some("alice"))
        .await
        .expect_err("the table is gone");

    assert_eq!(
        error.to_string(),
        "Error creating new version: the database statement failed"
    );
    case.close().await;
}
