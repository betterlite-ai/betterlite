use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum SearchToolsError {
    #[error("{field} must be a list")]
    NotAList { field: &'static str },
    #[error("{field} must be an object")]
    NotAnObject { field: String },
    #[error("{field} is required")]
    Missing { field: &'static str },
    #[error("{field} must be a string")]
    NotText { field: &'static str },
    #[error("{field} must be a string or null")]
    NotTextOrNull { field: &'static str },
    #[error("could not resolve the secret in {field}: {source}")]
    Secret {
        field: String,
        #[source]
        source: SecretLookupError,
    },
}
