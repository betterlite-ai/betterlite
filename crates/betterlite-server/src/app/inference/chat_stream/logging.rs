use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::CorrelationContext;
use betterlite_logging::logging_success::dispatch::dispatch_success_handlers;
use betterlite_logging::logging_success::handler::SuccessHandler;
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_logging::logging_success::types::{SuccessRequest, SuccessResult};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use tokio::runtime::Handle;
use tokio_util::task::TaskTracker;

use super::assembly::assembled_chunks;
use crate::guardrails::proxy_stream_wrapper::serve_log::{ParkedStreamLogging, fire};
use crate::proxy_logging::deferred_stream::RequestParking;
use crate::routing::routing_baselines;
use crate::stream_cleanup::ports::{CleanupError, CleanupFuture, RequestLogging};

// The request's logging object and what logs it; B10346 hands the chat route's state in
pub(crate) struct LoggedRequest {
    pub(crate) state: Arc<Mutex<LoggingState>>,
    pub(crate) parking: Option<Arc<RequestParking>>,
    pub(crate) success: Arc<OwnedSuccessHandler>,
}

// B8605's logging ports for one chat stream; without a logging object every port answers as LiteLLM's None does
pub(crate) struct ChatRequestLogging {
    pub(crate) logged: Option<LoggedRequest>,
    pub(crate) tracker: TaskTracker,
    // the route's clock, read by stream_chunk_builder when the stream ends
    pub(crate) now: fn() -> SystemTime,
}

impl RequestLogging for ChatRequestLogging {
    fn call_details(&self, _request_data: &JsonObject) -> Option<JsonObject> {
        let logged = self.logged.as_ref()?;
        let state = logged.state.lock().unwrap_or_else(PoisonError::into_inner);
        let details = state.model_call_details.clone();
        drop(state);
        Some(details)
    }

    fn edit_call_details(&self, _request_data: &JsonObject, edit: fn(&mut JsonObject)) {
        let Some(logged) = self.logged.as_ref() else {
            return;
        };
        let mut state = logged.state.lock().unwrap_or_else(PoisonError::into_inner);
        edit(&mut state.model_call_details);
    }

    // _deferred_stream_logging_is_armed: both the parked callback and its arguments are set
    fn deferred_logging_armed(&self, _request_data: &JsonObject) -> bool {
        let Some(parking) = self
            .logged
            .as_ref()
            .and_then(|logged| logged.parking.as_deref())
        else {
            return false;
        };
        let state = parking.state.lock().unwrap_or_else(PoisonError::into_inner);
        let armed = state.parked.on_complete.is_some();
        let assembled = state.parked.assembled.is_some();
        drop(state);
        let job = parking
            .parked_job
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some();
        armed && (assembled || job)
    }

    fn fire_deferred_logging(&self, _request_data: &JsonObject) {
        let parking = self
            .logged
            .as_ref()
            .and_then(|logged| logged.parking.as_deref());
        fire(parking.map(|parked| -> &dyn ParkedStreamLogging { parked }));
    }

    fn baseline_cache_active(&self, _request_data: &JsonObject) -> bool {
        let Some(logged) = self.logged.as_ref() else {
            return false;
        };
        let state = logged.state.lock().unwrap_or_else(PoisonError::into_inner);
        routing_baselines::baseline_cache_active(&state)
    }

    fn invalidate_baseline<'call>(
        &'call self,
        _: &'call JsonObject,
        reason: &'call str,
        completed: bool,
    ) -> CleanupFuture<'call, Result<(), CleanupError>> {
        let Some(logged) = self.logged.as_ref() else {
            return Box::pin(async { Ok(()) });
        };
        let elapsed = (self.now)().duration_since(UNIX_EPOCH).unwrap_or_default();
        let now = elapsed.as_secs_f64();
        let mut state = logged.state.lock().unwrap_or_else(PoisonError::into_inner);
        routing_baselines::invalidate_baseline_cache(&mut state, reason, completed, now);
        Box::pin(async { Ok(()) })
    }

    fn assemble_partial<'call>(
        &'call self,
        _request_data: &'call JsonObject,
        chunks: &'call [JsonObject],
        messages: Option<&'call [Json]>,
    ) -> CleanupFuture<'call, Result<Option<JsonObject>, CleanupError>> {
        Box::pin(async move {
            if self.logged.is_none() {
                return Ok(None);
            }
            assembled_chunks(chunks, messages, (self.now)()).await
        })
    }

    // dispatch_success_handlers(response, cache_hit=False, start_time=None, end_time=None, prefer_async_handlers=True)
    fn dispatch_success<'call>(
        &'call self,
        _request_data: &'call JsonObject,
        response: JsonObject,
    ) -> CleanupFuture<'call, Result<(), CleanupError>> {
        Box::pin(async move {
            let Some(logged) = self.logged.as_ref() else {
                return Ok(());
            };
            let runtime =
                Handle::try_current().map_err(|error| CleanupError::Port(error.to_string()))?;
            let state = Arc::clone(&logged.state);
            let handler = Arc::clone(&logged.success);
            let request = SuccessRequest {
                result: SuccessResult::Chat(Json::Object(response)),
                start_time: None,
                end_time: None,
                cache_hit: Some(false),
                prefer_async_handlers: true,
                standard_logging_object: None,
                guardrail_snapshot: None,
            };
            // a std MutexGuard cannot cross the dispatch's awaits, so a blocking thread holds it while the dispatch runs
            self.tracker
                .spawn_blocking(move || {
                    let mut correlation = CorrelationContext::default();
                    let mut locked = state.lock().unwrap_or_else(PoisonError::into_inner);
                    let success = SuccessHandler::from(handler.as_ref());
                    runtime.block_on(dispatch_success_handlers(
                        &success,
                        &mut locked,
                        &mut correlation,
                        &request,
                    ));
                })
                .await
                .map_err(|error| CleanupError::Port(error.to_string()))
        })
    }
}

mod tests;
