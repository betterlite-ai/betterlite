use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret, SecretString};

use super::error::ImageCredentialError;
use super::{AIML_DEFAULT_API_BASE, COMETAPI_DEFAULT_API_BASE, Host};
use crate::api::image_contracts::records::ImageHeaders;

pub const IMAGE_GENERATION_ENDPOINT: &str = "v1/images/generations";

// Keep the failing alias on the error without revealing the manager's answer.
async fn first(
    secrets: &LiveSecrets,
    names: &[&'static str],
) -> Result<Option<SecretString>, ImageCredentialError> {
    for &name in names {
        let value = secrets
            .secret_str(name)
            .await
            .map_err(|source| ImageCredentialError::Secret { name, source })?;
        if value.is_some() {
            return Ok(value);
        }
    }
    Ok(None)
}

// AIML strips a final /v1 because the endpoint already carries one; CometAPI keeps it and appends to it
pub async fn complete_url(
    host: Host,
    secrets: &LiveSecrets,
    api_base: Option<&str>,
) -> Result<String, ImageCredentialError> {
    let found;
    let resolved = if let Some(base) = api_base.filter(|base| !base.is_empty()) {
        base
    } else {
        let (names, default): (&[&str], &str) = match host {
            Host::Aiml => (&["AIML_API_BASE"], AIML_DEFAULT_API_BASE),
            Host::CometApi => (
                &["COMETAPI_BASE_URL", "COMETAPI_API_BASE"],
                COMETAPI_DEFAULT_API_BASE,
            ),
        };
        found = first(secrets, names).await?;
        found.as_ref().map_or(default, ExposeSecret::expose_secret)
    };
    let trimmed = resolved.trim_end_matches('/');
    let base = match host {
        Host::Aiml => trimmed.strip_suffix("/v1").unwrap_or(trimmed),
        Host::CometApi => trimmed,
    };
    Ok(format!("{base}/{IMAGE_GENERATION_ENDPOINT}"))
}

// a missing final key is the ValueError LiteLLM raises, and a valid one overwrites both headers
pub async fn validate_environment(
    host: Host,
    secrets: &LiveSecrets,
    api_key: Option<&SecretString>,
    headers: &ImageHeaders,
) -> Result<ImageHeaders, ImageCredentialError> {
    let found;
    let key = if let Some(passed) = api_key.filter(|key| !key.expose_secret().is_empty()) {
        passed
    } else {
        let (names, missing) = match host {
            Host::Aiml => (
                ["AIML_API_KEY", "AIMLAPI_KEY"],
                ImageCredentialError::MissingAimlKey,
            ),
            Host::CometApi => (
                ["COMETAPI_KEY", "COMETAPI_API_KEY"],
                ImageCredentialError::MissingCometApiKey,
            ),
        };
        found = first(secrets, &names).await?.ok_or(missing)?;
        &found
    };
    let mut merged = headers.clone();
    merged.insert(
        String::from("Authorization"),
        format!("Bearer {}", key.expose_secret()),
    );
    merged.insert(
        String::from("Content-Type"),
        String::from("application/json"),
    );
    Ok(merged)
}
