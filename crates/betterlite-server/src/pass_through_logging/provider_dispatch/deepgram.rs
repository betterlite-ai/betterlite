use async_trait::async_trait;
use betterlite_core::api::media_relay_logging::deepgram::DeepgramListenRequest;
use betterlite_logging::passthrough_stream_logging::object::StreamLoggingObject;

use super::error::ProviderLogError;
use super::handler::ProviderLogOutcome;

// The Deepgram listen leaf prices through services B8931 owns, so B3606 calls it through this port.
#[async_trait]
pub trait DeepgramListenLogger: Send + Sync {
    async fn listen_outcome(
        &self,
        logging_obj: &StreamLoggingObject,
        request: &DeepgramListenRequest<'_>,
    ) -> Result<ProviderLogOutcome, ProviderLogError>;
}
