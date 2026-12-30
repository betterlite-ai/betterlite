use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_completion::types::{AsyncAnswer, RouterError};

use super::leg_logging::LegLogging;

// Neither router arm asks for a stream (B4082 drops the key, the judge never sets it), so a stream answer is the arm's error
pub(crate) async fn routed_body(
    completion: &RouterCompletion,
    logging: &LegLogging,
    mut request: RequestMap,
    stream_error: &str,
) -> Result<Json, RouterError> {
    // an error raised inside function_setup fails the leg before any attempt starts
    let handle = logging
        .start_dispatch(&mut request)
        .map_err(|error| RouterError::from(error.to_string()))?;
    // a failed attempt is the target's to log, and a selection failure has no logging object in LiteLLM
    match Box::pin(completion.acompletion(request, Some(&handle), None)).await? {
        AsyncAnswer::Response(body) => {
            Ok(logging.served(&handle, *body, completion.parts.clock.now()))
        }
        AsyncAnswer::Stream(_) => Err(RouterError::from(stream_error)),
    }
}
