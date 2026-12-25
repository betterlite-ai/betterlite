use betterlite_db::stored_cipher::DbCipher;
use betterlite_models::decisions::Json;
use betterlite_secrets::callback_vars::{Transform, transform_callback_vars};
use betterlite_secrets::secret_codec::NonceSource;
use betterlite_secrets::secret_codec::diagnostics::SecretDiagnostics;

use crate::member_request_contracts::callbacks::TeamCallbackMetadata;
use crate::team_callback_policy::error::TeamCallbackError;
use crate::team_callback_policy::resolve::resolve_team_callbacks;

// encrypt_callback_vars and decrypt_callback_vars over the whole team metadata, behind a port so a test can watch the order
pub trait CallbackVarsCipher: Send + Sync {
    fn encrypt(&self, metadata: &Json) -> Result<Json, CipherError>;
    fn decrypt(&self, metadata: &Json) -> Result<Json, CipherError>;
    fn resolve(&self, metadata: &Json) -> Result<TeamCallbackMetadata, TeamCallbackError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error, Default)]
#[error("the team metadata does not convert for callback-variable encryption")]
pub struct CipherError;

impl CallbackVarsCipher for DbCipher {
    fn encrypt(&self, metadata: &Json) -> Result<Json, CipherError> {
        transformed(metadata, &Transform::Encrypt(self))
    }

    fn decrypt(&self, metadata: &Json) -> Result<Json, CipherError> {
        transformed(metadata, &Transform::Decrypt(self))
    }

    fn resolve(&self, metadata: &Json) -> Result<TeamCallbackMetadata, TeamCallbackError> {
        resolve_team_callbacks(metadata, self)
    }
}

fn transformed<N, D>(metadata: &Json, transform: &Transform<'_, N, D>) -> Result<Json, CipherError>
where
    N: NonceSource,
    D: SecretDiagnostics,
{
    let encoded = serde_json::to_value(metadata).map_err(|_error| CipherError)?;
    let plain = transform_callback_vars(&encoded, transform);
    serde_json::from_value(plain).map_err(|_error| CipherError)
}
