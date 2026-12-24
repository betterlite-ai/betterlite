use thiserror::Error;

use crate::secret_lookup::error::SecretLookupError;

#[derive(Debug, Error)]
pub enum SecretTextError {
    #[error("the secret {name} is a boolean where a text value belongs")]
    NotText { name: String },
    #[error("the secret {name} could not be read")]
    Lookup {
        name: String,
        #[source]
        source: SecretLookupError,
    },
}
