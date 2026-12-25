use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::execution::ChatError;
use betterlite_provider::operation::OperationError;
use betterlite_provider::prepared::PreparedRequest;

use crate::server::chat_setup::provider_call::{CallError, Runtimes, chat_error};

// the chat route's auto-injected usage options have no place in a bridged completion's provider body
fn strip_stream_usage(prepared: &mut PreparedRequest) -> Result<(), CallError<ChatError>> {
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

// atext_completion asks for stream usage only under always_include_stream_usage, and only then keeps the options
pub(super) fn text_stream_usage(
    prepared: &mut PreparedRequest,
    request: &ChatRequest,
    runtimes: Runtimes<'_>,
) -> Result<(), CallError<ChatError>> {
    let keeps_usage = runtimes
        .self_hosted
        .is_some_and(|runtime| runtime.always_include_stream_usage == Some(true));
    if request.stream_options.is_some() || keeps_usage {
        return Ok(());
    }
    strip_stream_usage(prepared)
}
