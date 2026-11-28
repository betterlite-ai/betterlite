use std::error::Error;

use crate::api::realtime_backend_relay::relay::RelayExit;
use crate::api::realtime_client_relay::RealtimeClientRelay;
use crate::api::realtime_contracts::close::ClientLoopExit;
use crate::api::realtime_contracts::config::BaseRealtimeConfig;
use crate::api::realtime_session_state::RealtimeStreaming;

use super::RealtimeRelay;
use super::error::RealtimeSessionRelayError;

// One client step over the state, sharing the provider, callbacks and redactor the loop was built with
pub(super) fn client_relay<'step, Config, CallbackError>(
    relay: &'step RealtimeRelay<'_, Config, CallbackError>,
    state: &'step mut RealtimeStreaming,
) -> RealtimeClientRelay<'step, Config, CallbackError>
where
    Config: BaseRealtimeConfig,
    CallbackError: Error + Send + 'static,
{
    RealtimeClientRelay {
        state,
        provider: relay.provider.as_deref(),
        guardrails: relay.guardrails,
        callbacks: relay.callbacks.clone(),
        redactor: relay.redactor,
    }
}

// One client frame through B1009's step: a backend-closed answer stops client reads, and a broken client ends the session as a disconnect
pub(super) async fn client_turn<Config, CallbackError>(
    relay: &RealtimeRelay<'_, Config, CallbackError>,
    state: &mut RealtimeStreaming,
    message: &str,
    reading_client: &mut bool,
) -> Result<
    Option<RelayExit<Config::Error, CallbackError>>,
    RealtimeSessionRelayError<Config::Error, CallbackError>,
>
where
    Config: BaseRealtimeConfig,
    CallbackError: Error + Send + 'static,
{
    let exit = client_relay(relay, state).client_step(message).await;
    match exit {
        None => Ok(None),
        Some(ClientLoopExit::BackendClosed) => {
            *reading_client = false;
            Ok(None)
        }
        Some(ClientLoopExit::ClientDisconnected) => Ok(Some(RelayExit::Cancelled)),
    }
}
