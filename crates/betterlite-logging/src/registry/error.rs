use std::error::Error as StdError;

use thiserror::Error;

use crate::callback_config::error::ValidationError;

#[derive(Debug, Error)]
pub enum RegistryError {
    #[error("no callback adapter is installed for '{name}'")]
    UnavailableAdapter { name: String },
    // a hook's own builder refused its config, so startup stops on that hook's name
    #[error("the '{name}' callback could not be built")]
    AdapterBuild {
        name: String,
        #[source]
        source: Box<dyn StdError + Send + Sync>,
    },
    #[error(transparent)]
    Validation {
        #[from]
        source: ValidationError,
    },
}
