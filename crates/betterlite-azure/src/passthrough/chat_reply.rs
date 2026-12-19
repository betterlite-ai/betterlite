use betterlite_openai::chat::response::ChatResponse;
use betterlite_openai::chat_choices::reply::ResponseReply;
use betterlite_openai::compatible_wire::LogInput;
use betterlite_openai::openai_base_config::Object;

use super::logging::ChatReplyProjection;

// OpenAIGPTConfig.transform_response decodes the body as a chat completion; the call already logged the raw reply, so no second post_call record is written here.
#[derive(Debug, Default)]
pub struct OpenAiChatReplyProjection;

impl ChatReplyProjection for OpenAiChatReplyProjection {
    fn project_chat_reply(
        &self,
        _model: &str,
        reply: &ResponseReply<'_>,
        _input: LogInput,
    ) -> Option<Object> {
        let raw = serde_json::from_slice(reply.body).ok()?;
        let response: ChatResponse = serde_json::from_value(raw).ok()?;
        let projected = serde_json::to_value(&response).ok()?;
        serde_json::from_value(projected).ok()
    }
}
