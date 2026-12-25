use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_completion::types::{AsyncAnswer, RouterError};

// Neither router arm asks for a stream (B4082 drops the key, the judge never sets it), so a stream answer is the arm's error
pub(crate) async fn routed_body(
    completion: &RouterCompletion,
    request: RequestMap,
    stream_error: &str,
) -> Result<Json, RouterError> {
    match Box::pin(completion.acompletion(request, None, None)).await? {
        AsyncAnswer::Response(body) => Ok(*body),
        AsyncAnswer::Stream(_) => Err(RouterError::from(stream_error)),
    }
}
