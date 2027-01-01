use betterlite_config::sections::websearch_request_hooks::Settings;
use betterlite_server_ops::db_settings_reload::ports::WebsearchInterception;

use super::search::SearchParts;
use super::{CALLBACK_NAME, entry};
use crate::state::sdk_callbacks::Slot;

// B8383's port over the one SDK callback list: a reload swaps in the entry this builder makes, or removes it
pub struct WebsearchRegistration {
    pub slot: Slot,
    pub parts: SearchParts,
}

impl WebsearchInterception for WebsearchRegistration {
    fn is_registered(&self) -> bool {
        self.slot.contains(CALLBACK_NAME).unwrap_or_else(|error| {
            tracing::error!(%error, "cannot read the SDK callback list");
            false
        })
    }

    fn apply(&self, params: Option<&Settings>) {
        let replacement = params.map(|settings| entry(settings.clone(), &self.parts));
        if let Err(error) = self.slot.replace(CALLBACK_NAME, replacement) {
            tracing::error!(%error, "cannot register websearch_interception again");
        }
    }
}
