//! Background interaction polling settings for the spend callbacks.

use std::collections::BTreeMap;

use betterlite_interactions::poll_settings::{PollSettings, PollSettingsError};

/// `PollSettings` the spend callbacks defer missing-cost interactions with.
///
/// The polling worker reads the same variables, so the flag keeps its
/// `BACKGROUND_INTERACTION_COST_POLLING_ENABLED` semantics: on when absent,
/// on for any lowercase spelling of `true`, off for everything else.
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
