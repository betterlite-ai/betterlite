use betterlite_policy::pipeline::json_value::JsonValue;
use betterlite_policy::records::JsonObject;

pub const SEED_START: &str = "2026-02-01T00:00:00Z";
pub const SEED_NOW: &str = "2026-03-01T10:00:00Z";

#[must_use]
pub fn version_row(
    policy_id: &str,
    policy_name: &str,
    version_number: i32,
    version_status: &str,
    is_latest: bool,
) -> JsonObject {
    JsonObject::from([
        (String::from("policy_id"), text(policy_id)),
        (String::from("policy_name"), text(policy_name)),
        (
            String::from("version_number"),
            JsonValue::Number(serde_json::Number::from(version_number)),
        ),
        (String::from("version_status"), text(version_status)),
        (String::from("is_latest"), JsonValue::Bool(is_latest)),
        (String::from("inherit"), text("base-model")),
        (String::from("description"), text("the base policy")),
        (String::from("guardrails_add"), list(&["guard-a"])),
        (String::from("guardrails_remove"), list(&["guard-b"])),
        (
            String::from("condition"),
            JsonValue::Object(JsonObject::from([(String::from("model"), text("gpt-4"))])),
        ),
        (String::from("created_at"), text(SEED_START)),
        (String::from("updated_at"), text(SEED_START)),
    ])
}

fn text(value: &str) -> JsonValue {
    JsonValue::String(value.to_owned())
}

fn list(values: &[&str]) -> JsonValue {
    let mut items = Vec::new();
    for value in values {
        items.push(text(value));
    }
    JsonValue::Array(items)
}
