use betterlite_models::decisions::Json as LogJson;
use betterlite_openai::minimax_chat;

use crate::hosted_platform_dispatch::handler::ChatCompletionHandler;

use super::call::completion_call;
use super::context::{CallLogging, DispatchContext, first_nonempty, first_secret};
use super::error::DispatchError;
use super::logging;

// _complete_minimax: the credential step already resolved the key and base chains, so the arm takes them as they came and keeps only the public base for a call that skipped it; the headers as they came
pub(super) fn minimax<R>(
    context: &DispatchContext<'_>,
    handler: &(dyn ChatCompletionHandler<Reply = R> + Sync),
    log: &mut CallLogging<'_, '_>,
) -> Result<R, DispatchError> {
    let mut call = completion_call(context);
    call.api_key = first_secret([context.api_key]);
    call.api_base = Some(
        first_nonempty([context.api_base])
            .unwrap_or_else(|| String::from(minimax_chat::DEFAULT_API_BASE)),
    );
    let reply = handler.complete(&call).map_err(DispatchError::Handler)?;
    logging::post(log, &call.messages, LogJson::Null, None)?;
    Ok(reply)
}
