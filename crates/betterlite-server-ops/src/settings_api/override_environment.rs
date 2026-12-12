use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object;
use betterlite_server_management::config_override_support::{
    environment::EnvironmentSnapshot, models::OverrideKind,
};

// LiteLLM's _get_current_env_values: every mapped field, present or null, from the effective environment.
pub(crate) fn snapshot_mapping(kind: OverrideKind, snapshot: &EnvironmentSnapshot) -> Object {
    kind.fields()
        .iter()
        .map(|field| {
            let value = snapshot
                .values
                .get(field.env_var)
                .cloned()
                .map_or(JsonValue::Null, JsonValue::String);
            (field.name.to_owned(), value)
        })
        .collect()
}
