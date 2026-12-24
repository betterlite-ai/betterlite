use std::collections::BTreeMap;

use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};
use thiserror::Error;

use super::ServerCredential;

mod tests;

// the caller's own key and base on one search call
pub struct CallCredential<'call> {
    pub api_key: Option<&'call SecretString>,
    pub api_base: Option<&'call str>,
}

#[derive(Debug, Error)]
#[error("reading the search setting {name} through the secret manager failed")]
pub struct CredentialReadError {
    pub name: &'static str,
    #[source]
    pub source: SecretLookupError,
}

impl ServerCredential {
    // resolve_server_api_key's walk: a caller key reads nothing, else the names in order until one answers
    pub async fn read_key(
        &self,
        call: &CallCredential<'_>,
        secrets: &LiveSecrets,
        answers: &mut BTreeMap<String, String>,
    ) -> Result<bool, CredentialReadError> {
        if call
            .api_key
            .is_some_and(|key| !key.expose_secret().is_empty())
        {
            return Ok(false);
        }
        let Some(name) = self.key_vars.first().copied() else {
            return Ok(false);
        };
        let answer = secrets
            .first_str(self.key_vars)
            .await
            .map_err(|source| CredentialReadError { name, source })?;
        let Some(secret) = answer else {
            return Ok(false);
        };
        // resolve and the provider loads take the first set name, so the answer stands under the first one
        answers.insert(name.to_owned(), secret.expose_secret().to_owned());
        Ok(true)
    }

    // get_complete_url reads the base for an unset caller base, the trust check for a caller base meeting a server key
    pub async fn read_base(
        &self,
        call: &CallCredential<'_>,
        server_key: bool,
        secrets: &LiveSecrets,
        answers: &mut BTreeMap<String, String>,
    ) -> Result<(), CredentialReadError> {
        let Some(name) = self.base_var else {
            return Ok(());
        };
        let caller_base = call.api_base.is_some_and(|base| !base.is_empty());
        if caller_base && !server_key {
            return Ok(());
        }
        read_name(secrets, name, answers).await?;
        Ok(())
    }
}

// get_secret_str of one name into the call's answers; true when it answered a text
pub async fn read_name(
    secrets: &LiveSecrets,
    name: &'static str,
    answers: &mut BTreeMap<String, String>,
) -> Result<bool, CredentialReadError> {
    let answer = secrets
        .secret_str(name)
        .await
        .map_err(|source| CredentialReadError { name, source })?;
    let Some(secret) = answer else {
        return Ok(false);
    };
    answers.insert(name.to_owned(), secret.expose_secret().to_owned());
    Ok(true)
}
