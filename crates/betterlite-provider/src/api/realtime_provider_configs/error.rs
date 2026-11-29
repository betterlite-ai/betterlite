use betterlite_core::api::vertex_chirp::error::ChirpAdapterError;
use betterlite_core::meta_muse_realtime::MuseProtocolError;
use betterlite_vertex::gemini_live_accounting::error::LiveAccountingError;
use betterlite_vertex::gemini_live_client::error::LiveClientError;
use betterlite_vertex::gemini_live_frames::error::LiveFrameError;
use betterlite_vertex::gemini_live_setup::error::LiveSetupError;
use betterlite_vertex::vertex_live::error::VertexLiveError;
use thiserror::Error;

// the Gemini, and Vertex Live, arm's failures: every step of the GeminiRealtimeConfig pipeline names its own
#[derive(Debug, Error)]
pub enum GeminiLiveError {
    #[error(transparent)]
    Setup(#[from] LiveSetupError),
    #[error(transparent)]
    Client(#[from] LiveClientError),
    #[error(transparent)]
    Frame(#[from] LiveFrameError),
    #[error(transparent)]
    Accounting(#[from] LiveAccountingError),
    #[error(transparent)]
    Vertex(#[from] VertexLiveError),
    #[error("the Gemini Realtime JSON could not be encoded")]
    Json {
        #[source]
        source: serde_json::Error,
    },
}

// the Meta arm's failures; its config methods take &mut self and the relay runs them one at a time, so a taken lock is reported instead of awaited on a sync path
#[derive(Debug, Error)]
pub enum MetaArmError {
    #[error(transparent)]
    Protocol(#[from] MuseProtocolError),
    #[error("the Meta realtime config is already handling a frame")]
    Busy,
}

// one error for the config B10213's executor calls, whatever arm answers it
#[derive(Debug, Error)]
pub enum ProviderRealtimeError {
    #[error(transparent)]
    Gemini(#[from] GeminiLiveError),
    #[error(transparent)]
    Chirp(#[from] ChirpAdapterError),
    #[error(transparent)]
    Meta(#[from] MetaArmError),
}
