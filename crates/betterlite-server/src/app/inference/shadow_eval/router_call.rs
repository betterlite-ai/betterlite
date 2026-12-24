use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_completion::types::{AsyncAnswer, RouterError};
use indexmap::IndexMap;
use thiserror::Error;

// Python refuses a ** param that repeats a keyword the call already passes, so the call never runs
#[derive(Debug, Error)]
#[error("acompletion() got multiple values for keyword argument '{name}'")]
pub(crate) struct RepeatedKeyword {
    pub(crate) name: String,
}

// acompletion(model=..., ..., **params): the fixed keywords first, then each param in the order the call holds them
pub(crate) fn keyword_arguments(
    mut fixed: RequestMap,
    params: IndexMap<String, Json>,
) -> Result<RequestMap, RepeatedKeyword> {
    for (name, value) in params {
        if fixed.contains_key(&name) {
            return Err(RepeatedKeyword { name });
        }
        fixed.insert(name, value);
    }
    Ok(fixed)
}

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
