use betterlite_models::decisions::Json;
use betterlite_openai::chat::response::ChatResponse;

// ast-grep-ignore: no-long-names
use crate::api::chat_mcp_followup::create_follow_up_messages_for_chat as shared_messages;
use crate::api::chat_mcp_plans::records::InitialCall;
use crate::api::responses_mcp_results::McpToolResult;

use super::error::ChatMcpError;
use super::records::Completion;

pub(super) fn followup_messages(
    base: &InitialCall,
    response: &Completion,
    results: &[McpToolResult],
) -> Result<Vec<Json>, ChatMcpError> {
    let original: Vec<Json> = serde_json::from_value(serde_json::to_value(&base.messages)?)?;
    let assistant: ChatResponse = serde_json::from_value(serde_json::to_value(response)?)?;
    let mut messages = shared_messages(&original, &assistant, results)?;
    if let Some(choice) = response.choices.first()
        && let Some(Json::Object(fields)) = messages.get_mut(original.len())
    {
        // The shared helper normalizes known fields; its closed response type omits extensions.
        for (name, value) in &choice.message.passthrough {
            if !value.is_null() && !fields.contains_key(name) {
                fields.insert(name.clone(), serde_json::from_value(value.clone())?);
            }
        }
    }
    Ok(messages)
}
