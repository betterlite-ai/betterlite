use betterlite_config::sections::settings::JsonValue;

// the five text-encoded archive fields and the four instants compare structurally on both sides
pub fn normalize_archive(value: &mut JsonValue) {
    normalize_value(value, true);
}

pub fn normalize_value(value: &mut JsonValue, encoded_text: bool) {
    match value {
        JsonValue::Object(fields) => {
            for (name, entry) in fields {
                if is_instant(name) && !entry.is_null() {
                    *entry = JsonValue::String(String::from("<timestamp>"));
                    continue;
                }
                let encoded = is_json_encoded(name) && matches!(entry, JsonValue::String(_));
                normalize_value(entry, encoded);
            }
        }
        JsonValue::Array(entries) => {
            for entry in entries {
                normalize_value(entry, false);
            }
        }
        JsonValue::String(text) if encoded_text => {
            let parsed = serde_json::from_str::<JsonValue>(text);
            if let Ok(mut parsed) = parsed {
                normalize_value(&mut parsed, false);
                *value = parsed;
            }
        }
        JsonValue::String(_) => {}
        JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) => {}
    }
}

fn is_instant(name: &str) -> bool {
    matches!(
        name,
        "created_at" | "updated_at" | "deleted_at" | "budget_reset_at"
    )
}

fn is_json_encoded(name: &str) -> bool {
    matches!(
        name,
        "members_with_roles"
            | "metadata"
            | "model_spend"
            | "model_max_budget"
            | "router_settings"
            | "before_value"
    )
}
