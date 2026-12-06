use betterlite_auth::sso_resolution::sso_secret_fields;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::structured::SensitiveDataMasker;

// mask_sensitive_keys over the resolved dump: exact key names, string values only, short values fully hidden.
#[must_use]
pub fn mask_sso_secrets(values: JsonMap) -> JsonMap {
    let secrets = sso_secret_fields();
    let masker = SensitiveDataMasker::default();
    values
        .into_iter()
        .map(|(name, value)| {
            let masked = match &value {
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
            (name, masked)
        })
        .collect()
}
