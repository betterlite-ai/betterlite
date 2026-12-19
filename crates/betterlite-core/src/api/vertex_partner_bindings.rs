use betterlite_openai::chat::response::ChatResponse;
use betterlite_prompts::arguments::json::{Json, Object};

use crate::api::messages_native_transform::capabilities::ThinkingCapabilities;
use crate::api::response_chat_dispatch::input::StreamStamps;
use crate::api::response_chat_dispatch::port::{BridgeStream, ChatResponse as PortChatResponse};
use crate::api::response_chat_dispatch::stream::MockStream;
use crate::api::vertex_messages::error::NativeVertexMessagesError;
use crate::api::vertex_messages::{NativeMessages, VertexMessagesOverrides, adapt};

mod tests;

// LiteLLM's Vertex native Messages config reports this provider whatever the caller passed.
pub const PROVIDER: &str = "vertex_ai";

// The partner operation's native Messages arm: it runs B1339's parent stages and hands the leaf its Vertex overrides.
pub struct NativeMessagesBinding<'request> {
    pub model: &'request str,
    pub messages: Vec<Json>,
    pub optional_params: Object,
}

impl NativeMessagesBinding<'_> {
    pub async fn adapt<Capabilities, Overrides>(
        self,
        capabilities: &mut Capabilities,
        overrides: &mut Overrides,
    ) -> Result<Object, NativeVertexMessagesError<Overrides::Error>>
    where
        Capabilities: ThinkingCapabilities + Send,
        Overrides: VertexMessagesOverrides + Send,
    {
        adapt(
            capabilities,
            NativeMessages {
                model: self.model,
                messages: self.messages,
                optional_params: self.optional_params,
            },
            overrides,
        )
        .await
    }
}

#[derive(Debug, thiserror::Error)]
pub enum GemmaStreamError {
    #[error("the completed reply cannot be replayed as a stream: {source}")]
    Convert {
        #[source]
        source: serde_json::Error,
    },
}

// B010's single-response iterator as B1336's factory returns it: the whole message becomes one converted chunk.
pub fn gemma_stream_factory(
    response: &ChatResponse,
    provider: &str,
    model: &str,
    stamps: StreamStamps,
) -> Result<BridgeStream, GemmaStreamError> {
    let replayed: PortChatResponse = serde_json::from_value(
        serde_json::to_value(response).map_err(|source| GemmaStreamError::Convert { source })?,
    )
    .map_err(|source| GemmaStreamError::Convert { source })?;
    Ok(BridgeStream::Typed(Box::new(MockStream::new(
        Box::new(replayed),
        provider,
        model,
        stamps,
    ))))
}
