use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum RerankReadError {
    #[error("the DashScope family rerank could not read {name}")]
    Lookup {
        name: &'static str,
        #[source]
        source: SecretLookupError,
    },
}
