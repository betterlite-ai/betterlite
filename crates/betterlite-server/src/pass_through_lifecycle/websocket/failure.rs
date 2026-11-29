use std::sync::{Mutex, PoisonError};

use betterlite_core::api::request_destination::RequestData;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::call::RelayCall;
use super::finish::{final_close, socket_of};
use super::session::Session;
use super::{ClientSocket, ConnectError, SocketError, WebSocketRelay, WebSocketRelayError};
use crate::lens_access::error::failure_text;
use crate::pass_through_lifecycle::request_prep::errors::PassThroughError;
use crate::pass_through_lifecycle::request_prep::types::FailureCause;
use crate::passthrough::failure_payload::build_failure_payload;
use crate::passthrough::request_context::PassthroughLoggingObj;
use crate::passthrough::websocket::client_socket_is_open;

// litellm.constants.MAXIMUM_TRACEBACK_LINES_TO_LOG, whose env override betterlite never reads
const TRACEBACK_LINES_TO_LOG: usize = 100;
const REJECTED_MESSAGE: &str = "server rejected WebSocket connection: HTTP ";
const REJECTED_REASON: &str = "Upstream connection rejected";
const UNEXPECTED_REASON: &str = "WebSocket passthrough error";
const REJECTED_DETAIL: &str = "upstream rejected WebSocket connection";
const UNEXPECTED_DETAIL: &str = "unexpected error while proxying WebSocket";
const FAILURE_CLOSE_CODE: u16 = 1011;

// the two failure arms LiteLLM's except clauses separate: websockets' InvalidStatus and everything else
pub(super) enum SessionFailure {
    Rejected { status: u16 },
    Unexpected(String),
}

impl From<ConnectError> for SessionFailure {
    fn from(error: ConnectError) -> Self {
        match error {
            ConnectError::Rejected { status } => Self::Rejected { status },
            ConnectError::Failed(message) => Self::Unexpected(message),
        }
    }
}

impl From<SocketError> for SessionFailure {
    fn from(error: SocketError) -> Self {
        Self::Unexpected(error.message)
    }
}

impl From<PassThroughError> for SessionFailure {
    fn from(error: PassThroughError) -> Self {
        Self::Unexpected(failure_text(&error))
    }
}

impl WebSocketRelay {
    pub(super) async fn report_failure(
        &self,
        call: &RelayCall<'_>,
        failure: SessionFailure,
        session: Option<&Mutex<Session>>,
        endpoint: &str,
    ) -> Result<(), WebSocketRelayError> {
        let (rejected, message) = match failure {
            SessionFailure::Rejected { status } => (true, format!("{REJECTED_MESSAGE}{status}")),
            SessionFailure::Unexpected(message) => (false, message),
        };
        let (reason, detail) = if rejected {
            (REJECTED_REASON, REJECTED_DETAIL)
        } else {
            (UNEXPECTED_REASON, UNEXPECTED_DETAIL)
        };
        tracing::error!("WebSocket passthrough ({endpoint}): {detail}");
        let trace = message
            .lines()
            .take(TRACEBACK_LINES_TO_LOG)
            .collect::<Vec<&str>>()
            .join("\n");
        let request_payload = session.map_or_else(JsonMap::new, failure_payload);
        let hooked = self.deps.hooks.post_call_failure_hook(
            call.auth,
            &FailureCause::Other(message),
            request_payload,
            Some(trace),
        );
        if let Err(error) = hooked {
            final_close(call.client).await;
            return Err(WebSocketRelayError::FailureHook(error));
        }
        close_failed(call.client, reason).await;
        final_close(call.client).await;
        Ok(())
    }
}

// the failure hook runs before this close, so a hook that fails leaves only the finally close to run
async fn close_failed(client: &dyn ClientSocket, reason: &str) {
    if !client_socket_is_open(socket_of(client)) {
        return;
    }
    if let Err(error) = client.close(FAILURE_CLOSE_CODE, reason).await {
        tracing::error!("the WebSocket client could not be closed after a failure: {error}");
    }
}

// LiteLLM's request_payload: the kwargs copy plus the logging object, with the Vertex model and provider on top
fn failure_payload(session: &Mutex<Session>) -> JsonMap {
    let locked = session.lock().unwrap_or_else(PoisonError::into_inner);
    let details = locked
        .logging
        .object
        .read(&mut |state| state.model_call_details.clone())
        .unwrap_or_default();
    let logging_obj = PassthroughLoggingObj {
        model_call_details: details,
    };
    let payload = build_failure_payload(
        Some(&locked.overrides),
        Some(&locked.kwargs),
        Some(&logging_obj),
        None,
        None,
    );
    drop(locked);
    encode_payload(payload)
}

// Python hands the failure hook a dict of JSON values; the hook takes the same text as a plain map
fn encode_payload(payload: RequestData) -> JsonMap {
    payload
        .into_iter()
        .map(|(name, value)| (name, serde_json::to_value(value).unwrap_or_default()))
        .collect()
}
