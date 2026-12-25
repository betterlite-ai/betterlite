use std::collections::BTreeMap;

use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};
use thiserror::Error;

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
    Ok(store_answer(name, answer, answers))
}

// the map holds plain text, the shape EnvironmentLookup answers the provider loads in
pub(super) fn store_answer(
    name: &str,
    answer: Option<SecretString>,
    answers: &mut BTreeMap<String, String>,
) -> bool {
    let Some(secret) = answer else {
        return false;
    };
    answers.insert(name.to_owned(), secret.expose_secret().to_owned());
    true
}
