use betterlite_config::api::fine_tuning_provider_config::FineTuningConfigError;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;

use crate::api::fine_tuning_cancel::ports::CancelError;
use crate::api::fine_tuning_provider_config::FineTuningProviderConfig;

const VALUE_ERROR: &str = "ValueError";
const TYPE_ERROR: &str = "TypeError";
const ATTRIBUTE_ERROR: &str = "AttributeError";

pub(super) fn overlay(
    providers: &FineTuningProviderConfig,
    selector: Option<&str>,
    data: &mut JsonMap,
) -> Result<(), CancelError> {
    let looked_up = providers
        .provider(selector.unwrap_or_default())
        .map_err(|error| {
            let class = match error {
                FineTuningConfigError::Unset
                | FineTuningConfigError::NotAList
                | FineTuningConfigError::Environment(_) => VALUE_ERROR,
                FineTuningConfigError::NotAProviderMap { .. } => ATTRIBUTE_ERROR,
            };
            CancelError::Raised {
                class,
                message: error.to_string(),
                status: None,
            }
        })?;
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
