use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use betterlite_core::api::realtime_contracts::error::WebSocketError;
use betterlite_core::api::realtime_contracts::transport::{RealtimeBackend, RealtimeMessage};
use betterlite_core::api::vertex_chirp::factory::ChirpBackendFactory;
use betterlite_core::api::vertex_chirp::target::{
    AccessTokenResolver as CoreTokenResolver, SpeechStreamingTarget,
};
use betterlite_vertex::chirp_backend::error::ChirpBackendError;
use betterlite_vertex::chirp_backend::lifecycle::{ChirpBackend, ChirpClock, SpeechClientFactory};
use betterlite_vertex::chirp_stream::client::{
    ClientFuture, SpeechStreamingClient, open_speech_client,
};
use betterlite_vertex::chirp_stream::error::ChirpStreamError;
use betterlite_vertex::chirp_stream::target::{
    AccessTokenError as StreamTokenError, AccessTokenFuture as StreamTokenFuture,
    AccessTokenResolver as StreamTokenResolver, SpeechStreamingTarget as StreamTarget,
};
use secrecy::SecretString;

// betterlite-vertex's ChirpBackend behind the transport trait B2457's relay drives
pub struct ChirpSession(pub ChirpBackend);

#[async_trait]
impl RealtimeBackend for ChirpSession {
    async fn send(&mut self, message: RealtimeMessage) -> Result<(), WebSocketError> {
        let sent = match message {
            RealtimeMessage::Text(text) => self.0.send(&text).await,
            RealtimeMessage::Binary(audio) => self.0.send_audio(audio).await,
        };
        sent.map_err(websocket_error)
    }

    async fn recv(&mut self, _decode: Option<bool>) -> Result<RealtimeMessage, WebSocketError> {
        self.0
            .recv()
            .await
            .map(RealtimeMessage::Text)
            .map_err(websocket_error)
    }

    async fn close(&mut self) -> Result<(), WebSocketError> {
        self.0.close().await;
        Ok(())
    }
}

// a ChirpBackendError keeps its text, so the relay reports what the speech stream failed on
fn websocket_error(error: ChirpBackendError) -> WebSocketError {
    WebSocketError {
        message: error.to_string(),
    }
}

// the SDK's own streaming client, the one LiteLLM's grpc channel opens over the target host
pub struct SdkSpeechClients;

impl SpeechClientFactory for SdkSpeechClients {
    // the real SDK channel only answers on a live Google endpoint, so a test never reaches it
    #[cfg_attr(test, mutants::skip)]
    fn open<'client>(
        &'client self,
        target: &'client StreamTarget,
        token: SecretString,
    ) -> ClientFuture<'client, Result<Arc<dyn SpeechStreamingClient>, ChirpStreamError>> {
        Box::pin(async move {
            let client: Arc<dyn SpeechStreamingClient> =
                Arc::new(open_speech_client(target, token).await?);
            Ok(client)
        })
    }
}

// the process's monotonic instant, the clock the stream rotation policy reads
pub struct SystemChirpClock;

impl ChirpClock for SystemChirpClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

// the production SpeechClientFactory and ChirpClock, or the fakes a test hands in
#[derive(Clone)]
pub struct ChirpBackends {
    clients: Arc<dyn SpeechClientFactory>,
    clock: Arc<dyn ChirpClock>,
}

impl ChirpBackends {
    #[must_use]
    pub fn new(clients: Arc<dyn SpeechClientFactory>, clock: Arc<dyn ChirpClock>) -> Self {
        Self { clients, clock }
    }

    #[must_use]
    pub fn production() -> Self {
        Self::new(Arc::new(SdkSpeechClients), Arc::new(SystemChirpClock))
    }
}

impl ChirpBackendFactory for ChirpBackends {
    type Backend = ChirpSession;

    fn open(&self, target: SpeechStreamingTarget) -> Self::Backend {
        let token: Arc<dyn StreamTokenResolver> =
            Arc::new(CoreTokenBridge(Arc::clone(&target.token)));
        let converted = StreamTarget {
            api_endpoint: target.api_endpoint,
            recognizer: target.recognizer,
            token,
        };
        ChirpSession(ChirpBackend::new(
            converted,
            Arc::clone(&self.clients),
            Arc::clone(&self.clock),
        ))
    }
}

// core's target and the speech SDK's are separate structs with separate traits, so the resolver crosses over here
struct CoreTokenBridge(Arc<dyn CoreTokenResolver>);

impl StreamTokenResolver for CoreTokenBridge {
    fn resolve_access_token(&self) -> StreamTokenFuture<'_> {
        Box::pin(async move {
            self.0
                .resolve_access_token()
                .await
                .map_err(|_source| StreamTokenError)
        })
    }
}
