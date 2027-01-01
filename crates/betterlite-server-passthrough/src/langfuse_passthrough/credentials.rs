use betterlite_config::loader::EnvironmentLookup;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use thiserror::Error;

use super::SecretPort;

pub const DEFAULT_LANGFUSE_HOST: &str = "https://cloud.langfuse.com";
pub const LANGFUSE_HOST_ENV: &str = "LANGFUSE_HOST";
pub const PUBLIC_KEY_SECRET: &str = "LANGFUSE_PUBLIC_KEY";
pub const SECRET_KEY_SECRET: &str = "LANGFUSE_SECRET_KEY";

const PUBLIC_KEY_VAR: &str = "langfuse_public_key";
const SECRET_KEY_VAR: &str = "langfuse_secret_key";
const HOST_VAR: &str = "langfuse_host";

// the three callback_vars the route reads; a host that is present at all counts as supplied
#[derive(Debug, Default)]
pub struct DynamicSettings {
    pub public_key: Option<SecretString>,
    pub secret_key: Option<SecretString>,
    pub host: Option<String>,
}

#[derive(Debug)]
pub struct LangfuseCredentials {
    pub public_key: Option<SecretString>,
    pub secret_key: Option<SecretString>,
}

#[derive(Debug, Error)]
pub enum CredentialsError {
    #[error("Dynamic Langfuse hosts must include dynamic Langfuse credentials")]
    MissingDynamic,
    #[error(transparent)]
    Secret(#[from] SecretLookupError),
}

#[must_use]
pub(crate) fn dynamic_settings(
    callback_vars: Option<&IndexMap<String, SecretString>>,
) -> DynamicSettings {
    let Some(vars) = callback_vars else {
        return DynamicSettings::default();
    };
    DynamicSettings {
        public_key: vars.get(PUBLIC_KEY_VAR).cloned(),
        secret_key: vars.get(SECRET_KEY_VAR).cloned(),
        host: vars
            .get(HOST_VAR)
            .map(|host| host.expose_secret().to_owned()),
    }
}

// the dynamic host first, then LANGFUSE_HOST, then the cloud host; an empty value counts as unset
#[must_use]
pub fn base_url(dynamic_host: Option<&str>, environment: &dyn EnvironmentLookup) -> String {
    if let Some(host) = dynamic_host.filter(|host| !host.is_empty()) {
        return host.to_owned();
    }
    environment
        .lookup(LANGFUSE_HOST_ENV)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_LANGFUSE_HOST.to_owned())
}

// _get_langfuse_proxy_credentials
pub async fn get_credentials(
    dynamic_host_supplied: bool,
    dynamic: &DynamicSettings,
    secrets: &dyn SecretPort,
) -> Result<LangfuseCredentials, CredentialsError> {
    if dynamic_host_supplied {
        let public_key = dynamic
            .public_key
            .as_ref()
            .filter(|key| !key.expose_secret().is_empty())
            .ok_or(CredentialsError::MissingDynamic)?;
        let secret_key = dynamic
            .secret_key
            .as_ref()
            .filter(|key| !key.expose_secret().is_empty())
            .ok_or(CredentialsError::MissingDynamic)?;
        return Ok(LangfuseCredentials {
            public_key: Some(public_key.clone()),
            secret_key: Some(secret_key.clone()),
        });
    }
    Ok(LangfuseCredentials {
        public_key: secret_or_dynamic(dynamic.public_key.as_ref(), PUBLIC_KEY_SECRET, secrets)
            .await?,
        secret_key: secret_or_dynamic(dynamic.secret_key.as_ref(), SECRET_KEY_SECRET, secrets)
            .await?,
    })
}

// a dynamic key is used when it is non-empty, and a missing secret stays None for the Basic header to write as None
async fn secret_or_dynamic(
    dynamic: Option<&SecretString>,
    secret_name: &str,
    secrets: &dyn SecretPort,
) -> Result<Option<SecretString>, CredentialsError> {
    let Some(key) = dynamic.filter(|key| !key.expose_secret().is_empty()) else {
        return Ok(secrets.get_secret(secret_name).await?);
    };
    Ok(Some(key.clone()))
}

mod tests;
