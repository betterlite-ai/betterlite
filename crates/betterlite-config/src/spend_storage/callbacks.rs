use std::collections::BTreeMap;

use betterlite_interactions::poll_settings::{PollSettings, PollSettingsError};

// the polling worker reads the same variables, so the flag keeps LiteLLM's lowercase-true switch and defaults on
pub fn load_spend_callback_settings(
    environment: &BTreeMap<String, String>,
) -> Result<PollSettings, PollSettingsError> {
    let settings = PollSettings::from_env_map(environment)?;
    tracing::debug!(
        enabled = settings.enabled,
        "loaded spend callback polling settings"
    );
    Ok(settings)
}

mod tests;
