use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::batch_records::LiteLLMBatchCreateRequest;
use betterlite_openai::batches::records::BatchObject;
use chrono::{DateTime, Utc};
use secrecy::{ExposeSecret as _, SecretString};
use serde::Deserialize;

// One batch-route call: the request data, the stored row pair, the managed-file credentials and the provider create data
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum BatchRouteSupportInput {
    RequestTags {
        data: JsonObject,
    },
    LitellmMetadataOf {
        data: JsonObject,
    },
    ExecutedBatchRunner,
    BatchFromDatabase {
        call: Box<StoredBatchCall>,
    },
    InputFileMustBeManaged {
        model: String,
        credentials: BatchCredentials,
    },
    OpenaiFallback {
        call: FallbackCall,
    },
    ResolveInputFileStorageUrl {
        input_file_id: String,
    },
    CreateProviderBatch {
        call: Box<CreateProviderBatchCall>,
    },
}

// the deployment credentials a managed-file decision reads; a deployment map's other keys are not read here
#[derive(Debug, Clone, Deserialize)]
pub struct BatchCredentials {
    pub model: Option<String>,
    pub custom_llm_provider: Option<String>,
    pub api_base: Option<String>,
    pub api_key: Option<SecretString>,
}

impl BatchCredentials {
    // the mapping the resolution dependency reads; the one place the key leaves SecretString
    #[must_use]
    pub fn to_values(&self) -> JsonObject {
        let mut values = JsonObject::new();
        if let Some(model) = &self.model {
            values.insert("model".to_owned(), Json::Text(model.clone()));
        }
        if let Some(provider) = &self.custom_llm_provider {
            values.insert(
                "custom_llm_provider".to_owned(),
                Json::Text(provider.clone()),
            );
        }
        if let Some(api_base) = &self.api_base {
            values.insert("api_base".to_owned(), Json::Text(api_base.clone()));
        }
        if let Some(api_key) = &self.api_key {
            values.insert(
                "api_key".to_owned(),
                Json::Text(api_key.expose_secret().to_owned()),
            );
        }
        values
    }
}

// _batch_from_database's inputs: the row get_batch_from_database returned, the batch it returned and the route's flags
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredBatchCall {
    pub executed_batch: bool,
    pub router_present: bool,
    pub row: Option<StoredBatchRow>,
    pub batch: Option<BatchObject>,
}

// only the row's last touch is read here; the row itself passes through unchanged
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredBatchRow {
    pub updated_at: Option<DateTime<Utc>>,
}

// _raise_not_found_when_openai_fallback_unservable's inputs: the named provider, the request key and the message to raise
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FallbackCall {
    pub requested_provider: Option<String>,
    pub api_key: Option<SecretString>,
    pub not_found_message: String,
}

// _create_provider_batch_for_managed_file's inputs: the create data the route built and the two ids it keeps on the answer
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateProviderBatchCall {
    pub create_batch_data: LiteLLMBatchCreateRequest,
    pub input_file_id: String,
    pub unified_file_id: String,
}
