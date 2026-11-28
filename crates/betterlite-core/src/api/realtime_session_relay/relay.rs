use std::error::Error;

use async_trait::async_trait;

use crate::api::realtime_backend_relay::error::RealtimeRelayError;
use crate::api::realtime_backend_relay::relay::RelayExit;
use crate::api::realtime_backend_relay::relay::finish;
use crate::api::realtime_backend_relay::relay::receive;
use crate::api::realtime_backend_relay::relay::step;
use crate::api::realtime_backend_relay::source::RelayReceiveError;
use crate::api::realtime_backend_transport::protocol::RealtimeSessionRelay;
use crate::api::realtime_backend_transport::protocol::SessionRelay;
use crate::api::realtime_contracts::close::ClientLoopExit;
use crate::api::realtime_contracts::config::BaseRealtimeConfig;
use crate::api::realtime_contracts::transport::RealtimeMessage;
use crate::api::realtime_session_state::RealtimeStreaming;

use super::RealtimeRelay;
use super::error::RealtimeSessionRelayError;

// What one client frame means for the select loop: keep reading, stop reading and drain the backend, or end the session
enum ClientProgress {
    Open,
    StopReading,
    Disconnected,
}

#[async_trait]
impl<Config, CallbackError> RealtimeSessionRelay for RealtimeRelay<'_, Config, CallbackError>
where
    Config: BaseRealtimeConfig,
    CallbackError: Error + Send + Sync + 'static,
{
    type Error = RealtimeSessionRelayError<Config::Error, CallbackError>;

    // One biased select drives both directions: cancellation first, then the backend, then the client while its side is open
    async fn relay(&mut self, session: SessionRelay<'_>) -> Result<(), Self::Error> {
        let SessionRelay {
            state,
            source,
            cancellation,
        } = session;
        let Some(mut source) = source else {
            return Err(RealtimeSessionRelayError::NoSource);
        };
        let mut reading_client = true;
        loop {
            if !reading_client {
                let received = receive::<Config, CallbackError>(&mut *source, cancellation).await;
                if self.backend_turn(state, received).await? {
                    return Ok(());
                }
                continue;
            }
            tokio::select! {
                biased;
                () = cancellation.cancelled() => {
                    self.settle(state, RelayExit::Cancelled).await?;
                    return Ok(());
                }
                received = receive::<Config, CallbackError>(&mut *source, cancellation) => {
                    if self.backend_turn(state, received).await? {
                        return Ok(());
                    }
                }
                message = async {
                    let mut client = self.client_relay(&mut *state);
                    client.receive_client_message().await
                } => {
                    match self.client_turn(state, message).await? {
                        ClientProgress::Open => {}
                        ClientProgress::StopReading => reading_client = false,
                        ClientProgress::Disconnected => {
                            self.settle(state, RelayExit::Cancelled).await?;
                            return Ok(());
                        }
                    }
                }
            }
        }
    }
}

impl<Config, CallbackError> RealtimeRelay<'_, Config, CallbackError>
where
    Config: BaseRealtimeConfig,
    CallbackError: Error + Send + 'static,
{
    // One received backend outcome: a frame runs B1008's step, every ending goes through finish, and true means the session is over
    async fn backend_turn(
        &self,
        state: &mut RealtimeStreaming,
        received: Result<RealtimeMessage, RealtimeRelayError<Config::Error, CallbackError>>,
    ) -> Result<bool, RealtimeSessionRelayError<Config::Error, CallbackError>> {
        let exit = match received {
            Ok(message) => {
                let stepped = {
                    let mut relay = self.backend_relay(state);
                    step(&mut relay, message).await
                };
                match stepped {
                    Ok(()) => return Ok(false),
                    Err(error) => RelayExit::Failed(error),
                }
            }
            Err(RealtimeRelayError::Receive(RelayReceiveError::Closed(closed))) => {
                RelayExit::Closed(closed)
            }
            Err(RealtimeRelayError::Cancelled) => RelayExit::Cancelled,
            Err(error) => RelayExit::Failed(error),
        };
        self.settle(state, exit).await?;
        Ok(true)
    }

    // One client frame through B1009's step: a missing frame is a disconnect, a backend-closed failure stops reading, and the rest keeps the loop going
    async fn client_turn(
        &self,
        state: &mut RealtimeStreaming,
        message: Option<String>,
    ) -> Result<ClientProgress, RealtimeSessionRelayError<Config::Error, CallbackError>> {
        let Some(message) = message else {
            return Ok(ClientProgress::Disconnected);
        };
        let exit = self.client_relay(state).client_step(&message).await;
        Ok(match exit {
            None => ClientProgress::Open,
            Some(ClientLoopExit::BackendClosed) => ClientProgress::StopReading,
            Some(ClientLoopExit::ClientDisconnected) => ClientProgress::Disconnected,
        })
    }

    // B1008's finish decides the client's close; the cancellation ending flushes and logs, then closes nothing and answers Ok
    async fn settle(
        &self,
        state: &mut RealtimeStreaming,
        exit: RelayExit<Config::Error, CallbackError>,
    ) -> Result<(), RealtimeSessionRelayError<Config::Error, CallbackError>> {
        let outcome = {
            let mut relay = self.backend_relay(state);
            finish(&mut relay, exit)
        };
        match outcome {
            Ok(close) => {
                self.client_relay(state).close_client(&close).await;
                Ok(())
            }
            Err(RealtimeRelayError::Cancelled) => Ok(()),
            Err(error) => Err(RealtimeSessionRelayError::Relay(error)),
        }
    }
}
