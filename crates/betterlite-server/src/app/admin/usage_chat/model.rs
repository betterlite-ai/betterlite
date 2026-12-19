use std::future::{Future, ready};
use std::sync::Arc;

use betterlite_models::resolution::ResolutionError;
use betterlite_openai::chat::deployment::DeploymentError;
use betterlite_openai::stream::SseError;
use betterlite_openai::stream::chunk::ChunkError;
use betterlite_redact::error::RedactionError;
use betterlite_sdk::call_wrapper::error::CallError;
use futures_util::Stream;
use rand::rngs::SysError;
use thiserror::Error;

use crate::routes::chat::streaming::ChatCalls;
use crate::server::error::ChatCallsError;
use crate::usage_ai_chat::model::{ModelReply, ModelRequest, UsageChatModel};

use super::client::Client;
use super::{stream, wire};

#[derive(Clone)]
pub(super) struct SdkUsageChatModel {
    pub(super) client: Result<Arc<Client>, Arc<SetupError>>,
}

#[derive(Debug, Error)]
pub(super) enum SetupError {
    #[error("provider initialization failed")]
    Transport(#[from] Box<ChatCallsError>),
    #[error("could not initialize the random source")]
    Random(#[from] SysError),
    #[error("could not initialize redaction")]
    Redaction(#[from] RedactionError),
}

#[derive(Debug, Error)]
pub(super) enum CompletionError {
    #[error("the usage chat client is unavailable")]
    Setup(#[from] Arc<SetupError>),
    #[error("could not initialize redaction")]
    Redaction(#[from] RedactionError),
    #[error("the requested model could not be resolved")]
    Resolve(#[from] ResolutionError),
    #[error("the provider could not be configured")]
    Deployment(#[from] DeploymentError),
    #[error("the SDK completion failed")]
    Call(#[from] Box<CallError>),
    #[error("invalid usage chat completion data")]
    Json(#[from] serde_json::Error),
    #[error("invalid provider stream")]
    Event(#[from] SseError),
    #[error("invalid provider chunk")]
    Chunk(#[from] ChunkError),
    #[error("the model returned an unexpected completion")]
    Unexpected,
}

impl UsageChatModel for SdkUsageChatModel {
    type Error = CompletionError;

    async fn complete(&self, request: &ModelRequest<'_>) -> Result<ModelReply, Self::Error> {
        let client = self.client.as_ref().map_err(Arc::clone)?;
        let args = wire::arguments(request, false)?;
        let calls = Arc::<ChatCalls>::clone(&client.calls);
        let outcome = Box::pin(client.invoke(request.model, args, calls)).await?;
        wire::reply(outcome)
    }

    fn stream(
        &self,
        request: &ModelRequest<'_>,
    ) -> impl Future<
        Output = Result<impl Stream<Item = Result<String, Self::Error>> + Send, Self::Error>,
    > + Send {
        ready(stream::open(self, request))
    }
}
