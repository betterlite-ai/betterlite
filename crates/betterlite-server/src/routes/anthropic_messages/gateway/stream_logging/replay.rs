use std::sync::{Arc, Mutex, PoisonError};

use betterlite_core::api::messages_stream_logging::MessagesStreamLogging;
use betterlite_core::api::messages_stream_restamp::replay::{
    CachedMessagesReplay, CachedStreamLogging,
};
use betterlite_core::caching::hit_callbacks::context::CACHING_DETAILS;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_sdk::router_call_contract::GenericRequest;

use super::{GatewayStreamSeams, stream_port};
use crate::spend::payload::cache::PRESET_CACHE_KEY;
use crate::state::ServerState;

pub(crate) struct ReplayLog {
    state: Option<Arc<Mutex<LoggingState>>>,
    port: Option<(
        Arc<GatewayStreamSeams>,
        MessagesStreamLogging<GatewayStreamSeams>,
    )>,
}

// A cached refusal can hand the same request log to a billable provider attempt.
pub(in super::super) fn clear_cache_hit(state: &Mutex<LoggingState>) {
    let mut held = state.lock().unwrap_or_else(PoisonError::into_inner);
    let details = &mut held.model_call_details;
    details.shift_remove("cache_hit");
    if details.shift_remove(CACHING_DETAILS).is_some() {
        details.shift_remove("original_response");
        if let Some(Json::Object(params)) = details.get_mut("litellm_params") {
            params.shift_remove(PRESET_CACHE_KEY);
        }
        held.litellm_params.shift_remove(PRESET_CACHE_KEY);
    }
}

impl CachedStreamLogging for ReplayLog {
    fn stamp_cache_hit(&self) {
        // The stream object's slot stays empty until the worker takes the request state.
        if let Some(state) = &self.state {
            let mut held = state.lock().unwrap_or_else(PoisonError::into_inner);
            held.model_call_details
                .insert("cache_hit".to_owned(), Json::Bool(true));
            // A cached fallback has no upstream exchange of its own.
            held.upstream_request = None;
            held.httpx_response = None;
        }
    }

    fn bill_cached_chunks(&self, collected_chunks: Vec<Vec<u8>>) {
        if let Some((seams, port)) = &self.port {
            seams.bill(port, collected_chunks, false);
        }
    }
}

pub(crate) fn from_events(
    server: &ServerState,
    request: GenericRequest,
    events: Vec<String>,
) -> CachedMessagesReplay<ReplayLog> {
    let state = request.logging.map(|handle| handle.state);
    let port = state.as_ref().and_then(|logging| {
        // Only model and speed affect Anthropic assembly. Deployment credentials stay out of the log.
        let mut body = request.args;
        body.retain(|name, _| matches!(name.as_str(), "model" | "speed"));
        stream_port(
            &server.shared,
            Arc::clone(logging),
            Arc::clone(&server.redactor),
            body,
        )
    });
    let log = ReplayLog { state, port };
    log.stamp_cache_hit();
    CachedMessagesReplay::new(events, log)
}
