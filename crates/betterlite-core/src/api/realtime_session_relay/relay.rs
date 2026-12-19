use std::error::Error;

use async_trait::async_trait;
use futures_util::future::{Either, select};
use tokio_util::sync::CancellationToken;

use crate::api::realtime_backend_relay::RealtimeBackendRelay;
use crate::api::realtime_backend_relay::error::RealtimeRelayError;
use crate::api::realtime_backend_relay::relay::RelayExit;
use crate::api::realtime_backend_relay::relay::finish;
use crate::api::realtime_backend_relay::relay::receive;
use crate::api::realtime_backend_relay::source::RealtimeBackendSource;
use crate::api::realtime_backend_transport::protocol::RealtimeSessionRelay;
use crate::api::realtime_backend_transport::protocol::SessionRelay;
use crate::api::realtime_client_relay::RealtimeClientRelay;
use crate::api::realtime_contracts::config::BaseRealtimeConfig;
use crate::api::realtime_contracts::transport::RealtimeMessage;
use crate::api::realtime_session_state::RealtimeStreaming;

use super::RealtimeRelay;
use super::backend::backend_turn;
use super::client::client_turn;
use super::error::RealtimeSessionRelayError;

// What one select step produced: a backend outcome, a client frame, or the ending that cancellation and a lost client share
enum RelayEvent<ConfigError, CallbackError>
where
    ConfigError: Error + 'static,
    CallbackError: Error + 'static,
{
    Backend(Result<RealtimeMessage, RealtimeRelayError<ConfigError, CallbackError>>),
    Client(String),
    Ended,
}

#[async_trait]
impl<Config, CallbackError> RealtimeSessionRelay for RealtimeRelay<'_, Config, CallbackError>
where
    Config: BaseRealtimeConfig,
    CallbackError: Error + Send + Sync + 'static,
{
    type Error = RealtimeSessionRelayError<Config::Error, CallbackError>;

    // The backend is polled before the client each step, and cancellation ends whichever read is pending
    async fn relay(&mut self, session: SessionRelay<'_>) -> Result<(), Self::Error> {
        let SessionRelay {
            state,
            source,
            cancellation,
        } = session;
        let Some(mut upstream) = source else {
            return Err(RealtimeSessionRelayError::NoSource);
        };
        let mut reading_client = true;
        loop {
            let ended = match self
                .next_event(state, &mut *upstream, cancellation, reading_client)
                .await
            {
                RelayEvent::Backend(received) => backend_turn(self, state, received).await?,
                RelayEvent::Client(message) => {
                    client_turn(self, state, &message, &mut reading_client).await?
                }
                RelayEvent::Ended => Some(RelayExit::Cancelled),
            };
            if let Some(exit) = ended {
                self.settle(state, exit).await?;
                return Ok(());
            }
        }
    }
}

impl<Config, CallbackError> RealtimeRelay<'_, Config, CallbackError>
where
    Config: BaseRealtimeConfig,
    CallbackError: Error + Send + 'static,
{
    // One select step: the backend read first, then the client frame, with cancellation and a lost client both ending the session
    async fn next_event(
        &self,
        state: &mut RealtimeStreaming,
        source: &mut (dyn RealtimeBackendSource + '_),
        cancellation: &CancellationToken,
        reading_client: bool,
    ) -> RelayEvent<Config::Error, CallbackError> {
        let backend = receive::<Config, CallbackError>(source, cancellation);
        if !reading_client {
            return RelayEvent::Backend(backend.await);
        }
        let client = async {
            let mut step = RealtimeClientRelay {
                state: &mut *state,
                provider: self.provider.as_deref(),
                guardrails: self.guardrails,
                callbacks: self.callbacks.clone(),
                redactor: self.redactor,
            };
            cancellation
                .run_until_cancelled(step.receive_client_message())
                .await
        };
        match select(Box::pin(backend), Box::pin(client)).await {
            Either::Left((received, _client)) => RelayEvent::Backend(received),
            Either::Right((client_event, _backend)) => client_event
                .flatten()
                .map_or(RelayEvent::Ended, RelayEvent::Client),
        }
    }

    // B1008's finish decides the client's close; the cancellation ending flushes and logs, then closes nothing and answers Ok
    async fn settle(
        &self,
        state: &mut RealtimeStreaming,
        exit: RelayExit<Config::Error, CallbackError>,
    ) -> Result<(), RealtimeSessionRelayError<Config::Error, CallbackError>> {
        let outcome = {
            let mut backend = RealtimeBackendRelay {
                state: &mut *state,
                provider: self.provider.as_deref(),
                guardrails: self.guardrails,
                callbacks: self.callbacks.clone(),
                failure_dispatch: self.failure_dispatch,
            };
            finish(&mut backend, exit)
        };
        match outcome {
            Ok(close) => {
                let mut client = RealtimeClientRelay {
                    state,
                    provider: self.provider.as_deref(),
                    guardrails: self.guardrails,
                    callbacks: self.callbacks.clone(),
                    redactor: self.redactor,
                };
                client.close_client(&close).await;
                Ok(())
            }
            Err(RealtimeRelayError::Cancelled) => Ok(()),
            Err(error) => Err(RealtimeSessionRelayError::Relay(error)),
        }
    }
}
