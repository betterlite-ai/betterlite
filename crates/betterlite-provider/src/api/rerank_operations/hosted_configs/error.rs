use betterlite_foundry::rerank::error::FoundryRerankError;
use betterlite_openai::cohere_rerank::CohereRerankError;
use betterlite_openai::fireworks_ai_rerank::error::FireworksRerankError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum HostedConfigError {
    #[error(transparent)]
    Foundry(#[from] FoundryRerankError),
    #[error(transparent)]
    Cohere(#[from] CohereRerankError),
    #[error(transparent)]
    Fireworks(#[from] FireworksRerankError),
    #[error("the rerank parameters do not fit the provider's request shape")]
    Params(#[source] serde_json::Error),
}
