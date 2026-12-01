use axum::Json;
use betterlite_auth::auth_model_lists::providers::provider_list;
use betterlite_core::environment_validation::provider_fields::{
    ProviderFieldSet, get_provider_fields,
};
use betterlite_foundry::chat::fields::{
    ProviderField as AzureAiField, required_params as azure_ai_required_params,
};
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_provider::databricks_chat::request::{
    ProviderField as DatabricksField, get_required_params as databricks_required_params,
};
use betterlite_provider::ollama_generate::config::{
    ProviderField as OllamaField, REQUIRED_PARAMS as OLLAMA_REQUIRED_PARAMS,
};

use super::error::AdminSettingsError;
use super::records::{ProviderField, ProviderInfo};
use super::{Auth, caller};

// GET /model/settings: the provider list litellm.provider_list holds, each with the fields its config needs
pub(super) async fn model_settings(
    auth: Auth,
) -> Result<Json<Vec<ProviderInfo>>, AdminSettingsError> {
    caller(auth)?;
    let providers: Vec<ProviderInfo> = provider_list().into_iter().map(provider_info).collect();
    Ok(Json(providers))
}

fn provider_info(provider: ProviderId) -> ProviderInfo {
    ProviderInfo {
        name: <&str>::from(provider).to_owned(),
        fields: provider_fields(provider),
    }
}

// litellm.get_provider_fields: only databricks, ollama and azure_ai declare any, and each list sits in its provider crate
fn provider_fields(provider: ProviderId) -> Vec<ProviderField> {
    match get_provider_fields(<&str>::from(provider)) {
        Some(ProviderFieldSet::Databricks) => databricks_required_params()
            .into_iter()
            .map(ProviderField::from)
            .collect(),
        Some(ProviderFieldSet::Ollama) => OLLAMA_REQUIRED_PARAMS
            .into_iter()
            .map(ProviderField::from)
            .collect(),
        Some(ProviderFieldSet::AzureAi) => azure_ai_required_params()
            .into_iter()
            .map(ProviderField::from)
            .collect(),
        None => Vec::new(),
    }
}

impl From<DatabricksField> for ProviderField {
    fn from(source: DatabricksField) -> Self {
        Self {
            field_name: source.field_name,
            field_type: source.field_type,
            field_description: source.field_description,
            field_value: source.field_value,
        }
    }
}

impl From<OllamaField> for ProviderField {
    fn from(source: OllamaField) -> Self {
        Self {
            field_name: source.field_name,
            field_type: source.field_type,
            field_description: source.field_description,
            field_value: source.field_value,
        }
    }
}

impl From<AzureAiField> for ProviderField {
    fn from(source: AzureAiField) -> Self {
        Self {
            field_name: source.field_name,
            field_type: source.field_type,
            field_description: source.field_description,
            field_value: source.field_value,
        }
    }
}
