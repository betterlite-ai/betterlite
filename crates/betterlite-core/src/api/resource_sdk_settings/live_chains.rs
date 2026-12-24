use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};
use thiserror::Error;

use super::{ResourceSdkRequestOptions, ResourceSdkSettings};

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

impl ResourceSdkSettings {
    // get_azure_credentials: base, version, then key, each read only when its tiers are unset
    pub async fn azure_credentials(
        &self,
        request: &ResourceSdkRequestOptions,
        secrets: &LiveSecrets,
    ) -> Result<AzureCredentials, LiveChainError> {
        let base = [&request.api_base, &self.api_base].map(Option::as_deref);
        let version = [&request.api_version, &self.api_version].map(Option::as_deref);
        let keys = [&request.api_key, &self.api_key, &self.azure_key];
        let key = keys.map(|tier| tier.as_ref().map(SecretString::expose_secret));
        let api_base = live_value(secrets, &base, &["AZURE_API_BASE"]).await?;
        let api_version = live_value(secrets, &version, &["AZURE_API_VERSION"]).await?;
        let api_key = live_value(secrets, &key, &["AZURE_OPENAI_API_KEY", "AZURE_API_KEY"]).await?;
        Ok(AzureCredentials {
            api_base: api_base.map(|value| value.expose_secret().to_owned()),
            api_version: api_version.map(|value| value.expose_secret().to_owned()),
            api_key,
        })
    }

    pub async fn vertex_target(
        &self,
        request: &ResourceSdkRequestOptions,
        secrets: &LiveSecrets,
    ) -> Result<VertexTarget, LiveChainError> {
        let project = [&request.vertex_project, &self.vertex_project].map(Option::as_deref);
        let location = [&request.vertex_location, &self.vertex_location].map(Option::as_deref);
        Ok(VertexTarget {
            project: live_value(secrets, &project, &["VERTEXAI_PROJECT"])
                .await?
                .map(|value| value.expose_secret().to_owned()),
            location: live_value(secrets, &location, &["VERTEXAI_LOCATION"])
                .await?
                .map(|value| value.expose_secret().to_owned()),
        })
    }

    // vertex_credentials has no litellm_settings tier
    pub async fn vertex_credential_text(
        request: &ResourceSdkRequestOptions,
        secrets: &LiveSecrets,
    ) -> Result<Option<SecretString>, LiveChainError> {
        let tiers = [request
            .vertex_credentials
            .as_ref()
            .map(SecretString::expose_secret)];
        live_value(secrets, &tiers, &["VERTEXAI_CREDENTIALS"]).await
    }
}
