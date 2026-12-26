use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_completion::types::{AsyncAnswer, RouterError};
use chrono::Utc;

use super::leg_logging::LegLogging;
use crate::app::inference::success_logging::FullReply;

// Neither router arm asks for a stream (B4082 drops the key, the judge never sets it), so a stream answer is the arm's error
pub(crate) async fn routed_body(
    completion: &RouterCompletion,
    logging: &LegLogging,
    request: RequestMap,
    stream_error: &str,
) -> Result<Json, RouterError> {
    // an error raised inside function_setup fails the leg before any attempt starts
    let handle = logging
        .start(&request)
        .map_err(|error| RouterError::from(error.to_string()))?;
    // a failed attempt is the target's to log, and a selection failure has no logging object in LiteLLM
    match Box::pin(completion.acompletion(request, Some(&handle), None)).await? {
        AsyncAnswer::Response(body) => {
            let served = *body;
            let reply = FullReply {
                result: SuccessResult::Chat(served.clone()),
                answered_at: Utc::now().fixed_offset(),
            };
            // no post-call hook runs on a leg, so nothing defers its success log
            logging.success.log_full_reply(&handle.state, reply);
            Ok(served)
        }
        AsyncAnswer::Stream(_) => Err(RouterError::from(stream_error)),
    }
}
