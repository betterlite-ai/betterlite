#![cfg(test)]

use betterlite_openapi::schema_transforms::tree::{JsonObject, JsonTree};
use rstest::rstest;

use super::generate_key_components;

fn component(name: &str) -> JsonObject {
    generate_key_components()
        .into_iter()
        .find(|(found, _)| *found == name)
        .map(|(_, schema)| schema)
        .expect("the component is built")
}

fn properties(name: &str) -> JsonObject {
    let Some(JsonTree::Object(fields)) = component(name).get("properties").cloned() else {
        panic!("{name} has properties");
    };
    fields
}

#[rstest]
#[case::first_base_field(0, "key_alias")]
#[case::last_base_field(28, "object_permission")]
#[case::first_key_field(29, "key")]
#[case::last_key_field(46, "access_group_ids")]
#[case::first_generate_field(47, "soft_budget")]
#[case::last_generate_field(53, "project_id")]
fn the_request_keeps_the_pydantic_field_order(#[case] index: usize, #[case] field: &str) {
    let fields = properties("GenerateKeyRequest");
    assert_eq!(fields.len(), 54);
    assert_eq!(
        fields.get_index(index).map(|(name, _)| name.as_str()),
        Some(field)
    );
}

#[test]
fn the_request_has_no_required_field_and_no_description() {
    let request = component("GenerateKeyRequest");
    let keys: Vec<&str> = request.keys().map(String::as_str).collect();
    assert_eq!(keys, ["properties", "title", "type"]);
}

#[rstest]
#[case::nullable_text(
    "GenerateKeyRequest",
    "key_alias",
    r#"{"anyOf":[{"type":"string"},{"type":"null"}],"default":null,"title":"Key Alias"}"#
)]
#[case::bare_list_default(
    "GenerateKeyRequest",
    "models",
    r#"{"anyOf":[{"items":{},"type":"array"},{"type":"null"}],"default":[],"title":"Models"}"#
)]
#[case::zero_default(
    "GenerateKeyRequest",
    "spend",
    r#"{"anyOf":[{"type":"number"},{"type":"null"}],"default":0,"title":"Spend"}"#
)]
#[case::bare_dict_default(
    "GenerateKeyRequest",
    "metadata",
    r#"{"anyOf":[{"additionalProperties":true,"type":"object"},{"type":"null"}],"default":{},"title":"Metadata"}"#
)]
#[case::model_list(
    "GenerateKeyRequest",
    "budget_limits",
    r##"{"anyOf":[{"items":{"$ref":"#/components/schemas/BudgetLimitEntry"},"type":"array"},{"type":"null"}],"default":null,"title":"Budget Limits"}"##
)]
#[case::model_reference_without_title(
    "GenerateKeyRequest",
    "object_permission",
    r##"{"anyOf":[{"$ref":"#/components/schemas/LiteLLM_ObjectPermissionBase"},{"type":"null"}],"default":null}"##
)]
#[case::positive_int(
    "GenerateKeyRequest",
    "default_estimated_output_tokens",
    r#"{"anyOf":[{"exclusiveMinimum":0,"type":"integer"},{"type":"null"}],"default":null,"title":"Default Estimated Output Tokens"}"#
)]
#[case::literal(
    "GenerateKeyRequest",
    "rpm_limit_type",
    r#"{"anyOf":[{"enum":["guaranteed_throughput","best_effort_throughput","dynamic"],"type":"string"},{"type":"null"}],"default":null,"title":"Rpm Limit Type"}"#
)]
#[case::enum_default(
    "GenerateKeyRequest",
    "key_type",
    r##"{"anyOf":[{"$ref":"#/components/schemas/LiteLLMKeyType"},{"type":"null"}],"default":"default","description":"Type of key that determines default allowed routes."}"##
)]
#[case::false_default(
    "GenerateKeyRequest",
    "auto_rotate",
    r#"{"anyOf":[{"type":"boolean"},{"type":"null"}],"default":false,"description":"Whether this key should be automatically rotated","title":"Auto Rotate"}"#
)]
#[case::typed_dict(
    "GenerateKeyRequest",
    "budget_fallbacks",
    r#"{"anyOf":[{"additionalProperties":{"items":{"type":"string"},"type":"array"},"type":"object"},{"type":"null"}],"default":null,"title":"Budget Fallbacks"}"#
)]
#[case::constrained_keys(
    "UpdateRouterConfig",
    "weights",
    r#"{"anyOf":[{"patternProperties":{"\\S":{"patternProperties":{"\\S":{"minimum":0,"type":"number"}},"propertyNames":{"minLength":1},"type":"object"}},"propertyNames":{"minLength":1},"type":"object"},{"type":"null"}],"default":null,"title":"Weights"}"#
)]
#[case::union_values(
    "UpdateRouterConfig",
    "model_group_alias",
    r#"{"anyOf":[{"additionalProperties":{"anyOf":[{"type":"string"},{"additionalProperties":true,"type":"object"}]},"type":"object"},{"type":"null"}],"default":{},"title":"Model Group Alias"}"#
)]
#[case::bounded_values(
    "RoutingGroup",
    "model_priorities",
    r#"{"anyOf":[{"additionalProperties":{"maximum":9007199254740991,"minimum":1,"type":"integer"},"type":"object"},{"type":"null"}],"default":null,"description":"For priority groups, every model's priority. Lower numbers are tried first; equal numbers share traffic.","title":"Model Priorities"}"#
)]
#[case::python_title(
    "RetryPolicy",
    "BadRequestErrorRetries",
    r#"{"anyOf":[{"type":"integer"},{"type":"null"}],"default":null,"title":"Badrequesterrorretries"}"#
)]
fn a_field_matches_the_pydantic_schema(
    #[case] model: &str,
    #[case] field: &str,
    #[case] expected: &str,
) {
    let fields = properties(model);
    let built = fields.get(field).expect("the field is built");
    assert_eq!(
        serde_json::to_string(built).expect("the field serializes"),
        expected
    );
}

#[rstest]
#[case::enumeration(
    "LiteLLMKeyType",
    r#"{"description":"Enum for key types that determine what routes a key can access","enum":["llm_api","management","read_only","default"],"title":"LiteLLMKeyType","type":"string"}"#
)]
#[case::required_fields(
    "BudgetLimitEntry",
    r#"{"description":"A single budget window with its own limit and independent reset schedule.","properties":{"budget_duration":{"title":"Budget Duration","type":"string"},"max_budget":{"title":"Max Budget","type":"number"},"reset_at":{"anyOf":[{"format":"date-time","type":"string"},{"type":"null"}],"default":null,"title":"Reset At"}},"required":["budget_duration","max_budget"],"title":"BudgetLimitEntry","type":"object"}"#
)]
#[case::literal_list(
    "AllowedVectorStoreIndexItem",
    r#"{"properties":{"index_name":{"title":"Index Name","type":"string"},"index_permissions":{"items":{"enum":["read","write"],"type":"string"},"title":"Index Permissions","type":"array"}},"required":["index_name","index_permissions"],"title":"AllowedVectorStoreIndexItem","type":"object"}"#
)]
fn a_component_matches_the_pydantic_schema(#[case] name: &str, #[case] expected: &str) {
    assert_eq!(
        serde_json::to_string(&component(name)).expect("the component serializes"),
        expected
    );
}

#[test]
fn every_reference_names_another_built_component() {
    let components = generate_key_components();
    let schemas: Vec<&JsonObject> = components.iter().map(|(_, schema)| schema).collect();
    let text = serde_json::to_string(&schemas).expect("the components serialize");
    let mut references: Vec<&str> = text
        .split("\"$ref\":\"#/components/schemas/")
        .skip(1)
        .filter_map(|rest| rest.split('"').next())
        .collect();
    assert_eq!(references.len(), 8);
    references.sort_unstable();
    references.dedup();
    let others: Vec<&str> = components
        .iter()
        .map(|(name, _)| *name)
        .filter(|name| *name != "GenerateKeyRequest")
        .collect();
    assert_eq!(references, others);
}
