use betterlite_config::credentials::CredentialItem;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::vector_store_registry::store::VectorStoreCredentials;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object;
use thiserror::Error;

use crate::key_persistence::json::decision_from;

// The configured credential_list, every value type kept secret until a request names one
pub(crate) struct ConfigCredentials(pub(super) Vec<CredentialItem>);

impl ConfigCredentials {
    // load_credentials_from_list over the request: the named credential fills only the fields the caller left unset
    #[rustfmt::skip]
    pub(crate) fn fill_missing(&self, data: &mut Object) -> Result<Option<String>, CredentialFieldError> {
        let name = match data.get("litellm_credential_name") {
            None | Some(JsonValue::Null) => return Ok(None),
            Some(JsonValue::String(name)) => name.clone(),
            Some(JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Array(_) | JsonValue::Object(_)) => {
                return Err(CredentialFieldError::NameType);
            }
        };
        let Some(item) = self.0.iter().find(|item| item.credential_name == name) else { return Ok(Some(name)); };
        for (key, value) in &item.credential_values.0 {
            if !credential_field_supported(key) {
                return Err(CredentialFieldError::Unsupported { field: key.clone() });
            }
            if !data.contains_key(key) { data.insert(key.clone(), credential_json(value.expose_json())); }
        }
        Ok(None)
    }
}

#[derive(Debug, Error)]
pub(crate) enum CredentialFieldError {
    #[error("the litellm_credential_name value must be a string")]
    NameType,
    #[error("unsupported vector store credential field: {field}")]
    Unsupported { field: String },
}

fn credential_field_supported(field: &str) -> bool {
    matches!(
        field,
        "api_key"
            | "api_base"
            | "api_version"
            | "organization"
            | "organization_id"
            | "organization_name"
            | "custom_llm_provider"
            | "ssl_verify"
            | "timeout"
            | "request_timeout"
            | "extra_headers"
            | "mock_response"
            | "mock_tool_calls"
            | "name"
            | "file_ids"
            | "expires_after"
            | "metadata"
            | "chunking_strategy"
            | "attributes"
            | "max_num_results"
            | "filters"
            | "ranking_options"
            | "rewrite_query"
            | "vector_store_id"
            | "query"
            | "user"
            | "tags"
    )
}

#[rustfmt::skip]
fn credential_json(value: JsonData) -> JsonValue {
    match value {
        JsonData::String(text) => JsonValue::String(text), JsonData::Null => JsonValue::Null,
        JsonData::Bool(flag) => JsonValue::Bool(flag), JsonData::Number(number) => JsonValue::Number(number),
        JsonData::Array(items) => JsonValue::Array(items.into_iter().map(credential_json).collect()),
        JsonData::Object(fields) => JsonValue::Object(fields.into_iter().map(|(key, item)| (key, credential_json(item))).collect()),
    }
}

impl VectorStoreCredentials for ConfigCredentials {
    fn credential_values(&self, credential_name: &str) -> JsonObject {
        self.0
            .iter()
            .find(|item| item.credential_name == credential_name)
            .map_or_else(JsonObject::new, |item| {
                item.credential_values
                    .0
                    .iter()
                    .map(|(key, value)| (key.clone(), decision_from(&value.expose_json())))
                    .collect()
            })
    }
}
