use betterlite_config::sections::guardrail_params::opaque::OpaqueParams;
use betterlite_config::types::LoadedDocument;
use betterlite_pyhost::json_values::{JsonObject, JsonValue};
use betterlite_reporting::safe_proxy_config::ConfigValue;
use betterlite_server_guardrails::guardrails::admin_reads::state::{
    ConfigGuardrail, ConfigGuardrails,
};
use serde::Deserialize;

pub(super) struct FileGuardrails(Vec<ConfigGuardrail>);

impl ConfigGuardrails for FileGuardrails {
    fn guardrails(&self) -> Vec<ConfigGuardrail> {
        self.0.clone()
    }
}

#[derive(Deserialize)]
struct Entry {
    guardrail_id: Option<String>,
    guardrail_name: String,
    litellm_params: Option<JsonObject>,
    guardrail_info: Option<OpaqueParams>,
}

impl From<&LoadedDocument> for FileGuardrails {
    fn from(document: &LoadedDocument) -> Self {
        // The live registry adds ids and omits rejected entries. The v1 list shows the file as written.
        let Some(ConfigValue::List(items)) = document.values.get("guardrails") else {
            return Self(Vec::new());
        };
        let mut guardrails = Vec::with_capacity(items.len());
        for (index, item) in items.iter().enumerate() {
            match serde_json::from_value::<Entry>(parameter(item)) {
                Ok(entry) => guardrails.push(ConfigGuardrail {
                    guardrail_id: entry.guardrail_id,
                    guardrail_name: entry.guardrail_name,
                    litellm_params: entry.litellm_params,
                    guardrail_info: entry.guardrail_info,
                }),
                Err(_error) => tracing::error!(index, "invalid guardrail in the loaded document"),
            }
        }
        Self(guardrails)
    }
}

fn parameter(value: &ConfigValue) -> JsonValue {
    match value {
        ConfigValue::Object(map) => map
            .iter()
            .map(|(key, entry)| (key.clone(), parameter(entry)))
            .collect(),
        ConfigValue::List(list) => list.iter().map(parameter).collect(),
        ConfigValue::Number(number) => JsonValue::Number(number.clone()),
        ConfigValue::Text(text) => JsonValue::String(text.clone()),
        ConfigValue::Bool(flag) => JsonValue::Bool(*flag),
        ConfigValue::Null => JsonValue::Null,
    }
}
