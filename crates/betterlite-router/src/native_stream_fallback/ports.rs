use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use crate::chat_stream_fallback::ports::{Launch, StreamFailure};
use crate::model_catalog_lookup::alias::AliasMap;
use crate::router_predicates::JsonMap;

// Router._aanthropic_messages_streaming_iterator's arguments, with the fallback gates its caller resolved.
pub struct Arguments {
    pub model_group: String,
    pub kwargs: JsonMap,
    pub aliases: AliasMap,
    pub fallbacks: Json,
    pub context_window_fallbacks: Json,
    pub content_policy_fallbacks: Json,
    pub can_fall_back: bool,
    pub refusal_fallback_available: bool,
}

// FallbackAwareAnthropicMessagesStream.__init__: the hidden params copied from the source iterator.
pub struct WrapperState {
    pub hidden_params: JsonObject,
}

// initial_kwargs.get(key, self.key): a request may carry its own chain, and an explicit null overrides it.
pub(super) fn chain(kwargs: &JsonMap, key: &str, configured: &Json) -> Json {
    kwargs
        .get(key)
        .map_or_else(|| configured.clone(), Json::clone)
}

// One provider chunk as the iterator sees it, or the failure it raised.
#[async_trait]
pub trait PrimaryStream: Send {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, StreamFailure>;
    fn model(&self) -> Option<String>;
    async fn close(&mut self);
}

// The stream a fallback target serves, with the identity the wrapper adopts when it takes over.
#[async_trait]
pub trait FallbackStream: Send {
    fn model(&self) -> Option<String>;
    fn hidden_params(&self) -> JsonObject;
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, StreamFailure>;
    async fn close(&mut self);
}

// A stream, or the whole Messages response a non-streaming fallback resolved to.
pub enum FallbackResponse {
    Stream(Box<dyn FallbackStream>),
    NonStreaming(Box<Json>),
}

// Router.async_function_with_fallbacks_common_utils, which B399 owns; the port carries its call.
#[async_trait]
pub trait FallbackLauncher: Send {
    async fn launch(&mut self, launch: Launch) -> Result<FallbackResponse, StreamFailure>;
}
