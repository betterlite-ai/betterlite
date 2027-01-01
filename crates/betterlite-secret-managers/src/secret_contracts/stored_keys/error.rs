use std::io;

use crate::custom_interface::CustomSecretError;

#[derive(Debug, thiserror::Error)]
pub enum StoredKeyError {
    #[error("the stored key parameters are invalid")]
    Params(#[source] serde_json::Error),
    #[error("the secret manager response is not a JSON object")]
    Response(#[source] serde_json::Error),
    #[error("the AWS Secrets Manager request failed")]
    Aws(#[source] io::Error),
    #[error("the custom secret manager call failed")]
    Custom(#[source] CustomSecretError),
    #[error("stored key writes need the async path")]
    RequiresAsyncWrite,
}
