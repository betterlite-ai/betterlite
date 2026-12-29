use crate::state::ServerState;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_models::resolution::CatalogTables;
use betterlite_openai::chat::deployment::{ChatDeployment, DeploymentError, OpenAiDefaults};
use betterlite_openai::videos::VideoOptions;
use secrecy::SecretString;
use serde::Deserialize;
use std::sync::Arc;
use thiserror::Error;

#[derive(Debug, Error)]
pub(crate) enum SelectionError {
    #[error("invalid video deployment field {path}")]
    Field {
        path: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("invalid video deployment: {0}")]
    Resolve(#[source] Box<DeploymentError>),
}

#[derive(Deserialize)]
struct Identity {
    id: String,
}

#[derive(Deserialize)]
struct Selected {
    model: String,
    model_info: Identity,
    custom_llm_provider: Option<String>,
    api_base: Option<String>,
    api_key: Option<SecretString>,
    api_version: Option<String>,
    timeout: Option<f64>,
}

// The transport's credential port takes a ChatDeployment. The router has already selected the row.
pub(crate) fn selected(
    fields: &VideoOptions,
    server: &ServerState,
) -> Result<ChatDeployment, SelectionError> {
    let input: Selected = serde_path_to_error::deserialize(JsonValue::Object(fields.clone()))
        .map_err(|error| SelectionError::Field {
            path: error.path().to_string(),
            source: error.into_inner(),
        })?;
    let row = ModelDeployment {
        model_name: input.model.clone(),
        model_info: ModelInfo {
            id: Some(input.model_info.id),
            access_groups: Vec::new(),
        },
        litellm_params: LiteLlmParams {
            model: Some(input.model),
            api_key: input.api_key,
            api_base: input.api_base,
            api_version: input.api_version,
            timeout: input.timeout,
            ssl_verify: None,
            stream_timeout: None,
            max_retries: None,
            rpm: None,
            tpm: None,
            weight: None,
        },
    };
    let tables = CatalogTables::new(Arc::clone(&server.shared.model_cost));
    let snapshot = tables.model_cost.load();
    ChatDeployment::resolve_with(
        &row,
        &OpenAiDefaults::default(),
        input.custom_llm_provider.as_deref(),
        &tables.context(&snapshot),
    )
    .map_err(|error| SelectionError::Resolve(Box::new(error)))
}
