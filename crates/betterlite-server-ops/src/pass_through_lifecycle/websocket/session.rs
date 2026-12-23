use std::sync::{Arc, Mutex, PoisonError};

use betterlite_core::api::request_principal_metadata::Metadata;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;

use super::call::RelayView;
use crate::pass_through_lifecycle::request_prep::logging::PassThroughLoggingObject;
use betterlite_server_passthrough::pass_through_logging::success_completion::state::PassThroughRequestState;
use betterlite_server_passthrough::passthrough::request_context::PassThroughKwargs;
use betterlite_server_passthrough::passthrough::vertex_setup::extract_vertex_setup_model;
use betterlite_server_passthrough::passthrough::websocket::{
    json_object_frame, resolved_vertex_live_setup,
};

pub(super) const VERTEX_LIVE_MARKER: &str = "/vertex_ai/live";
const CLIENT_PROVIDER: &str = "vertex_ai-language-models";
const CLIENT_DETAILS_PROVIDER: &str = "vertex_ai";
const SERVER_PROVIDER: &str = "vertex_ai_language_models";
const SETUP_KEY: &str = "setup";
const MODEL_KEY: &str = "model";
const PROVIDER_KEY: &str = "custom_llm_provider";

// everything both forwarding loops write and the success completion reads, behind one lock no await holds
pub(super) struct Session {
    pub(super) upstream_headers: IndexMap<String, String>,
    pub(super) logging: Arc<PassThroughLoggingObject>,
    pub(super) kwargs: PassThroughKwargs,
    pub(super) overrides: Metadata,
    pub(super) messages: Vec<JsonMap>,
    pub(super) setup_frame_seen: bool,
    pub(super) model: String,
    pub(super) start_time: DateTime<FixedOffset>,
    pub(super) state: PassThroughRequestState,
}

// forward_client_to_upstream's Vertex Live read: a setup frame names the model the session logs under
pub(super) fn note_client_text(session: &Mutex<Session>, view: &RelayView<'_>, text: &str) {
    let Some(endpoint) = view.vertex_endpoint else {
        return;
    };
    tracing::debug!(
        "WebSocket passthrough ({endpoint}): Processing client message for model extraction"
    );
    let Some(message) = json_object_frame(text.as_bytes()) else {
        log_unreadable_client_message(endpoint, text);
        return;
    };
    let Some(setup) = message.get(SETUP_KEY) else {
        tracing::debug!(
            "WebSocket passthrough ({endpoint}): Client message does not contain setup data"
        );
        return;
    };
    tracing::debug!(
        "WebSocket passthrough ({endpoint}): Found setup data in client message: {setup}"
    );
    let Some(setup_object) = setup
        .as_object()
        .filter(|object| object.contains_key(MODEL_KEY))
    else {
        tracing::debug!(
            "WebSocket passthrough ({endpoint}): Setup data does not contain model field: {setup}"
        );
        return;
    };
    let rewriter = view
        .rewriter
        .map(|rewrite| -> &dyn Fn(&str) -> String { rewrite });
    let resolved = resolved_vertex_live_setup(setup_object, rewriter);
    if let Some(model) = extract_vertex_setup_model(&resolved) {
        record_client_model(session, endpoint, &model);
    } else {
        tracing::warn!(
            "WebSocket passthrough ({endpoint}): Failed to extract model from client setup data: {setup}"
        );
    }
}

// the only effect is which debug line a bad frame gets, and no test reads a log line
#[cfg_attr(test, mutants::skip)]
fn log_unreadable_client_message(endpoint: &str, text: &str) {
    match serde_json::from_str::<Json>(text) {
        Ok(_message) => tracing::debug!(
            "WebSocket passthrough ({endpoint}): Client message does not contain setup data"
        ),
        Err(error) => tracing::debug!(
            "WebSocket passthrough ({endpoint}): Client message is not a valid setup message: {error}"
        ),
    }
}

// forward_upstream_to_client's Vertex Live read: the first JSON object frame answers the setup, and is not kept
pub(super) fn note_server_frame(session: &Mutex<Session>, view: &RelayView<'_>, frame: &[u8]) {
    let Some(message) = json_object_frame(frame) else {
        return;
    };
    let Some(endpoint) = view.vertex_endpoint else {
        push_message(session, message);
        return;
    };
    if !first_setup_frame(session) {
        push_message(session, message);
        return;
    }
    if let Some(model) = extract_vertex_setup_model(&message) {
        let mut locked = session.lock().unwrap_or_else(PoisonError::into_inner);
        record_model(&mut locked, &model, SERVER_PROVIDER, SERVER_PROVIDER);
    } else {
        tracing::warn!(
            message = ?message,
            "WebSocket passthrough ({endpoint}): Failed to extract model from server setup response"
        );
    }
}

fn push_message(session: &Mutex<Session>, message: JsonMap) {
    session
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .messages
        .push(message);
}

// only a JSON object frame advances the counter LiteLLM keeps, so a leading binary frame leaves it at zero
fn first_setup_frame(session: &Mutex<Session>) -> bool {
    let mut locked = session.lock().unwrap_or_else(PoisonError::into_inner);
    let first = !locked.setup_frame_seen;
    locked.setup_frame_seen = true;
    drop(locked);
    first
}

fn record_client_model(session: &Mutex<Session>, endpoint: &str, model: &str) {
    let mut locked = session.lock().unwrap_or_else(PoisonError::into_inner);
    record_model(&mut locked, model, CLIENT_PROVIDER, CLIENT_DETAILS_PROVIDER);
    drop(locked);
    tracing::info!(
        "WebSocket passthrough ({endpoint}): Successfully extracted model '{model}' and set provider to 'vertex_ai' from client setup message"
    );
}

// LiteLLM writes kwargs, logging_obj.model and two model_call_details keys; kwargs is what the failure payload reads
fn record_model(session: &mut Session, model: &str, kwargs_provider: &str, details_provider: &str) {
    model.clone_into(&mut session.model);
    session
        .overrides
        .insert(MODEL_KEY.to_owned(), Json::Text(model.to_owned()));
    session.overrides.insert(
        PROVIDER_KEY.to_owned(),
        Json::Text(kwargs_provider.to_owned()),
    );
    session.logging.object.edit(&mut |state| {
        model.clone_into(&mut state.model);
        state
            .model_call_details
            .insert(MODEL_KEY.to_owned(), Json::Text(model.to_owned()));
        state.model_call_details.insert(
            PROVIDER_KEY.to_owned(),
            Json::Text(details_provider.to_owned()),
        );
    });
}
