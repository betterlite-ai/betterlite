pub mod error;

use betterlite_config::sections::settings::JsonValue;
use betterlite_context::call_context::CallContext;
use betterlite_error::proxy_model_not_found::{ProxyModelNotFoundError, route_endpoint};

use self::error::ContainerEntryError;
use super::error::DispatchError;
use crate::api::container_router_calls::plan::MODEL;
use crate::api::container_router_calls::route::{
    ContainerRoute, ContainerRouteInput, plan_container_route,
};
use crate::api::container_router_calls::types::ContainerReply;
use crate::operation::container_call::{ContainerCallRequest, ContainerCallResult};

mod tests;

const API_KEY: &str = "api_key";
const API_BASE: &str = "api_base";

pub async fn execute<Metadata, Client>(
    request: ContainerCallRequest,
    _context: &CallContext<'_, Metadata, Client>,
) -> Result<ContainerCallResult, DispatchError>
where
    Metadata: Sync,
    Client: Sync,
{
    match run(request).await {
        Ok(reply) => Ok(reply),
        Err(error) => Err(error.rejected()),
    }
}

// route_llm_request for the nine container route types: the router call, the litellm call or the model-not-found error
pub async fn run(request: ContainerCallRequest) -> Result<ContainerReply, ContainerEntryError> {
    let ContainerCallRequest {
        route,
        args,
        user_model,
        router,
        direct,
    } = request;
    let input = ContainerRouteInput {
        has_api_key_or_base: args.fields.contains_key(API_KEY)
            || args.fields.contains_key(API_BASE),
        user_model: user_model.as_deref(),
    };
    let calls = match (plan_container_route(&input, router.is_some()), router) {
        (ContainerRoute::Router, Some(router_calls)) => router_calls,
        (ContainerRoute::Router | ContainerRoute::Direct, Some(_) | None) => direct,
        (ContainerRoute::NotFound, Some(_) | None) => {
            let name = route.name();
            let model = match args.fields.get(MODEL) {
                Some(JsonValue::String(model)) => model.as_str(),
                Some(
                    JsonValue::Null
                    | JsonValue::Bool(_)
                    | JsonValue::Number(_)
                    | JsonValue::Array(_)
                    | JsonValue::Object(_),
                )
                | None => "",
            };
            let error =
                ProxyModelNotFoundError::new(route_endpoint(name).unwrap_or(name), model, true);
            return Err(ContainerEntryError::NotFound(error));
        }
    };
    Ok(calls.call(route, args).await?)
}
