use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::error::SecretTextError;
use secrecy::SecretString;
use thiserror::Error;

pub mod assistant_reads;
pub(crate) mod fixtures;
mod tests;

#[derive(Debug, Error)]
pub enum LiveChainError {
    #[error("reading {name} through the secret lookup failed")]
    Lookup {
        name: &'static str,
        #[source]
        source: SecretLookupError,
    },
    #[error("the secret {name} is a boolean where a text value belongs")]
    NotText { name: &'static str },
}

// which LiteLLM read a chain's names go through: get_secret_str, or get_secret into a str slot
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadAs {
    SecretStr,
    Secret,
}

#[derive(Debug, Clone, Default)]
pub struct AzureCredentials {
    pub api_base: Option<String>,
    pub api_version: Option<String>,
    pub api_key: Option<SecretString>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VertexTarget {
    pub project: Option<String>,
    pub location: Option<String>,
}

// Python's `or` chain: the first non-empty tier, and only when every tier is unset the names through the read kind
pub(crate) async fn live_value(
    secrets: &LiveSecrets,
    tiers: &[Option<&str>],
    names: &[&'static str],
    read: ReadAs,
) -> Result<Option<SecretString>, LiveChainError> {
    if let Some(value) = tiers.iter().flatten().find(|value| !value.is_empty()) {
        return Ok(Some(SecretString::from(*value)));
    }
    for name in names.iter().copied() {
        let found = read_name(secrets, name, read).await?;
        if found.is_some() {
            return Ok(found);
        }
    }
    Ok(None)
}

// get_secret_str reads a boolean as unset; get_secret hands it on, which a str slot cannot take
async fn read_name(
    secrets: &LiveSecrets,
    name: &'static str,
    read: ReadAs,
) -> Result<Option<SecretString>, LiveChainError> {
    match read {
        ReadAs::SecretStr => secrets
            .secret_str(name)
            .await
            .map_err(|source| LiveChainError::Lookup { name, source }),
        ReadAs::Secret => secrets
            .secret_text(name)
            .await
            .map_err(|error| match error {
                SecretTextError::Lookup { source, .. } => LiveChainError::Lookup { name, source },
                SecretTextError::NotText { .. } => LiveChainError::NotText { name },
            }),
    }
}
