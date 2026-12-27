use betterlite_models::fireworks_catalog_metadata::resolve_resource_name;
use serde_json::Value;

use super::FireworksCompletionError;
use super::extra_body::map_extra_body_params;
use crate::fireworks_ai_chat_params::FireworksCapabilities;
use crate::openai_base_config::Object;
use crate::text_completion_policy::prompt;
use crate::text_completion_transport::error::TransformError;

// LiteLLM's transform_text_completion_request: translate the options, project the prompt, then spread both into the body.
pub async fn transform_completion_request<P>(
    capabilities: &mut P,
    model: &str,
    messages: &[Value],
    optional_params: &Object,
) -> Result<Object, TransformError>
where
    P: FireworksCapabilities,
{
    project_completion_request(
        model,
        messages,
        map_extra_body_params(capabilities, model, optional_params).await,
    )
}

// the sync half the text transport's fireworks_ai slot runs, over options the async translation already produced
pub fn project_completion_request(
    model: &str,
    messages: &[Value],
    translated: Object,
) -> Result<Object, TransformError> {
    let projected = prompt::transform_prompt(messages).map_err(FireworksCompletionError::from)?;
    let mut data = Object::new();
    data.insert(
        String::from("model"),
        Value::String(resolve_resource_name(model)),
    );
    data.insert(String::from("prompt"), projected);
    data.extend(translated);
    Ok(data)
}
