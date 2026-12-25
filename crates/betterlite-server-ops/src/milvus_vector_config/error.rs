use betterlite_openai::milvus_vector_store::error::MilvusError;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use thiserror::Error;

// transparent, so the pass-through route's 500 detail is B7810's message as LiteLLM's ValueError text
#[derive(Debug, Error)]
pub enum MilvusConfigError {
    #[error(transparent)]
    Milvus(#[from] MilvusError),
    #[error(transparent)]
    Secret(#[from] SecretLookupError),
}
