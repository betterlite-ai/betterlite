use betterlite_auth::sso_resolution::sso_secret_fields;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::config_override_support::masking::mask_listed_keys;

use super::error::SsoSettingsError;

// mask_sensitive_keys over the resolved dump: exact key names, string values only, short values fully hidden.
pub fn mask_sso_secrets(dump: &JsonValue) -> Result<JsonMap, SsoSettingsError> {
    let JsonValue::Object(values) = dump else {
        return Err(SsoSettingsError::ModelDump);
    };
    let secrets = sso_secret_fields();
    Ok(mask_listed_keys(values, &secrets))
}
