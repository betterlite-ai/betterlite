use super::error::LoginError;
use betterlite_auth::session_token_codec::builders::SessionTokenCodec;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_secrets::secret_codec::NonceSource;
use chrono::{DateTime, Utc};
use secrecy::SecretString;

pub trait ExperimentalIssuer: Send + Sync {
    fn mint(&self, user: &LiteLLMUserTable, now: DateTime<Utc>)
    -> Result<SecretString, LoginError>;
}

impl<N, D> ExperimentalIssuer for SessionTokenCodec<N, D>
where
    N: NonceSource + Send + Sync,
    D: Send + Sync,
{
    fn mint(
        &self,
        user: &LiteLLMUserTable,
        now: DateTime<Utc>,
    ) -> Result<SecretString, LoginError> {
        self.ui_session_token(user, now).map_err(LoginError::from)
    }
}
