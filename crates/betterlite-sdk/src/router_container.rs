mod args;
pub mod client;
mod executor;
mod keys;
pub mod sdk;
pub mod stack;
pub mod transport;
mod upload;

mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::container_router_calls::plan::{
    ContainerCallPlan, ContainerIdDecoder, plan_container_call,
};
use betterlite_core::api::container_router_calls::types::{
    ContainerCallArgs, ContainerCallError, ContainerCalls, ContainerReply, ContainerRouteType,
    ContainerRouterError,
};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;

use self::args::{reply_value, request_map};
use self::executor::{ContainerExecutor, direct_call, router_call};
use self::keys::{CLIENT, CUSTOM_LLM_PROVIDER};
use self::sdk::ContainerSdk;
use self::upload::put_upload;
use crate::call_setup::RequestMap;
use crate::router_call_contract::error::{FailureCause, GenericError};
use crate::router_call_contract::{GenericCallExecutor, GenericOutcome};
use crate::router_completion::types::AttemptScope;
use crate::router_generic::{MODEL, PASSTHROUGH_ON_NO_DEPLOYMENT, RouterGeneric};

// B6021's _dispatch_generic_call_type, behind a port so the wrapper runs without a router
#[async_trait]
pub trait GenericDispatch: Send + Sync {
    async fn dispatch(
        &self,
        call_type: &str,
        request: RequestMap,
    ) -> Result<GenericOutcome, GenericError>;
}

#[async_trait]
impl GenericDispatch for RouterGeneric {
    async fn dispatch(
        &self,
        call_type: &str,
        request: RequestMap,
    ) -> Result<GenericOutcome, GenericError> {
        // no gateway route hands this call a request state yet
        self.dispatch_generic_call_type(call_type, request, &AttemptScope::default())
            .await
    }
}

// The nine Router container methods: factory_function's async_wrapper, then _init_containers_api_endpoints
pub struct RouterContainer {
    pub generic: Arc<dyn GenericDispatch>,
    pub decoder: Arc<dyn ContainerIdDecoder>,
    pub sdk: Arc<dyn ContainerSdk>,
}

#[async_trait]
impl ContainerCalls for RouterContainer {
    async fn call(
        &self,
        route: ContainerRouteType,
        mut args: ContainerCallArgs,
    ) -> Result<ContainerReply, ContainerCallError> {
        args.fields.remove(CLIENT);
        let wrapper_provider = take_wrapper_provider(&mut args.fields);
        match plan_container_call(args, wrapper_provider.as_deref(), self.decoder.as_ref()) {
            ContainerCallPlan::Generic {
                model,
                passthrough_on_no_deployment,
                args: planned,
            } => {
                let mut request = request_map(planned.fields)?;
                if let Some(upload) = &planned.file {
                    put_upload(&mut request, upload)?;
                }
                request.insert(String::from(MODEL), Json::Text(model));
                request.insert(
                    String::from(PASSTHROUGH_ON_NO_DEPLOYMENT),
                    Json::Bool(passthrough_on_no_deployment),
                );
                let outcome = self
                    .generic
                    .dispatch(route.name(), request)
                    .await
                    .map_err(router_error)?;
                generic_reply(route, outcome)
            }
            ContainerCallPlan::Direct { args: planned } => {
                let map = request_map(planned.fields)?;
                Ok(router_call(route, map, planned.file, self.sdk.as_ref()).await?)
            }
        }
    }
}

// The no-router path: getattr(litellm, route_type)(**data)
pub struct DirectContainer {
    pub sdk: Arc<dyn ContainerSdk>,
}

#[async_trait]
impl ContainerCalls for DirectContainer {
    async fn call(
        &self,
        route: ContainerRouteType,
        args: ContainerCallArgs,
    ) -> Result<ContainerReply, ContainerCallError> {
        let ContainerCallArgs { fields, file } = args;
        let map = request_map(fields)?;
        direct_call(route, map, file, self.sdk.as_ref()).await
    }
}

// async_wrapper takes custom_llm_provider as a named parameter; a non-string value stays in the kwargs
fn take_wrapper_provider(fields: &mut Object) -> Option<String> {
    match fields.remove(CUSTOM_LLM_PROVIDER) {
        Some(JsonValue::String(provider)) => Some(provider),
        Some(
            other @ (JsonValue::Bool(_)
            | JsonValue::Number(_)
            | JsonValue::Array(_)
            | JsonValue::Object(_)),
        ) => {
            fields.insert(String::from(CUSTOM_LLM_PROVIDER), other);
            None
        }
        Some(JsonValue::Null) | None => None,
    }
}

// one executor per route type, for the list the server hands RouterGeneric
#[must_use]
pub fn container_executors(
    sdk: &Arc<dyn ContainerSdk>,
) -> Vec<(String, Arc<dyn GenericCallExecutor>)> {
    ContainerRouteType::ALL
        .into_iter()
        .map(|route| {
            let executor: Arc<dyn GenericCallExecutor> = Arc::new(ContainerExecutor {
                route,
                sdk: Arc::clone(sdk),
            });
            (route.name().to_owned(), executor)
        })
        .collect()
}

fn generic_reply(
    route: ContainerRouteType,
    outcome: GenericOutcome,
) -> Result<ContainerReply, ContainerCallError> {
    match outcome {
        GenericOutcome::Json(json) => Ok(ContainerReply::Json(reply_value(&json)?)),
        GenericOutcome::Bytes(bytes) => Ok(ContainerReply::Bytes(bytes)),
        GenericOutcome::Stream(_) | GenericOutcome::Http(_) => {
            Err(ContainerCallError::Router(ContainerRouterError::Refused {
                message: format!(
                    "the {} call answered with a body that is not JSON or bytes",
                    route.name()
                ),
            }))
        }
    }
}

// the router raises what the SDK or its own checks raised; the mapped class is what the proxy answers with
fn router_error(error: GenericError) -> ContainerRouterError {
    let message = error.to_string();
    match error {
        GenericError::UnknownCallType(_) => ContainerRouterError::Refused { message },
        GenericError::Failed(failure) => match failure.cause {
            FailureCause::Class(class)
            | FailureCause::Messages { class, .. }
            | FailureCause::Hop { class, .. }
            | FailureCause::Context { class, .. } => ContainerRouterError::Class(class),
            FailureCause::Passthrough(_) | FailureCause::Argument { .. } => {
                ContainerRouterError::Refused { message }
            }
        },
    }
}
