use std::error::Error;

use thiserror::Error;

use crate::api::realtime_backend_relay::error::RealtimeRelayError;

// Every way the session ends other than through the steps themselves: no backend receiving half, or one of B1008's steps failing through finish
#[derive(Debug, Error)]
pub enum RealtimeSessionRelayError<ConfigError, CallbackError>
where
    ConfigError: Error + 'static,
    CallbackError: Error + 'static,
{
    #[error("the realtime backend websocket has no receiving half")]
    NoSource,
    #[error(transparent)]
    Relay(#[from] RealtimeRelayError<ConfigError, CallbackError>),
}
