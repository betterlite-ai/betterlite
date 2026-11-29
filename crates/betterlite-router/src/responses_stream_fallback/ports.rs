use async_trait::async_trait;
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::responses_event_records::records::ResponsesAPIStreamingResponse;
use betterlite_openai::api::responses_objects::ResponsesApiResponse;
use betterlite_openai::stream::chunk::Chunk;

use crate::chat_stream_fallback::ports::StreamFailure;
use crate::model_catalog_lookup::alias::AliasMap;
use crate::responses_stream_fallback::adoption::StreamItem;
use crate::router_predicates::JsonMap;

// The request Router._aresponses_streaming_iterator was handed: its group and the kwargs every hop re-enters with.
pub struct Arguments {
    pub model_group: String,
    pub kwargs: JsonMap,
    pub aliases: AliasMap,
    pub fallbacks: Json,
    pub context_window_fallbacks: Json,
    pub content_policy_fallbacks: Json,
}

// The identity FallbackResponsesStreamWrapper.__init__ copies from the first attempt's iterator.
pub struct WrapperState {
    pub model: String,
    pub provider: Option<String>,
    pub hidden_params: JsonObject,
}

// initial_kwargs.get(key, self.key): a request may carry its own chain, and an explicit null overrides it.
pub(super) fn chain(kwargs: &JsonMap, key: &str, configured: &Json) -> Json {
    kwargs
        .get(key)
        .map_or_else(|| configured.clone(), Json::clone)
}

// The source iterator the router picked first; its driver has already named any failure.
#[async_trait]
pub trait PrimaryStream: Send {
    async fn next_item(&mut self) -> Result<Option<StreamItem>, StreamFailure>;
    // the bridge iterator's collected chat chunks, which _extract_partial_responses_usage reads first
    fn collected_chunks(&self) -> Vec<Chunk>;
    // the terminal event the iterator latched without yielding it
    fn completed_response(&self) -> Option<ResponsesAPIStreamingResponse>;
    async fn close(&mut self);
}

// The stream a fallback target serves, with the hidden params the wrapper adopts when it takes over.
#[async_trait]
pub trait FallbackStream: Send {
    fn hidden_params(&self) -> JsonObject;
    async fn next_item(&mut self) -> Result<Option<StreamItem>, StreamFailure>;
    async fn close(&mut self);
}

pub enum FallbackResponse {
    Stream(Box<dyn FallbackStream>),
    // the whole response a non-streaming fallback returned, with the hidden params its object carries
    NonStreaming {
        response: Box<ResponsesApiResponse>,
        hidden_params: JsonObject,
    },
}

// async_function_with_fallbacks_common_utils' arguments, after the wrapper's kwargs updates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    pub failure: ErrorClass,
    pub kwargs: JsonMap,
    pub model_group: String,
    pub fallbacks: Json,
    pub context_window_fallbacks: Json,
    pub content_policy_fallbacks: Json,
    pub include_fallback_errors: bool,
    pub disable_fallbacks: bool,
}

// Router.async_function_with_fallbacks_common_utils, which B399 owns; the port carries its call.
#[async_trait]
pub trait FallbackLauncher: Send {
    async fn launch(&mut self, launch: Launch) -> Result<FallbackResponse, StreamFailure>;
}
