use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum LakeraBaseError {
    // get_secret can answer a bool, which is outside the str the base is joined into
    #[error("the secret LAKERA_API_BASE is not a text value")]
    NotText,
    #[error("the secret LAKERA_API_BASE could not be read")]
    Secret {
        #[source]
        source: SecretLookupError,
    },
}
