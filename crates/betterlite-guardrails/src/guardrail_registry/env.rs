use betterlite_config::sections::guardrail_params::params::LitellmParams;
use betterlite_secret_managers::secret_lookup::SecretValue;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};

use super::error::RegistryError;

const MISSING_ENV: &str = "None";
const ENVIRONMENT_PREFIX: &str = "os.environ/";

// initialize_guardrail's str(get_secret(value)) for an os.environ/ api_key or api_base, read while the guardrail builds
pub(super) async fn resolve_references(
    params: &mut LitellmParams,
    secrets: &LiveSecrets,
) -> Result<(), RegistryError> {
    let fields = &mut params.base.fields;
    if let Some(current) = &fields.api_key
        && current.expose_secret().starts_with(ENVIRONMENT_PREFIX)
    {
        let resolved = resolved_text(current.expose_secret(), secrets, "api_key").await?;
        fields.api_key = Some(resolved);
    }
    if let Some(current) = &fields.api_base
        && current.starts_with(ENVIRONMENT_PREFIX)
    {
        let resolved = resolved_text(current, secrets, "api_base").await?;
        fields.api_base = Some(resolved.expose_secret().to_owned());
    }
    Ok(())
}

// the whole reference goes to the lookup, which strips the prefix, applies hosted_keys and runs the oidc/ branch
async fn resolved_text(
    reference: &str,
    secrets: &LiveSecrets,
    field: &'static str,
) -> Result<SecretString, RegistryError> {
    let snapshot = secrets.environment.lock().await.clone();
    let answer = secrets
        .lookup
        .get_secret(&snapshot, reference, None)
        .await
        .map_err(|source| RegistryError::Reference { field, source })?;
    match answer {
        Some(SecretValue::Text(text)) if !text.expose_secret().is_empty() => Ok(text),
        Some(SecretValue::Text(_)) | None => Ok(SecretString::from(MISSING_ENV)),
        Some(SecretValue::Bool(_)) => Err(RegistryError::ReferenceNotText { field }),
    }
}
