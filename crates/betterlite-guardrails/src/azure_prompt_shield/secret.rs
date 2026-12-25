use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::ExposeSecret as _;

use super::error::PromptShieldError;

pub const ENV_PREFIX: &str = "os.environ/";

// LiteLLM's _resolved_secret_value: only an os.environ/ reference is resolved; anything else passes through.
pub async fn resolved_secret_value(
    value: Option<&GuardrailValue>,
    secrets: &LiveSecrets,
) -> Result<Option<GuardrailValue>, PromptShieldError> {
    let Some(GuardrailValue::Text(text)) = value else {
        return Ok(value.cloned());
    };
    let resolved = resolved_reference(text, secrets).await?;
    Ok(Some(GuardrailValue::Text(resolved)))
}

// LiteLLM's get_secret strips the prefix before reading the name, and an unset or blank value raises.
pub async fn resolved_reference(
    text: &str,
    secrets: &LiveSecrets,
) -> Result<String, PromptShieldError> {
    let Some(name) = text.strip_prefix(ENV_PREFIX) else {
        return Ok(text.to_owned());
    };
    let Some(secret) = secrets.secret_str(name).await? else {
        return Err(PromptShieldError::UnsetSecret {
            reference: text.to_owned(),
        });
    };
    let resolved = secret.expose_secret().to_owned();
    if resolved.trim().is_empty() {
        return Err(PromptShieldError::UnsetSecret {
            reference: text.to_owned(),
        });
    }
    Ok(resolved)
}
