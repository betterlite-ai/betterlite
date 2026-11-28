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

impl<Config, CallbackError> RealtimeRelay<'_, Config, CallbackError>
where
    Config: BaseRealtimeConfig,
    CallbackError: Error + Send + 'static,
{
    // One backend step over the state, carrying the failure dispatch a refused or failed upstream needs
    pub(super) fn backend_relay<'step>(
        &'step self,
        state: &'step mut RealtimeStreaming,
    ) -> RealtimeBackendRelay<'step, Config, CallbackError> {
        RealtimeBackendRelay {
            state,
            provider: self.provider.as_deref(),
            guardrails: self.guardrails,
            callbacks: self.callbacks.clone(),
            failure_dispatch: self.failure_dispatch,
        }
    }

    // One received backend outcome: a frame runs B1008's step, and a close, cancellation or step failure comes back for finish
    pub(super) async fn backend_turn(
        &self,
        state: &mut RealtimeStreaming,
        received: Result<RealtimeMessage, RealtimeRelayError<Config::Error, CallbackError>>,
    ) -> Result<
        Option<RelayExit<Config::Error, CallbackError>>,
        RealtimeSessionRelayError<Config::Error, CallbackError>,
    > {
        let message = match received {
            Ok(message) => message,
            Err(RealtimeRelayError::Receive(RelayReceiveError::Closed(closed))) => {
                return Ok(Some(RelayExit::Closed(closed)));
            }
            Err(RealtimeRelayError::Cancelled) => return Ok(Some(RelayExit::Cancelled)),
            Err(error) => return Ok(Some(RelayExit::Failed(error))),
        };
        let mut relay = self.backend_relay(state);
        match step(&mut relay, message).await {
            Ok(()) => Ok(None),
            Err(error) => Ok(Some(RelayExit::Failed(error))),
        }
    }
}
