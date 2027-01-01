use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use secrecy::SecretString;

use super::text;

// the picked row read back from the attempt's kwargs, which _update_kwargs_with_deployment merged its litellm_params into
pub(super) fn row_of(
    request: &RequestMap,
    id: Option<&str>,
    resolved: Option<String>,
) -> ModelDeployment {
    let model = resolved.or_else(|| text(request, "model"));
    let direct_seconds = |key: &str| {
        if let (None, Some(Json::Number(value))) = (id, request.get(key)) {
            value.as_f64()
        } else {
            None
        }
    };
    let model_name = model_group(request)
        .or_else(|| model.clone())
        .unwrap_or_default();
    let ssl_verify = match request.get("ssl_verify") {
        Some(Json::Bool(flag)) => Some(*flag),
        Some(Json::Null | Json::Number(_) | Json::Text(_) | Json::List(_) | Json::Object(_))
        | None => None,
    };
    ModelDeployment {
        model_name,
        litellm_params: LiteLlmParams {
            ssl_verify,
            model,
            api_base: text(request, "api_base"),
            api_key: text(request, "api_key").map(SecretString::from),
            api_version: text(request, "api_version"),
            // CompletionTimeout.resolve reads kwargs timeout, then request_timeout
            timeout: direct_seconds("timeout").or_else(|| direct_seconds("request_timeout")),
            stream_timeout: direct_seconds("stream_timeout"),
            max_retries: None,
            rpm: None,
            tpm: None,
            weight: None,
        },
        model_info: ModelInfo {
            id: id.map(str::to_owned),
            access_groups: Vec::new(),
        },
    }
}

// _update_kwargs_with_deployment writes the group under metadata, or litellm_metadata for the newer call types
fn model_group(request: &RequestMap) -> Option<String> {
    ["metadata", "litellm_metadata"]
        .into_iter()
        .find_map(|key| match request.get(key) {
            Some(Json::Object(fields)) => text(fields, "model_group"),
            Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
            | None => None,
        })
}
