use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::support::merge_metadata_into;
use super::types::{Bound, Caching, CallType};
use super::{CACHING, CLIENT, METADATA, PRIORITY, PROMPT};
use crate::call_setup::RequestMap;
use crate::router_call_contract::error::{FailureCause, GenericError, GenericFailure};
use crate::router_completion::types::RouterError;

// {**data, main argument, caching?, client, **kwargs}, with kwargs bound and the later key winning.
pub(crate) fn attempt_arguments(
    params: &JsonObject,
    call: CallType,
    bound: &Bound,
    client: Json,
    caching: bool,
) -> RequestMap {
    let mut args = params.clone();
    bound.argument.insert(&mut args, params);
    if matches!(call.caching, Caching::Sent) {
        args.insert(String::from(CACHING), Json::Bool(caching));
    }
    args.insert(String::from(CLIENT), client);
    args.extend(bound.request.clone());
    args
}

// {**data, "prompt": prompt, "caching": self.cache_responses, **kwargs}, with no client.
pub(crate) fn text_arguments(
    params: &JsonObject,
    prompt: &str,
    caching: bool,
    request: RequestMap,
) -> RequestMap {
    let mut args = params.clone();
    args.insert(String::from(PROMPT), Json::Text(prompt.to_owned()));
    args.insert(String::from(CACHING), Json::Bool(caching));
    args.extend(request);
    args
}

// kwargs.get("priority", None) is not None, with a priority LiteLLM's queue can order.
pub(crate) fn priority_argument(request: &RequestMap) -> Result<Option<i64>, GenericError> {
    let given = match request.get(PRIORITY) {
        None | Some(Json::Null) => return Ok(None),
        Some(value) => value,
    };
    let priority = match given {
        Json::Number(number) => number.as_i64(),
        Json::Null | Json::Bool(_) | Json::Text(_) | Json::List(_) | Json::Object(_) => None,
    };
    priority.map_or_else(
        || {
            Err(GenericError::Failed(Box::new(GenericFailure {
                cause: FailureCause::Argument {
                    key: String::from(PRIORITY),
                    expected: "an integer",
                },
                failed_deployment_id: None,
                retry_skip_deployment_id: None,
                response_headers: None,
            })))
        },
        |value| Ok(Some(value)),
    )
}

// The loop over Router.default_litellm_params in Router.text_completion: a key the request lacks is copied as it stands, and metadata is merged instead of replaced.
pub(crate) fn merge_router_defaults(
    request: &mut RequestMap,
    defaults: &JsonObject,
) -> Result<(), RouterError> {
    for (name, value) in defaults {
        if !request.contains_key(name) {
            request.insert(name.clone(), value.clone());
            continue;
        }
        if name.as_str() != METADATA {
            continue;
        }
        let Json::Object(extra) = value else {
            return Err(RouterError::from("the metadata default must be an object"));
        };
        merge_metadata_into(request, extra)?;
    }
    Ok(())
}
