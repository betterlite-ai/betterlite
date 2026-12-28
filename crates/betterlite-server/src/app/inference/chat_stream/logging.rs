use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use betterlite_logging::logging_success::types::{SuccessRequest, SuccessResult};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use tokio::runtime::Handle;
use tokio_util::task::TaskTracker;

use super::assembly::{StreamBilling, assembled_chunks, summed_usage};
use super::{ChatParking, ProxySlotRelease};
use crate::app::inference::success_logging::dispatch::{SuccessEntry, spawn_success_dispatch};
use crate::guardrails::proxy_stream_wrapper::serve_log::{ParkedStreamLogging, fire};
use crate::routing::routing_baselines;
use crate::state::ServerState;
use crate::stream_cleanup::cleanup::DisconnectCleanup;
use crate::stream_cleanup::ports::{CleanupError, CleanupFuture, RequestLogging};
use rust_decimal::Decimal;

impl StreamBilling {
    pub(crate) async fn finish(self: &Arc<Self>, model: &str) -> Option<(JsonObject, Decimal)> {
        let billing = Arc::clone(self);
        let alias = model.to_owned();
        let tracker = &self.logging.tracker;
        let job = tracker.spawn_blocking(move || Handle::current().block_on(billing.bill(&alias)));
        job.await.unwrap_or_else(|error| {
            tracing::warn!(?error, "stream billing stopped");
            None
        })
    }
}

// The request's logging object and what logs it; B10346 hands the chat route's state in
pub(crate) struct LoggedRequest {
    pub(crate) state: Arc<Mutex<LoggingState>>,
    pub(crate) parking: Option<ChatParking>,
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
            .and_then(|logged| logged.parking.as_ref()?.1.as_deref())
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
            .and_then(|logged| logged.parking.as_ref()?.1.as_deref());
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
            let Some(logged) = &self.logged else {
                return Ok(None);
            };
            let chat = &logged.parking;
            let counter = chat.as_ref().map(|(tokens, _)| Arc::clone(tokens));
            let now = self.now;
            let records = chunks.to_vec();
            let prompt = messages.map(<[_]>::to_vec);
            let job = self.tracker.spawn_blocking(move || {
                let response =
                    assembled_chunks(&records, prompt.as_deref(), now(), counter.as_deref());
                Handle::current().block_on(response)
            });
            job.await.unwrap_or_else(|error| {
                tracing::warn!(?error, "stream assembly stopped, retaining reported usage");
                Ok(Some(summed_usage(chunks)))
            })
        })
    }

    // dispatch_success_handlers(response, cache_hit=False, start_time=None, end_time=None, prefer_async_handlers=True)
    fn dispatch_success<'call>(
        &'call self,
        _request_data: &'call JsonObject,
        response: JsonObject,
    ) -> CleanupFuture<'call, Result<(), CleanupError>> {
        let Some(logged) = self.logged.as_ref() else {
            return Box::pin(async { Ok(()) });
        };
        let request = SuccessRequest {
            result: SuccessResult::Chat(Json::Object(response)),
            start_time: None,
            end_time: None,
            cache_hit: Some(false),
            prefer_async_handlers: true,
            standard_logging_object: None,
            guardrail_snapshot: None,
        };
        let state = Arc::clone(&logged.state);
        let entry = SuccessEntry::Dispatch;
        let spawned = spawn_success_dispatch(&logged.success, &self.tracker, state, request, entry);
        Box::pin(async move {
            let task = spawned.map_err(|error| CleanupError::Port(error.to_string()))?;
            task.await
                .map_err(|error| CleanupError::Port(error.to_string()))
        })
    }
}

// B8605's cleanup on the server's tracker, releasing the v3 limiter's slot of this call id when the client leaves
pub(crate) fn disconnect_cleanup(
    server: &ServerState,
    logging: Arc<dyn RequestLogging>,
    call_id: &str,
) -> DisconnectCleanup<UserAPIKeyAuth> {
    DisconnectCleanup {
        logging,
        slots: Arc::new(ProxySlotRelease {
            logging: Arc::clone(&server.shared.proxy_logging),
            call_id: call_id.to_owned(),
        }),
        tracker: server.shared.http.tracker.clone(),
        disable_streaming_logging: server.config.sections.streaming_logging.disable,
    }
}

mod tests;
