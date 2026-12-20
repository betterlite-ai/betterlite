use std::collections::BTreeMap;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::environment::resolve_params;
use betterlite_config::sections::guardrail_params::error::GuardrailParamsError;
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

#[derive(Debug, thiserror::Error)]
enum EntryError {
    #[error(transparent)]
    Environment(#[from] GuardrailParamsError),
    #[error(transparent)]
    Document(#[from] serde_json::Error),
}

impl Entry {
    fn resolve(
        item: &ConfigValue,
        environment: &BTreeMap<String, String>,
    ) -> Result<Self, EntryError> {
        let OpaqueParams(mut fields) = serde_json::from_value(parameter(item))?;
        // Resolve parameters separately so typed variables use their field parsers and each reference is read once.
        let params = fields.remove("litellm_params");
        let mut resolved = resolve_params(fields, environment)?;
        if let Some(value) = params {
            let parameters = if let GuardrailValue::Object(map) = value {
                GuardrailValue::Object(resolve_params(map, environment)?)
            } else {
                value
            };
            resolved.insert("litellm_params".to_owned(), parameters);
        }
        serde_json::from_value(serde_json::to_value(resolved)?).map_err(EntryError::from)
    }
}

impl FileGuardrails {
    pub(super) fn load(document: &LoadedDocument, environment: &BTreeMap<String, String>) -> Self {
        // The live registry adds ids and omits rejected entries. The v1 list reads the resolved file instead.
        let Some(ConfigValue::List(items)) = document.values.get("guardrails") else {
            return Self(Vec::new());
        };
        let mut guardrails = Vec::with_capacity(items.len());
        for (index, item) in items.iter().enumerate() {
            match Entry::resolve(item, environment) {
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
