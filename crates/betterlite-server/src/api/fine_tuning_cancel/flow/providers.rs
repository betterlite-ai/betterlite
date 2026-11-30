use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::errors::config_error;
use super::ports::CancelError;
use crate::api::fine_tuning_provider_config::FineTuningProviderConfig;

const TYPE_ERROR: &str = "TypeError";

// data.update(llm_provider_config): the first matching entry, null when the selector is absent or unmatched
pub(super) fn overlay_provider(
    providers: &FineTuningProviderConfig,
    selector: Option<&str>,
    data: &mut JsonMap,
) -> Result<(), CancelError> {
    // a body with no selector still reads the installed list, so an unset or malformed one raises
    let looked_up = providers
        .provider(selector.unwrap_or_default())
        .map_err(|error| config_error(&error))?;
    let Some(config) = looked_up else {
        return Ok(());
    };
    let value = serde_json::to_value(&config).map_err(|error| CancelError::Raised {
        class: TYPE_ERROR,
        message: error.to_string(),
        status: None,
    })?;
    if let JsonValue::Object(entries) = value {
        for (key, entry) in entries {
            data.insert(key, entry);
        }
    }
    Ok(())
}
