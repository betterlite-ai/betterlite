use betterlite_config::credentials::CredentialItem;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::vector_store_registry::store::VectorStoreCredentials;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object;
use thiserror::Error;

use crate::key_persistence::json::decision_from;

// The configured credential_list, every value type kept secret until a request names one
pub(crate) struct ConfigCredentials(pub(super) Vec<CredentialItem>);

impl ConfigCredentials {
    // load_credentials_from_list over the request: the named credential fills only the fields the caller left unset
    pub(crate) fn fill_missing(
        &self,
        data: &mut Object,
    ) -> Result<Option<String>, CredentialFieldError> {
        let name = match data.get("litellm_credential_name") {
            None | Some(JsonValue::Null) => return Ok(None),
            Some(JsonValue::String(name)) => name.clone(),
            Some(
                JsonValue::Bool(_)
                | JsonValue::Number(_)
                | JsonValue::Array(_)
                | JsonValue::Object(_),
            ) => {
                return Err(CredentialFieldError::NameType);
            }
        };
        let Some(item) = self.0.iter().find(|item| item.credential_name == name) else {
            return Ok(Some(name));
        };
        for (key, value) in &item.credential_values.0 {
            if !CREDENTIAL_FIELDS.contains(&key.as_str()) {
                return Err(CredentialFieldError::Unsupported { field: key.clone() });
            }
            if data.contains_key(key) {
                continue;
            }
            let field = serde_json::to_value(value.expose_json()).map_err(|source| {
                CredentialFieldError::Invalid {
                    field: key.clone(),
                    source,
                }
            })?;
            data.insert(key.clone(), field);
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
    #[error("invalid vector store credential field: {field}")]
    Invalid {
        field: String,
        source: serde_json::Error,
    },
}

#[rustfmt::skip]
const CREDENTIAL_FIELDS: &[&str] = &[
    "api_key", "api_base", "api_version", "organization", "organization_id", "organization_name",
    "custom_llm_provider", "ssl_verify", "timeout", "request_timeout", "extra_headers",
    "mock_response", "mock_tool_calls", "name", "file_ids", "expires_after", "metadata",
    "chunking_strategy", "attributes", "max_num_results", "filters", "ranking_options",
    "rewrite_query", "vector_store_id", "query", "user", "tags",
    "vertex_credentials", "vertex_project", "vertex_location",
    "vertex_ai_credentials", "vertex_ai_project", "vertex_ai_location",
];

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
