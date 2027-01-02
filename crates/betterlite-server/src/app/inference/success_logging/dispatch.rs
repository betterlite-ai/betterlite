use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::reservation_state::RequestReservationBinder;
use betterlite_logging::logging_metadata::params::metadata_from_litellm_params;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::callbacks::{CallbackKind, should_run_callback};
use betterlite_logging::logging_state::correlation::CorrelationContext;
use betterlite_logging::logging_state::events::{LoggingEvent, should_run_logging};
use betterlite_logging::logging_success::dispatch::dispatch_success_handlers;
use betterlite_logging::logging_success::handler::{SuccessHandler, async_success_handler};
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_logging::logging_success::types::SuccessRequest;
use betterlite_logging::registry::phases::CallbackPhase;
use betterlite_logging::reservation_binding::ReservationBinder as _;
use betterlite_models::decisions::Json;
use opentelemetry::Context;
use tokio::runtime::{Handle, TryCurrentError};
use tokio::task::JoinHandle;
use tokio_util::task::TaskTracker;

use crate::app::edge::lens::chat::ChatReservation;
use crate::spend::callbacks::logger::CALLBACK_NAME;

#[derive(Debug, thiserror::Error)]
pub(crate) enum SuccessSpawnError {
    #[error("the success dispatch needs a running tokio runtime: {source}")]
    NoRuntime {
        #[source]
        source: TryCurrentError,
    },
}

// which of B250's entries the blocking thread runs: the whole dispatch, or the async handlers alone that an inline stream log calls before its sync ones
#[derive(Clone, Copy)]
pub(crate) enum SuccessEntry {
    Dispatch,
    AsyncHandler,
}

// The queued spend callback must own both the metadata stamp and the live request's hold before the response can release it.
fn bind_analysis_spend(
    handler: &OwnedSuccessHandler,
    state: &Mutex<LoggingState>,
    hold: &ChatReservation,
) {
    let registered = handler
        .registry
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .loggers(CallbackPhase::Success)
        .iter()
        .any(|logger| logger.callback_name() == CALLBACK_NAME);
    if !registered {
        return;
    }
    let mut logged = state.lock().unwrap_or_else(PoisonError::into_inner);
    if !should_run_logging(&logged, LoggingEvent::AsyncSuccess)
        || !should_run_callback(&logged, CallbackKind::External, &logged.litellm_params)
    {
        return;
    }
    let mut metadata = metadata_from_litellm_params(&logged.litellm_params);
    metadata.insert(
        "user_api_key_budget_reservation".to_owned(),
        hold.stamp.clone(),
    );
    logged
        .litellm_params
        .insert("metadata".to_owned(), Json::Object(metadata));
    let binder = RequestReservationBinder {
        reservation: Some(hold.handle.clone()),
    };
    binder.bind(&mut logged.litellm_params);
}

// dispatch_success_handlers on the server's tracker; a std MutexGuard cannot cross the dispatch's awaits, so a blocking thread holds it while the dispatch runs
pub(crate) fn spawn_success_dispatch(
    handler: &Arc<OwnedSuccessHandler>,
    tracker: &TaskTracker,
    state: Arc<Mutex<LoggingState>>,
    request: SuccessRequest,
    entry: SuccessEntry,
) -> Result<JoinHandle<()>, SuccessSpawnError> {
    let runtime =
        Handle::try_current().map_err(|source| SuccessSpawnError::NoRuntime { source })?;
    if request.prefer_async_handlers
        && let Some(hold) = Context::current().get::<ChatReservation>()
    {
        bind_analysis_spend(handler, &state, hold);
    }
    let owned = Arc::clone(handler);
    Ok(tracker.spawn_blocking(move || {
        let mut correlation = CorrelationContext::default();
        let mut locked = state.lock().unwrap_or_else(PoisonError::into_inner);
        let success = SuccessHandler::from(owned.as_ref());
        match entry {
            SuccessEntry::Dispatch => runtime.block_on(dispatch_success_handlers(
                &success,
                &mut locked,
                &mut correlation,
                &request,
            )),
            SuccessEntry::AsyncHandler => runtime.block_on(async_success_handler(
                &success,
                &mut locked,
                &mut correlation,
                &request,
            )),
        }
    }))
}
