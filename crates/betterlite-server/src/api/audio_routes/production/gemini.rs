mod tests;

use std::str::from_utf8;
use tokio::sync::OnceCell;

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
use betterlite_provider::vertex_dispatch::VertexAiRequest;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use indexmap::IndexMap;

use crate::server::chat_setup::provider_call::vertex_operation;
use crate::state::ServerState;

pub(super) struct GeminiCompletions<'call> {
    pub(super) server: &'call ServerState,
    pub(super) deployment: &'call ChatDeployment,
    pub(super) headers: &'call OnceCell<ResponseHeaders>,
    pub(super) completion: &'call OnceCell<Json>,
}

fn internal(message: &str) -> SpeechCallError {
    SpeechCallError::Internal {
        message: message.to_owned(),
    }
}

fn chat_request(kwargs: &IndexMap<String, Json>) -> Result<ChatRequest, SpeechCallError> {
    let chat: IndexMap<&str, &Json> = kwargs
        .iter()
        .filter(|(name, _)| matches!(name.as_str(), "model" | "messages" | "modalities" | "audio"))
        .map(|(name, value)| (name.as_str(), value))
        .collect();
    let bytes = serde_json::to_vec(&chat).map_err(|error| internal(&error.to_string()))?;
    serde_json::from_slice(&bytes).map_err(|error| internal(&error.to_string()))
}

fn mapped(failure: VertexChatFailure, headers: &OnceCell<ResponseHeaders>) -> SpeechCallError {
    match failure {
        VertexChatFailure::Provider {
            status,
            headers: received,
            body,
        } => {
            let _previous = headers.set(ResponseHeaders::from(&*received));
            let Ok(message) = from_utf8(&body) else {
                return internal("the provider error body is not UTF-8");
            };
            provider(status, message)
        }
        VertexChatFailure::Rejected {
            status, message, ..
        } => provider(status, &message),
        VertexChatFailure::Timeout => provider(408, "the Vertex chat timed out"),
        VertexChatFailure::Transport { source } => SpeechCallError::Sdk {
            class: "APIConnectionError",
            message: source.to_string(),
        },
        VertexChatFailure::Encode { source } => internal(&source.to_string()),
        VertexChatFailure::Unsupported { .. } => internal("no Vertex chat route"),
    }
}

fn provider(status: u16, message: &str) -> SpeechCallError {
    SpeechCallError::Provider {
        status,
        message: message.to_owned(),
        error_type: None,
        param: None,
        code: None,
    }
}

impl GeminiCompletions<'_> {
    fn operation(&self, request: &ChatRequest) -> Result<VertexAiRequest, SpeechCallError> {
        let merged = merged_request(self.deployment, request);
        let model = request.model.clone().unwrap_or_default();
        let operation = vertex_operation(&self.server.executor, self.deployment, &merged, model);
        let Some(OperationRequest::VertexAi(vertex)) = operation else {
            return Err(internal("the speech bridge needs a Vertex deployment"));
        };
        Ok(vertex)
    }

    async fn dispatch(&self, vertex: &VertexAiRequest) -> Result<Vec<u8>, SpeechCallError> {
        let executor = &self.server.executor;
        let installed = vertex.runtime.as_ref();
        let runtime = installed.ok_or_else(|| internal("no Vertex chat runtime"))?;
        let pinned = executor.client.deployments.get(&self.deployment.model_id);
        let client = pinned.unwrap_or(&executor.client);
        let call = VertexChatCall {
            request: &vertex.call,
            settings: &vertex.settings,
            client,
        };
        match runtime.dispatch(call).await {
            Ok(VertexChatAnswer::Complete { body, .. }) => Ok(body),
            Ok(VertexChatAnswer::Stream { .. }) => Err(internal("the Vertex chat streamed")),
            Err(failure) => Err(mapped(failure, self.headers)),
        }
    }
}

impl SpeechCompletions for GeminiCompletions<'_> {
    type Error = SpeechCallError;

    async fn speech_completion(
        &self,
        call: SpeechCompletionCall<'_>,
    ) -> Result<SpeechCompletionOutput, SpeechCallError> {
        let request = chat_request(&call.kwargs)?;
        let vertex = self.operation(&request)?;
        let body = self.dispatch(&vertex).await?;
        let response: ChatResponse =
            serde_json::from_slice(&body).map_err(|error| internal(&error.to_string()))?;
        let completion: Json =
            serde_json::from_slice(&body).map_err(|error| internal(&error.to_string()))?;
        let _previous = self.completion.set(completion);
        Ok(SpeechCompletionOutput::Response(Box::new(
            SpeechCompletionAnswer {
                response,
                hidden_params: HiddenParams::new(),
            },
        )))
    }
}
