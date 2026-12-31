use std::sync::OnceLock;

use betterlite_core::api::speech_call::error::SpeechCallError;
use betterlite_core::api::speech_chat_bridge::{
    SpeechCompletionAnswer, SpeechCompletionCall, SpeechCompletionOutput, SpeechCompletions,
};
use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::deployment::request_params::merged_request;
use betterlite_openai::chat::deployment::vertex::{
    VertexChatAnswer, VertexChatCall, VertexChatFailure,
};
use betterlite_openai::chat::response::ChatResponse;
use betterlite_provider::operation::OperationRequest;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use indexmap::IndexMap;

use crate::server::chat_setup::provider_call::vertex_operation;
use crate::state::ServerState;

// LiteLLM's speech-to-completion bridge answers a Gemini TTS model with a chat completion on the deployment's own Vertex dispatch.
pub(super) struct GeminiCompletions<'call> {
    pub(super) server: &'call ServerState,
    pub(super) deployment: &'call ChatDeployment,
    pub(super) headers: &'call OnceLock<ResponseHeaders>,
}

fn internal(message: &str) -> SpeechCallError {
    SpeechCallError::Internal {
        message: message.to_owned(),
    }
}

impl SpeechCompletions for GeminiCompletions<'_> {
    type Error = SpeechCallError;

    async fn speech_completion(
        &self,
        call: SpeechCompletionCall<'_>,
    ) -> Result<SpeechCompletionOutput, SpeechCallError> {
        let chat: IndexMap<&str, &Json> = call
            .kwargs
            .iter()
            .filter(|(name, _)| {
                matches!(name.as_str(), "model" | "messages" | "modalities" | "audio")
            })
            .map(|(name, value)| (name.as_str(), value))
            .collect();
        let bytes = serde_json::to_vec(&chat).map_err(|error| internal(&error.to_string()))?;
        let request: ChatRequest =
            serde_json::from_slice(&bytes).map_err(|error| internal(&error.to_string()))?;
        let executor = &self.server.executor;
        let model = request.model.clone().unwrap_or_default();
        let merged = merged_request(self.deployment, &request);
        let operation = vertex_operation(executor, self.deployment, &merged, model);
        let Some(OperationRequest::VertexAi(vertex)) = operation else {
            return Err(internal(
                "the Gemini speech bridge needs a Vertex deployment",
            ));
        };
        let runtime = vertex
            .runtime
            .ok_or_else(|| internal("the Vertex chat dispatch is not installed"))?;
        let client = executor
            .client
            .deployments
            .get(&self.deployment.model_id)
            .unwrap_or(&executor.client);
        let dispatch = VertexChatCall {
            request: &vertex.call,
            settings: &vertex.settings,
            client,
        };
        let body = match runtime.dispatch(dispatch).await {
            Ok(VertexChatAnswer::Complete { body, .. }) => body,
            Ok(VertexChatAnswer::Stream { .. }) => {
                return Err(internal("the Vertex chat dispatch answered a stream"));
            }
            Err(VertexChatFailure::Provider {
                status,
                headers,
                body,
            }) => {
                self.headers
                    .get_or_init(|| ResponseHeaders::from(&*headers));
                return Err(SpeechCallError::Provider {
                    status,
                    message: String::from_utf8_lossy(&body).into_owned(),
                    error_type: None,
                    param: None,
                    code: None,
                });
            }
            Err(
                failure @ (VertexChatFailure::Timeout
                | VertexChatFailure::Transport { .. }
                | VertexChatFailure::Encode { .. }
                | VertexChatFailure::Rejected { .. }
                | VertexChatFailure::Unsupported { .. }),
            ) => return Err(internal(&format!("{failure:?}"))),
        };
        let response: ChatResponse =
            serde_json::from_slice(&body).map_err(|error| internal(&error.to_string()))?;
        Ok(SpeechCompletionOutput::Response(Box::new(
            SpeechCompletionAnswer {
                response,
                hidden_params: HiddenParams::new(),
            },
        )))
    }
}
