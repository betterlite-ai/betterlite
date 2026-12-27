use secrecy::ExposeSecret as _;

use betterlite_server_base::key_fields::request::GenerateKeyRequest;
use betterlite_server_management::key_access::custom_key::check_custom_key_allowed;

use super::error::KeyCreateError;
use super::service::CreateRun;

// the disable check runs first, then the format checks; the masked source key never appears in our message
pub(super) fn guard_custom_key(
    run: &CreateRun<'_>,
    data: &GenerateKeyRequest,
) -> Result<(), KeyCreateError> {
    let custom = data.base.key_fields.key.as_ref().and_then(Option::as_ref);
    check_custom_key_allowed(custom, run.settings.key_access)?;
    let Some(secret) = custom else {
        return Ok(());
    };
    let key = secret.expose_secret();
    if !key.starts_with("sk-") {
        return Err(KeyCreateError::http(
            400,
            "Invalid key format. LiteLLM Virtual Key must start with 'sk-'.".to_owned(),
        ));
    }
    let length = i64::try_from(key.chars().count()).unwrap_or(i64::MAX);
    if length < run.settings.minimum_custom_key_length {
        let minimum = run.settings.minimum_custom_key_length;
        return Err(KeyCreateError::http(
            400,
            format!(
                "Invalid key format. LiteLLM Virtual Key must be at least {minimum} characters long."
            ),
        ));
    }
    Ok(())
}
