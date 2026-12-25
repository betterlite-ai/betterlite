use betterlite_models::decisions::Json;
use betterlite_openai::chat::execution::ChatError;
use betterlite_provider::operation::OperationError;
use betterlite_provider::prepared::PreparedRequest;

use crate::server::chat_setup::provider_call::{CallError, chat_error};

// the chat route's auto-injected usage options have no place in a bridged completion's provider body
pub(super) fn strip_stream_usage(
    prepared: &mut PreparedRequest,
) -> Result<(), CallError<ChatError>> {
    let PreparedRequest::Stream(chat) = prepared else {
        return Ok(());
    };
    let Json::Object(mut fields) = serde_json::from_slice(&chat.http.body)
        .map_err(|source| chat_error(OperationError::Encode { source }))?
    else {
        return Ok(());
    };
    if fields.shift_remove("stream_options").is_some() {
        chat.http.body = serde_json::to_vec(&Json::Object(fields))
            .map_err(|source| chat_error(OperationError::Encode { source }))?;
    }
    Ok(())
}
