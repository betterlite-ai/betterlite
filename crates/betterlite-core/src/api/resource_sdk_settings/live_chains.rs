use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::SecretString;
use thiserror::Error;

pub(crate) mod fixtures;
mod tests;

#[derive(Debug, Error)]
#[error("reading {name} through the secret lookup failed")]
pub struct LiveChainError {
    pub name: &'static str,
    #[source]
    pub source: SecretLookupError,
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

// Python's `or` chain: the first non-empty tier, and only when every tier is unset the names through get_secret_str
pub(crate) async fn live_value(
    secrets: &LiveSecrets,
    tiers: &[Option<&str>],
    names: &[&'static str],
) -> Result<Option<SecretString>, LiveChainError> {
    if let Some(value) = tiers.iter().flatten().find(|value| !value.is_empty()) {
        return Ok(Some(SecretString::from(*value)));
    }
    for name in names.iter().copied() {
        let read = secrets
            .secret_str(name)
            .await
            .map_err(|source| LiveChainError { name, source })?;
        if read.is_some() {
            return Ok(read);
        }
    }
    Ok(None)
}
