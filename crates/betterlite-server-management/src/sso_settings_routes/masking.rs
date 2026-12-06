use betterlite_auth::sso_resolution::sso_secret_fields;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::structured::SensitiveDataMasker;

use super::error::SsoSettingsError;

// mask_sensitive_keys over the resolved dump: exact top-level key names only, string values, short values fully hidden.
pub fn mask_sso_secrets(dump: &JsonValue) -> Result<JsonMap, SsoSettingsError> {
    let JsonValue::Object(object) = dump else {
        return Err(SsoSettingsError::ModelDump);
    };
    let secrets = sso_secret_fields();
    let masker = SensitiveDataMasker::default();
    Ok(object
        .iter()
        .map(|(name, value)| {
            let output = match value {
                JsonValue::String(text) if secrets.contains(name.as_str()) => {
                    JsonValue::String(masker.mask_value(text))
                }
                JsonValue::String(_)
                | JsonValue::Null
                | JsonValue::Bool(_)
                | JsonValue::Number(_)
                | JsonValue::Array(_)
                | JsonValue::Object(_) => value.clone(),
            };
            (name.clone(), output)
        })
        .collect())
}
