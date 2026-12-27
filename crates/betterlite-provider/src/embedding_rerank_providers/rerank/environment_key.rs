use betterlite_core::api::rerank_provider_plan::dispatch::{SendRequest, value_failure};
use betterlite_core::embedding_rerank_providers::RerankConfig;
use betterlite_error::dispatch::RawException;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::SecretString;

mod tests;

// validate_environment's `if api_key is None` chain per family; JinaAi raises on a missing key without reading a name
pub async fn environment_key(
    config: RerankConfig,
    api_key: Option<&SecretString>,
    secrets: &LiveSecrets,
) -> Result<Option<SecretString>, SecretLookupError> {
    if api_key.is_some() {
        return Ok(None);
    }
    let names: &[&str] = match config {
        RerankConfig::Cohere | RerankConfig::CohereV2 => &["COHERE_API_KEY", "CO_API_KEY"],
        // LiteLLM's chain names INFINITY_API_KEY twice, so an unset first answer reads it again
        RerankConfig::Infinity => &["INFINITY_API_KEY", "INFINITY_API_KEY"],
        RerankConfig::Deepinfra => &["DEEPINFRA_API_KEY"],
        RerankConfig::Voyage => &["VOYAGE_API_KEY", "VOYAGE_AI_API_KEY"],
        RerankConfig::JinaAi => &[],
    };
    secrets.first_str(names).await
}

// the leaf's key for one send; a failed read raises inside rerank's try block the way a ValueError would
pub async fn send_key(
    config: RerankConfig,
    request: &SendRequest<'_>,
    secrets: &LiveSecrets,
) -> Result<Option<SecretString>, Box<RawException>> {
    environment_key(config, request.api_key, secrets)
        .await
        .map_err(|error| {
            Box::new(value_failure(
                &error.to_string(),
                request.model,
                request.provider,
            ))
        })
}
