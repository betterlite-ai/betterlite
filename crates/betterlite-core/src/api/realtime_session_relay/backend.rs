use std::error::Error;

use crate::api::realtime_backend_relay::RealtimeBackendRelay;
use crate::api::realtime_backend_relay::error::RealtimeRelayError;
use crate::api::realtime_backend_relay::relay::RelayExit;
use crate::api::realtime_backend_relay::relay::step;
use crate::api::realtime_backend_relay::source::RelayReceiveError;
use crate::api::realtime_contracts::config::BaseRealtimeConfig;
use crate::api::realtime_contracts::transport::RealtimeMessage;
use crate::api::realtime_session_state::RealtimeStreaming;

use super::RealtimeRelay;
use super::error::RealtimeSessionRelayError;

// One backend step over the state, carrying the failure dispatch a refused or failed upstream needs
pub(super) fn backend_relay<'step, Config, CallbackError>(
    relay: &'step RealtimeRelay<'_, Config, CallbackError>,
    state: &'step mut RealtimeStreaming,
) -> RealtimeBackendRelay<'step, Config, CallbackError>
where
    Config: BaseRealtimeConfig,
    CallbackError: Error + Send + 'static,
{
    RealtimeBackendRelay {
        state,
        provider: relay.provider.as_deref(),
        guardrails: relay.guardrails,
        callbacks: relay.callbacks.clone(),
        failure_dispatch: relay.failure_dispatch,
    }
}

// One received backend outcome: a frame runs B1008's step, and a close, cancellation or step failure comes back for finish
pub(super) async fn backend_turn<Config, CallbackError>(
    relay: &RealtimeRelay<'_, Config, CallbackError>,
    state: &mut RealtimeStreaming,
    received: Result<RealtimeMessage, RealtimeRelayError<Config::Error, CallbackError>>,
) -> Result<
    Option<RelayExit<Config::Error, CallbackError>>,
    RealtimeSessionRelayError<Config::Error, CallbackError>,
>
where
    Config: BaseRealtimeConfig,
    CallbackError: Error + Send + 'static,
{
    let message = match received {
        Ok(message) => message,
        Err(RealtimeRelayError::Receive(RelayReceiveError::Closed(closed))) => {
            return Ok(Some(RelayExit::Closed(closed)));
        }
        Err(RealtimeRelayError::Cancelled) => return Ok(Some(RelayExit::Cancelled)),
        Err(error) => return Ok(Some(RelayExit::Failed(error))),
    };
    let mut backend = backend_relay(relay, state);
    match step(&mut backend, message).await {
        Ok(()) => Ok(None),
        Err(error) => Ok(Some(RelayExit::Failed(error))),
    }
}
