use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::types::Config;
use betterlite_logging::logging_service_events::wiring::LoggingWiring;

use crate::server::ServerError;
use crate::server::logging_start::{priced_success_inputs, start_pipeline};
use crate::state::ServerState;
use crate::state::shared::Shared;

// The one logging pipeline the server starts before the router is built; every route then shares it.
pub struct Slot {
    installed: Mutex<Option<Arc<LoggingWiring>>>,
}

impl Slot {
    #[must_use]
    pub(crate) const fn new(_config: &Config, _shared: &Shared) -> Self {
        Self {
            installed: Mutex::new(None),
        }
    }

    pub(crate) fn install(state: &Arc<ServerState>, wiring: LoggingWiring) -> Arc<LoggingWiring> {
        let stored = Arc::new(wiring);
        *state
            .logging
            .installed
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&stored));
        let events = &state.shared.model_sync.lock_events;
        if events.set(Arc::clone(&stored.pipeline)).is_err() {
            tracing::warn!(
                slot = "model_sync.lock_events",
                "the lock events already hold a service pipeline, so this install keeps it and the PodLockManager events stay split from the new one"
            );
        }
        stored
    }

    // Reads what the one install stored; a state built in a test starts its own over the shared registry, as audit_sink builds its parts.
    pub(crate) fn wiring(state: &Arc<ServerState>) -> Result<Arc<LoggingWiring>, ServerError> {
        let slot = &state.logging.installed;
        let current = slot.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(wiring) = current.as_ref() {
            return Ok(Arc::clone(wiring));
        }
        drop(current);
        // Resolving the tokenizer can enter other server slots, so only serialize pipeline startup.
        let success = priced_success_inputs(state)?;
        let mut installed = slot.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(installed_wiring) = installed.as_ref() {
            return Ok(Arc::clone(installed_wiring));
        }
        let built = Arc::new(start_pipeline(
            &state.config.sections.service_callback,
            Arc::clone(&state.shared.callbacks),
            Arc::clone(&state.shared.stream_assembler),
            success,
        )?);
        *installed = Some(Arc::clone(&built));
        drop(installed);
        Ok(built)
    }
}

mod tests;
