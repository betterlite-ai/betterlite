use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_core::routes::RouteMetadataError;
use betterlite_redact::error::RedactionError;
use thiserror::Error;

use crate::guardrails::callback_caps::errors::ProxyHookError;

#[derive(Debug, Error)]
pub enum TranslationsError {
    #[error("the redactor the translation registry logs through did not build")]
    Redactor(#[from] RedactionError),
    #[error("the bundled cl100k_base vocabulary the stream assembler counts with did not load")]
    NoCounter,
    #[error("the pinned route metadata catalog does not parse")]
    Catalog(#[from] RouteMetadataError),
    #[error("the translation registry is already installed on ProxyLogging")]
    AlreadyInstalled,
    #[error("the translation registry is not installed on ProxyLogging yet")]
    Missing,
    #[error("the caller's key fields could not be read")]
    KeyFields(#[from] ProxyHookError),
    #[error("the caller's key fields do not make a key")]
    Key(#[from] AuthError),
}
