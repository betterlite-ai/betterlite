use thiserror::Error;

use super::store::StoreError;

pub const FORBIDDEN_PREFIX: &str = "Only proxy admins can update public model groups. Your role=";
pub const STORE_MODEL_IN_DB_MESSAGE: &str =
    "Set `'STORE_MODEL_IN_DB='True'` in your env to enable this feature.";

// LiteLLM raises one HTTPException per guard and wraps every other failure in a ProxyException
#[derive(Debug, Error)]
pub enum UpdateError {
    #[error("{FORBIDDEN_PREFIX}{role}")]
    Forbidden { role: String },
    #[error("{STORE_MODEL_IN_DB_MESSAGE}")]
    StoreModelInDbDisabled,
    #[error("the stored litellm_settings are not an object")]
    SectionNotObject,
    #[error("the configuration could not be read or saved")]
    Store(#[from] StoreError),
}
