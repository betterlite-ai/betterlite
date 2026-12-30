use betterlite_config::types::ModelDeployment;
use secrecy::ExposeSecret;
use sha2::{Digest as _, Sha256};

// LiteLLM's generate_model_id hashes the model group and each litellm_params key and value in order
pub(super) fn model_id(deployment: &ModelDeployment) -> String {
    if let Some(id) = &deployment.model_info.id {
        return id.clone();
    }
    let params = &deployment.litellm_params;
    let numbers = [
        ("timeout", params.timeout.map(|value| value.to_string())),
        (
            "stream_timeout",
            params.stream_timeout.map(|value| value.to_string()),
        ),
        (
            "max_retries",
            params.max_retries.map(|value| value.to_string()),
        ),
        ("rpm", params.rpm.map(|value| value.to_string())),
        ("tpm", params.tpm.map(|value| value.to_string())),
        ("weight", params.weight.map(|value| value.to_string())),
    ];
    let mut hasher = Sha256::new();
    hasher.update(deployment.model_name.as_bytes());
    let texts = [
        ("model", params.model.as_deref()),
        ("api_base", params.api_base.as_deref()),
        (
            "api_key",
            params.api_key.as_ref().map(ExposeSecret::expose_secret),
        ),
        ("api_version", params.api_version.as_deref()),
    ];
    let numbered = numbers
        .iter()
        .map(|(name, value)| (*name, value.as_deref()));
    for (name, value) in texts.into_iter().chain(numbered) {
        if let Some(text) = value {
            hasher.update(name.as_bytes());
            hasher.update(text.as_bytes());
        }
    }
    hex::encode(hasher.finalize())
}
