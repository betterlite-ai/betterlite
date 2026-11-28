use std::error::Error;

use crate::api::realtime_backend_relay::relay::RelayExit;
use crate::api::realtime_client_relay::RealtimeClientRelay;
use crate::api::realtime_contracts::close::ClientLoopExit;
use crate::api::realtime_contracts::config::BaseRealtimeConfig;
use crate::api::realtime_session_state::RealtimeStreaming;

use super::RealtimeRelay;
use super::error::RealtimeSessionRelayError;

impl<Config, CallbackError> RealtimeRelay<'_, Config, CallbackError>
where
    Config: BaseRealtimeConfig,
    CallbackError: Error + Send + 'static,
{
    // One client step over the state, sharing the provider, callbacks and redactor the loop was built with
    pub(super) fn client_relay<'step>(
        &'step self,
        state: &'step mut RealtimeStreaming,
    ) -> RealtimeClientRelay<'step, Config, CallbackError> {
        RealtimeClientRelay {
            state,
            provider: self.provider.as_deref(),
            guardrails: self.guardrails,
            callbacks: self.callbacks.clone(),
            redactor: self.redactor,
        }
    }

    // One client frame through B1009's step: a backend-closed answer stops client reads, and a broken client ends the session as a disconnect
    pub(super) async fn client_turn(
        &self,
        state: &mut RealtimeStreaming,
        message: &str,
        reading_client: &mut bool,
    ) -> Result<
        Option<RelayExit<Config::Error, CallbackError>>,
        RealtimeSessionRelayError<Config::Error, CallbackError>,
    > {
        let exit = self.client_relay(state).client_step(message).await;
        match exit {
            None => Ok(None),
            Some(ClientLoopExit::BackendClosed) => {
                *reading_client = false;
                Ok(None)
            }
            Some(ClientLoopExit::ClientDisconnected) => Ok(Some(RelayExit::Cancelled)),
        }
    }
}
