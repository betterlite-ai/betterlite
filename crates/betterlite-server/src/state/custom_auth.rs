use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::types::Config;
use betterlite_server_ops::custom_auth::flags::LogFlags;

use crate::state::shared::Shared;
use crate::virtual_key_auth::ports::{CustomAuth, PostCustomAuth};

// the settings the custom-auth stage reads, snapshotted from the config at startup
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub callable: Option<String>,
    pub run_common_checks: bool,
    pub post_checks: bool,
}

// the callables B165 loaded and the post checks' collaborators, handed over once by the composition root
#[derive(Default)]
pub(crate) struct Ports {
    pub(crate) custom: Option<Arc<dyn CustomAuth>>,
    pub(crate) post: Option<Arc<dyn PostCustomAuth>>,
}

#[derive(Debug, thiserror::Error)]
pub enum CustomAuthError {
    #[error("general_settings.custom_auth is configured but its callable was not loaded")]
    ConfiguredHookMissing,
    #[error("the custom auth ports were installed twice")]
    AlreadyInstalled,
}

pub struct Slot {
    settings: Settings,
    flags: LogFlags,
    ports: Mutex<Option<Ports>>,
}

impl Slot {
    // The warning and reservation notice are startup facts: both read settings the state owns, so they emit once here.
    #[must_use]
    pub fn new(config: &Config, _shared: &Shared) -> Self {
        let settings = Settings {
            callable: config.sections.custom_auth.callable.clone(),
            run_common_checks: config.sections.custom_auth.run_common_checks,
            post_checks: config.sections.virtual_key_auth.post_checks,
        };
        let flags = LogFlags::default();
        flags.warn_once_if_custom_auth_skips_common_checks(
            settings.callable.is_some(),
            settings.run_common_checks,
        );
        flags.log_once_if_budget_reservation_disabled(
            config
                .sections
                .budget_admission_handoff
                .disable_budget_reservation,
        );
        Self {
            settings,
            flags,
            ports: Mutex::new(None),
        }
    }

    // A configured callable that never arrived is a startup failure, not a first-request 401.
    pub(crate) fn install(&self, ports: Ports) -> Result<(), CustomAuthError> {
        if self.settings.callable.is_some() && ports.custom.is_none() {
            return Err(CustomAuthError::ConfiguredHookMissing);
        }
        let mut installed = self.ports.lock().unwrap_or_else(PoisonError::into_inner);
        if installed.is_some() {
            return Err(CustomAuthError::AlreadyInstalled);
        }
        *installed = Some(ports);
        Ok(())
    }

    #[must_use]
    pub(crate) fn custom(&self) -> Option<Arc<dyn CustomAuth>> {
        let installed = self.ports.lock().unwrap_or_else(PoisonError::into_inner);
        installed
            .as_ref()
            .and_then(|ports| ports.custom.as_ref().map(Arc::clone))
    }

    #[must_use]
    pub(crate) fn post(&self) -> Option<Arc<dyn PostCustomAuth>> {
        let installed = self.ports.lock().unwrap_or_else(PoisonError::into_inner);
        installed
            .as_ref()
            .and_then(|ports| ports.post.as_ref().map(Arc::clone))
    }

    #[must_use]
    pub const fn settings(&self) -> &Settings {
        &self.settings
    }

    #[must_use]
    pub const fn flags(&self) -> &LogFlags {
        &self.flags
    }
}
