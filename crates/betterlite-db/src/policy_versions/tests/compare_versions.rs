use std::collections::BTreeMap;

use betterlite_policy::pipeline::json_value::JsonValue;
use betterlite_policy::records::JsonObject;

use super::support::{Case, condition, row};

fn diff(version_a: JsonValue, version_b: JsonValue) -> JsonObject {
    JsonObject::from([
        (String::from("version_a"), version_a),
        (String::from("version_b"), version_b),
    ])
}

fn text(value: &str) -> JsonValue {
    JsonValue::String(String::from(value))
}

fn array(values: &[&str]) -> JsonValue {
    JsonValue::Array(values.iter().copied().map(text).collect())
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

fn changed_row() -> JsonObject {
    let mut changed = row("v2", "shared", 2, "draft", false);
    changed.insert(String::from("inherit"), text("other-model"));
    changed.insert(String::from("description"), text("the other policy"));
    changed.insert(String::from("guardrails_add"), array(&["guard-c"]));
    changed.insert(String::from("guardrails_remove"), array(&["guard-d"]));
    changed.insert(
        String::from("condition"),
        JsonValue::Object(condition("gpt-4o")),
    );
    changed.insert(String::from("pipeline"), JsonValue::Object(pipeline()));
    changed
}

fn assert_text_diffs(diffs: &BTreeMap<String, JsonObject>) {
    assert_eq!(
        diffs.get("inherit"),
        Some(&diff(text("base-model"), text("other-model")))
    );
    assert_eq!(
        diffs.get("description"),
        Some(&diff(text("the base policy"), text("the other policy")))
    );
}

fn assert_guardrail_diffs(diffs: &BTreeMap<String, JsonObject>) {
    assert_eq!(
        diffs.get("guardrails_add"),
        Some(&diff(array(&["guard-a"]), array(&["guard-c"])))
    );
    assert_eq!(
        diffs.get("guardrails_remove"),
        Some(&diff(array(&["guard-b"]), array(&["guard-d"])))
    );
}

fn assert_object_diffs(diffs: &BTreeMap<String, JsonObject>) {
    assert_eq!(
        diffs.get("condition"),
        Some(&diff(
            JsonValue::Object(condition("gpt-4")),
            JsonValue::Object(condition("gpt-4o")),
        ))
    );
    assert_eq!(
        diffs.get("pipeline"),
        Some(&diff(JsonValue::Null, JsonValue::Object(pipeline())))
    );
}

#[tokio::test]
async fn compare_reports_each_differing_content_field() {
    let case = Case::start().await;
    case.insert(row("v1", "shared", 1, "production", true))
        .await;
    case.insert(changed_row()).await;

    let response = case
        .service()
        .compare_versions("v1", "v2")
        .await
        .expect("the versions compare");

    assert_eq!(response.version_a.policy_id, "v1");
    assert_eq!(response.version_b.policy_id, "v2");
    assert_eq!(response.field_diffs.len(), 6);
    assert_text_diffs(&response.field_diffs);
    assert_guardrail_diffs(&response.field_diffs);
    assert_object_diffs(&response.field_diffs);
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
