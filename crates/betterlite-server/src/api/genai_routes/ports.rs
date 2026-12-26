use std::io;
use std::sync::Arc;

use async_trait::async_trait;
use axum::http::HeaderMap;
use axum::http::request::Parts;
use betterlite_core::api::genai_chat_input::GenAiInputError;
use betterlite_openai::chat::ChatMessage;
use betterlite_prompts::arguments::json::{Json, Object};
use bytes::Bytes;
use futures_util::stream::BoxStream;
use serde::{Deserialize, Serialize};

use crate::api::llm_api_exception::LlmApiAnswer;
use crate::utility_routes::UtilityRouteError;

// what api::genai_routes::routes needs of the proxy: the request pipeline, the adapter and the internal counter
pub struct GenaiRoutesState<K> {
    pub generation: Arc<dyn GenerateContentDispatch<K>>,
    pub translator: Arc<dyn TranslateContents>,
    pub token_counter: Arc<dyn TokenCounter>,
    // general_settings.include_call_id_in_error_body: openai_exception_handler copies x-litellm-call-id into the error body
    pub include_call_id_in_error_body: bool,
}

impl<K> Clone for GenaiRoutesState<K> {
    fn clone(&self) -> Self {
        Self {
            generation: Arc::clone(&self.generation),
            translator: Arc::clone(&self.translator),
            token_counter: Arc::clone(&self.token_counter),
            include_call_id_in_error_body: self.include_call_id_in_error_body,
        }
    }
}

// one call of Processor.base_process_llm_request: the body after the model and stream fields are set, the path model, the caller and the request the pre-call step reads
pub struct GenerateContentCall<'call, K> {
    pub model: &'call str,
    pub data: &'call Object,
    pub key: &'call K,
    pub request: &'call Parts,
}

// what the pipeline answers: a JSON document or the generator's SSE bytes
pub enum GenerationBody {
    Json(Json),
    Events(BoxStream<'static, Result<Bytes, io::Error>>),
}

pub struct GenerationAnswer {
    pub headers: HeaderMap,
    pub body: GenerationBody,
}

// base_process_llm_request under route_type agenerate_content and agenerate_content_stream
#[async_trait]
pub trait GenerateContentDispatch<K>: Send + Sync {
    async fn generate(
        &self,
        call: GenerateContentCall<'_, K>,
    ) -> Result<GenerationAnswer, LlmApiAnswer>;

    async fn stream(
        &self,
        call: GenerateContentCall<'_, K>,
    ) -> Result<GenerationAnswer, LlmApiAnswer>;
}

// GoogleGenAIAdapter.translate_generate_content_to_completion().get("messages", []), whose failure the route leaves uncaught
pub trait TranslateContents: Send + Sync {
    fn messages(&self, model: &str, contents: &Json) -> Result<Vec<ChatMessage>, GenAiInputError>;
}

// proxy_server.token_counter(request=TokenCountRequest(..), call_endpoint=True), raising what B8598's token_counter raises
#[async_trait]
pub trait TokenCounter: Send + Sync {
    async fn count_tokens(
        &self,
        request: &TokenCountRequest,
        call_endpoint: bool,
    ) -> Result<Option<TokenCountResponse>, UtilityRouteError>;
}

// LiteLLM's TokenCountRequest cut down to the fields this route builds
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenCountRequest {
    pub model: String,
    pub contents: Json,
    pub messages: Vec<ChatMessage>,
}

// LiteLLM's TokenCountResponse cut down to the fields this route reads
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TokenCountResponse {
    pub total_tokens: i64,
    pub original_response: Option<TokenCountOriginal>,
}

// TokenCountDetailsResponse's source: the provider's own count reply
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TokenCountOriginal {
    pub total_tokens: Option<i64>,
    pub prompt_tokens_details: Option<Vec<PromptTokenDetail>>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptTokenDetail {
    pub modality: Modality,
    pub token_count: i64,
}

// PromptTokensDetails.modality's four literals
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Modality {
    Text,
    Audio,
    Image,
    Video,
}
