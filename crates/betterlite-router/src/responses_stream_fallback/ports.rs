use crate::chat_stream_fallback::ports::{Launch, StreamFailure};
use crate::model_catalog_lookup::alias::AliasMap;
use crate::responses_stream_fallback::adoption::StreamItem;
use crate::router_predicates::JsonMap;
use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use betterlite_openai::stream::chunk::Chunk;
pub struct Arguments {
    pub model_group: String,
    pub kwargs: JsonMap,
    pub aliases: AliasMap,
    pub fallbacks: Json,
    pub context_window_fallbacks: Json,
    pub content_policy_fallbacks: Json,
}
pub struct WrapperState {
    pub model: String,
    pub provider: Option<String>,
    pub hidden_params: JsonObject,
}
pub(super) fn chain(kwargs: &JsonMap, key: &str, configured: &Json) -> Json {
    kwargs
        .get(key)
        .map_or_else(|| configured.clone(), Json::clone)
}
#[async_trait]
pub trait PrimaryStream: Send {
    async fn next_item(&mut self) -> Result<Option<StreamItem>, StreamFailure>;
    fn collected_chunks(&self) -> Vec<Chunk>;
    fn completed_response(&self) -> Option<ResponsesAPIStreamingResponse>;
    async fn close(&mut self);
}
#[async_trait]
pub trait FallbackStream: Send {
    fn hidden_params(&self) -> JsonObject;
    async fn next_item(&mut self) -> Result<Option<StreamItem>, StreamFailure>;
    async fn close(&mut self);
}
pub enum FallbackResponse {
    Stream(Box<dyn FallbackStream>),
    NonStreaming {
        response: Box<ResponsesApiResponse>,
        hidden_params: JsonObject,
    },
}
#[async_trait]
pub trait FallbackLauncher: Send {
    async fn launch(&mut self, launch: Launch) -> Result<FallbackResponse, StreamFailure>;
}
