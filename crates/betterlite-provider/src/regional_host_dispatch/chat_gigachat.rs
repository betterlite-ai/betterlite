use betterlite_models::decisions::Json as LogJson;

use crate::agent_platform_dispatch::context::headers_or_global;
use crate::hosted_platform_dispatch::handler::ChatCompletionHandler;

use super::call::completion_call;
use super::context::{CallLogging, DispatchContext};
use super::error::DispatchError;
use super::logging;

// _complete_gigachat: the passed key as it came, since prepare is sync and execute runs the key chain through the live reader (gigachat::completion_key); the passed headers, litellm.headers, then an empty map; the base as it came
pub(super) fn gigachat<R>(
    context: &DispatchContext<'_>,
    handler: &(dyn ChatCompletionHandler<Reply = R> + Sync),
    log: &mut CallLogging<'_, '_>,
) -> Result<R, DispatchError> {
    let mut call = completion_call(context);
    let headers = headers_or_global(context.headers.cloned(), context.settings.headers.as_ref())
        .unwrap_or_default();
    call.headers = Some(headers.clone());
    match handler.complete(&call) {
        Ok(reply) => Ok(reply),
        Err(error) => {
            logging::post(
                log,
                &call.messages,
                LogJson::Text(error.to_string()),
                Some(&headers),
            )?;
            Err(DispatchError::Handler(error))
        }
    }
}
