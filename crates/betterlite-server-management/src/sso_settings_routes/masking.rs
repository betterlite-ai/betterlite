use std::collections::BTreeSet;

use betterlite_auth::sso_resolution::sso_secret_fields;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redact::structured::redact::mask_sensitive_keys;

use super::error::SsoSettingsError;

// mask_sensitive_keys over the resolved dump: exact top-level key names only, string values, short values fully hidden.
pub fn mask_sso_secrets(dump: &JsonValue) -> Result<JsonMap, SsoSettingsError> {
    let JsonValue::Object(object) = dump else {
        return Err(SsoSettingsError::ModelDump);
    };
    let secrets = sso_secret_fields()
        .into_iter()
        .map(str::to_owned)
        .collect::<BTreeSet<String>>();
    let JsonValue::Object(masked) = mask_sensitive_keys(object, &secrets) else {
        return Err(SsoSettingsError::ModelDump);
    };
    Ok(masked)
}
