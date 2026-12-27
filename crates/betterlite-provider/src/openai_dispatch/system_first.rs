use betterlite_models::controls::json_value::JsonValue;
use betterlite_prompts::message_content::Message;
use betterlite_prompts::message_fields::system_runs::system_messages_first;
use indexmap::IndexMap;

use crate::operation::OperationError;
use crate::prepared::body::convert;
use crate::prepared::deployment::Deployment;

// _prompt_cache_ordered_messages: with litellm.openai_system_messages_first an openai chat body leads with its system and developer messages
pub(super) fn instructions_first(
    body: &mut IndexMap<String, JsonValue>,
    deployment: &Deployment,
) -> Result<(), OperationError> {
    if !deployment.openai_system_messages_first {
        return Ok(());
    }
    let Some(messages) = body.get_mut("messages") else {
        return Ok(());
    };
    let typed: Vec<Message> = convert(&*messages)?;
    *messages = convert(system_messages_first(&typed))?;
    Ok(())
}
