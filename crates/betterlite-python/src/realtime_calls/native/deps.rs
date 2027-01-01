use std::convert::Infallible;
use std::sync::Arc;

use betterlite_bedrock::agentcore_stream::UuidV4;
use betterlite_bedrock::realtime_transport::runtime::SdkRuntime;
use betterlite_core::api::realtime_backend_transport::protocol::ClientHandle;
use betterlite_core::api::realtime_guardrails::callback::RealtimeGuardrail;
use betterlite_core::api::realtime_session_logging::PreCallSettings;
use betterlite_core::api::realtime_session_logging::RealtimeLoggingObject;
use betterlite_core::api::realtime_session_logging::RealtimeLoggingParts;
use betterlite_core::api::realtime_session_logging::queue::RealtimeLogQueue;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::CorrelationContext;
use betterlite_provider::api::realtime_websocket_session::RealtimeLoggingPorts;
use betterlite_provider::api::realtime_websocket_session::RealtimeSessionDeps;
use tokio_util::sync::CancellationToken;

use super::super::credentials::ChainCredentials;
use super::super::session::RealtimeSession;

// B10215's object, its queue and the object's failure dispatch, over the state one call recorded
#[cfg_attr(test, mutants::skip)]
pub(crate) fn logging_ports(
    session: &RealtimeSession,
    state: LoggingState,
    correlation: CorrelationContext,
) -> RealtimeLoggingPorts {
    let object = RealtimeLoggingObject::new(RealtimeLoggingParts {
        lifecycle: Arc::clone(&session.lifecycle),
        registry: Arc::clone(&session.callbacks),
        redactor: Arc::clone(&session.redactor),
        pre_call: PreCallSettings::default(),
        input_callbacks: session.input_callbacks.clone(),
        state,
        correlation,
    });
    RealtimeLoggingPorts {
        logging: Box::new(object.clone()),
        worker: Some(Box::new(RealtimeLogQueue {
            worker: Arc::clone(&session.worker),
        })),
        failure: Box::new(object),
    }
}

// B10213's relay reads the session's dialer, the call's client handle, its logging ports and its own cancellation
#[cfg_attr(test, mutants::skip)]
pub(crate) fn session_deps<'deps>(
    session: &'deps RealtimeSession,
    handle: ClientHandle,
    logging_session_id: &'deps str,
    logging: RealtimeLoggingPorts,
    cancellation: CancellationToken,
) -> RealtimeSessionDeps<'deps, Infallible, SdkRuntime, ChainCredentials> {
    let guardrails: &[&dyn RealtimeGuardrail<Error = Infallible>] = &[];
    RealtimeSessionDeps {
        dialer: Arc::clone(&session.dialer),
        client: handle,
        logging_session_id,
        logged_event_types: session.logged_event_types.clone(),
        guardrails,
        callbacks: Vec::new(),
        redactor: session.redactor.as_ref(),
        verification: session.verification.clone(),
        max_message_size_bytes: session.max_message_size_bytes,
        cancellation,
        bedrock_scope: Arc::default(),
        bedrock_runtime: &session.bedrock_runtime,
        bedrock_credentials: &session.bedrock_credentials,
        ids: Box::new(UuidV4),
        logging,
    }
}
