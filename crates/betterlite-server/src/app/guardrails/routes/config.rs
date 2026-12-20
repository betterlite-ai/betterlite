use std::collections::BTreeMap;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::environment::resolve_params;
use betterlite_config::sections::guardrail_params::error::GuardrailParamsError;
use betterlite_config::sections::guardrail_params::opaque::OpaqueParams;
use betterlite_config::types::LoadedDocument;
use betterlite_pyhost::json_values::JsonObject;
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
    #[error("expected a guardrail mapping")]
    ExpectedMapping,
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
        let GuardrailValue::Object(mut fields) = guardrail_value(item)? else {
            return Err(EntryError::ExpectedMapping);
        };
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

// Build the resolver's typed tree directly, without allocating an intermediate JSON document.
fn guardrail_value(value: &ConfigValue) -> Result<GuardrailValue, EntryError> {
    match value {
        ConfigValue::Object(map) => {
            let mut fields = BTreeMap::new();
            for (key, entry) in map {
                fields.insert(key.clone(), guardrail_value(entry)?);
            }
            Ok(GuardrailValue::Object(fields))
        }
        ConfigValue::List(items) => items
            .iter()
            .map(guardrail_value)
            .collect::<Result<_, _>>()
            .map(GuardrailValue::Array),
        ConfigValue::Number(number) => {
            GuardrailValue::deserialize(number).map_err(EntryError::from)
        }
        ConfigValue::Text(text) => Ok(GuardrailValue::Text(text.clone())),
        ConfigValue::Bool(flag) => Ok(GuardrailValue::Boolean(*flag)),
        ConfigValue::Null => Ok(GuardrailValue::Null),
    }
}
