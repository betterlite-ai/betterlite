use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_core::api::video_router_calls::calls::VideoRouterError;
use betterlite_core::operation::video_edit::invalid;
use betterlite_openai::chat::deployment::{ChatDeployment, OpenAiDefaults};
use betterlite_openai::videos::VideoOptions;
use secrecy::SecretString;
use serde::Deserialize;

#[derive(Deserialize)]
struct Identity {
    id: String,
}

#[derive(Deserialize)]
struct Selected {
    model: String,
    model_info: Identity,
    api_base: Option<String>,
    api_key: Option<SecretString>,
    api_version: Option<String>,
    timeout: Option<f64>,
}

// The transport's credential port takes a ChatDeployment. The router has already selected the row.
pub(crate) fn selected(fields: &VideoOptions) -> Result<ChatDeployment, VideoRouterError> {
    let input: Selected = serde_path_to_error::deserialize(JsonValue::Object(fields.clone()))
        .map_err(|error| invalid(format!("invalid video deployment {}", error.path())))?;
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
    ChatDeployment::resolve(&row, &OpenAiDefaults::default())
        .map_err(|_error| invalid("invalid video deployment".to_owned()))
}
