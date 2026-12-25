use std::sync::{Mutex, PoisonError};

use betterlite_config::sections::settings::settings_resolution::FieldSource;
use betterlite_config::sections::settings::settings_rules::JsonValue;
use betterlite_config::sections::settings::settings_store::SettingsStore;
use betterlite_config::ui_settings::{UiSettingsDict, ui_settings_from_store};

use crate::ui_settings_state::derived::{PtuCostFlag, ui_setting_source};
use crate::ui_settings_state::projection::{GeneralSettingsTarget, apply_runtime_ui_flags};

use super::ports::{FlagRef, UiSettingsConfig};

// proxy_server.general_settings: the shared SettingsStore the handlers overlay and write runtime flags into.
pub struct SharedSettingsStore {
    store: Mutex<SettingsStore>,
    store_model_in_db: bool,
}

impl SharedSettingsStore {
    #[must_use]
    pub const fn new(store: SettingsStore, store_model_in_db: bool) -> Self {
        Self {
            store: Mutex::new(store),
            store_model_in_db,
        }
    }
}

impl UiSettingsConfig for SharedSettingsStore {
    fn store_model_in_db(&self) -> bool {
        self.store_model_in_db
    }

    fn allowlisted_settings(&self) -> UiSettingsDict {
        ui_settings_from_store(&self.store.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn general_settings(&self) -> UiSettingsDict {
        self.store
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .resolved()
    }

    fn apply_runtime(&self, settings: &UiSettingsDict) {
        let mut store = self.store.lock().unwrap_or_else(PoisonError::into_inner);
        drop(apply_runtime_ui_flags(
            settings,
            GeneralSettingsTarget::Store(&mut store),
        ));
    }

    fn source(&self, key: &str, value: &JsonValue, ptu: &dyn PtuCostFlag) -> FieldSource {
        let store = self.store.lock().unwrap_or_else(PoisonError::into_inner);
        ui_setting_source(key, value, &store, &FlagRef(ptu))
    }
}
