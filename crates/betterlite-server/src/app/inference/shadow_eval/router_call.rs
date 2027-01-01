use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_completion::types::{AsyncAnswer, RouterError};

use crate::app::inference::own_call_logging::{OwnCallLogging, OwnCallLoggingError};

// B10444 logs every leg under a uuid4 of its own, never an id the parent's request carried
pub(super) fn leg_handle(
    logging: &OwnCallLogging,
    arguments: &mut RequestMap,
) -> Result<LoggingHandle, OwnCallLoggingError> {
    arguments.shift_remove("litellm_call_id");
    logging.start_dispatch(arguments)
}

// Neither router arm asks for a stream (B4082 drops the key, the judge never sets it), so a stream answer is the arm's error
pub(crate) async fn routed_body(
    completion: &RouterCompletion,
    logging: &OwnCallLogging,
    mut request: RequestMap,
    stream_error: &str,
) -> Result<Json, RouterError> {
    // an error raised inside function_setup fails the leg before any attempt starts
    let handle =
        leg_handle(logging, &mut request).map_err(|error| RouterError::from(error.to_string()))?;
    // a failed attempt is the target's to log, and a selection failure has no logging object in LiteLLM
    match Box::pin(completion.acompletion(request, Some(&handle), None)).await? {
        AsyncAnswer::Response(boxed) => {
            let body = *boxed;
            let answered_at = completion.parts.clock.now();
            logging.served(&handle, SuccessResult::Chat(body.clone()), answered_at);
            Ok(body)
        }
        AsyncAnswer::Stream(_) => Err(RouterError::from(stream_error)),
    }
}
