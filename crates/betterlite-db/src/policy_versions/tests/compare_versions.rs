use betterlite_policy::pipeline::json_value::JsonValue;
use betterlite_policy::records::JsonObject;

use super::support::{Case, condition, row};

fn diff(version_a: JsonValue, version_b: JsonValue) -> JsonObject {
    JsonObject::from([
        (String::from("version_a"), version_a),
        (String::from("version_b"), version_b),
    ])
}

fn pipeline() -> JsonObject {
    JsonObject::from([
        (
            String::from("mode"),
            JsonValue::String(String::from("pre_call")),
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
async fn compare_reports_each_differing_content_field() {
    let case = Case::start().await;
    case.insert(row("v1", "shared", 1, "production", true))
        .await;
    let mut changed = row("v2", "shared", 2, "draft", false);
    changed.insert(
        String::from("inherit"),
        JsonValue::String(String::from("other-model")),
    );
    changed.insert(
        String::from("description"),
        JsonValue::String(String::from("the other policy")),
    );
    changed.insert(
        String::from("guardrails_add"),
        JsonValue::Array(vec![JsonValue::String(String::from("guard-c"))]),
    );
    changed.insert(
        String::from("guardrails_remove"),
        JsonValue::Array(vec![JsonValue::String(String::from("guard-d"))]),
    );
    changed.insert(
        String::from("condition"),
        JsonValue::Object(condition("gpt-4o")),
    );
    changed.insert(String::from("pipeline"), JsonValue::Object(pipeline()));
    case.insert(changed).await;

    let response = case
        .service()
        .compare_versions("v1", "v2")
        .await
        .expect("the versions compare");

    assert_eq!(response.version_a.policy_id, "v1");
    assert_eq!(response.version_b.policy_id, "v2");
    assert_eq!(response.field_diffs.len(), 6);
    assert_eq!(
        response.field_diffs.get("inherit"),
        Some(&diff(
            JsonValue::String(String::from("base-model")),
            JsonValue::String(String::from("other-model")),
        ))
    );
    assert_eq!(
        response.field_diffs.get("description"),
        Some(&diff(
            JsonValue::String(String::from("the base policy")),
            JsonValue::String(String::from("the other policy")),
        ))
    );
    assert_eq!(
        response.field_diffs.get("guardrails_add"),
        Some(&diff(
            JsonValue::Array(vec![JsonValue::String(String::from("guard-a"))]),
            JsonValue::Array(vec![JsonValue::String(String::from("guard-c"))]),
        ))
    );
    assert_eq!(
        response.field_diffs.get("guardrails_remove"),
        Some(&diff(
            JsonValue::Array(vec![JsonValue::String(String::from("guard-b"))]),
            JsonValue::Array(vec![JsonValue::String(String::from("guard-d"))]),
        ))
    );
    assert_eq!(
        response.field_diffs.get("condition"),
        Some(&diff(
            JsonValue::Object(condition("gpt-4")),
            JsonValue::Object(condition("gpt-4o")),
        ))
    );
    assert_eq!(
        response.field_diffs.get("pipeline"),
        Some(&diff(JsonValue::Null, JsonValue::Object(pipeline())))
    );
    case.close().await;
}

#[tokio::test]
async fn compare_ignores_metadata_and_equal_guardrails() {
    let case = Case::start().await;
    case.insert(row("v1", "shared", 1, "production", true))
        .await;
    case.insert(row("v2", "shared", 2, "draft", false)).await;

    let response = case
        .service()
        .compare_versions("v1", "v2")
        .await
        .expect("the versions compare");

    assert_eq!(response.version_a.version_status, "production");
    assert_eq!(response.version_b.version_status, "draft");
    assert_eq!(response.version_a.version_number, 1);
    assert_eq!(response.version_b.version_number, 2);
    assert!(response.field_diffs.is_empty());
    case.close().await;
}

#[tokio::test]
async fn compare_keeps_the_guardrail_list_order() {
    let case = Case::start().await;
    case.insert(row("v1", "shared", 1, "production", true))
        .await;
    let mut reordered = row("v2", "shared", 2, "draft", false);
    reordered.insert(
        String::from("guardrails_add"),
        JsonValue::Array(vec![
            JsonValue::String(String::from("guard-b")),
            JsonValue::String(String::from("guard-a")),
        ]),
    );
    case.insert(reordered).await;

    let response = case
        .service()
        .compare_versions("v1", "v2")
        .await
        .expect("the versions compare");

    assert_eq!(response.field_diffs.len(), 1);
    assert_eq!(
        response.field_diffs.get("guardrails_add"),
        Some(&diff(
            JsonValue::Array(vec![JsonValue::String(String::from("guard-a"))]),
            JsonValue::Array(vec![
                JsonValue::String(String::from("guard-b")),
                JsonValue::String(String::from("guard-a")),
            ]),
        ))
    );
    case.close().await;
}

#[tokio::test]
async fn compare_reports_a_missing_first_version() {
    let case = Case::start().await;
    case.insert(row("v2", "shared", 2, "draft", false)).await;

    let error = case
        .service()
        .compare_versions("absent", "v2")
        .await
        .expect_err("the first version is gone");

    assert_eq!(
        error.to_string(),
        "Error comparing versions: Policy absent not found"
    );
    case.close().await;
}

#[tokio::test]
async fn compare_reports_a_missing_second_version() {
    let case = Case::start().await;
    case.insert(row("v1", "shared", 1, "production", true))
        .await;

    let error = case
        .service()
        .compare_versions("v1", "absent")
        .await
        .expect_err("the second version is gone");

    assert_eq!(
        error.to_string(),
        "Error comparing versions: Policy absent not found"
    );
    case.close().await;
}

#[tokio::test]
async fn compare_names_the_first_missing_version() {
    let case = Case::start().await;

    let error = case
        .service()
        .compare_versions("first", "second")
        .await
        .expect_err("both versions are gone");

    assert_eq!(
        error.to_string(),
        "Error comparing versions: Policy first not found"
    );
    case.close().await;
}
