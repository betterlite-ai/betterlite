use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::hooks::{
    failure_deployment_hook, pre_call_deployment_hook, success_deployment_hook,
};
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use std::sync::PoisonError;

use super::messages::CALL_TYPE;
use super::{SdkHooks, continuation};
use crate::state::ServerState;

// litellm.anthropic_messages' wrapper on a routed attempt, before its cache lookup: the hooks get the kwargs the router formed, and the attempt sends what they leave
pub async fn pre_called(
    hooks: &SdkHooks,
    request: GenericRequest,
) -> Result<GenericRequest, GenericError> {
    // with no hooks the attempt sends the router's kwargs as they came
    if hooks.deployment.is_empty() {
        return Ok(request);
    }
    let args = pre_call_deployment_hook(&hooks.deployment, &request.args, CALL_TYPE)
        .await
        .map_err(|error| GenericError::from(plain_error(&error.to_string())))?;
    if let (Some(handle), Some(Json::Bool(stream))) = (&request.logging, args.get("stream")) {
        handle
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .stream = Some(*stream);
    }
    Ok(GenericRequest { args, ..request })
}

// the wrapper's send inside its cache step, so a hit runs no exit hook: a failed send runs the failure hooks and keeps its own error, and a message runs the success hooks before the store
pub async fn settled(
    state: &ServerState,
    hooks: &SdkHooks,
    executor: &dyn GenericCallExecutor,
    request: GenericRequest,
) -> Result<GenericOutcome, GenericError> {
    let kwargs = request.args.clone();
    match continuation::invoke(state, hooks, executor, request).await {
        Err(error) => {
            failure_deployment_hook(&hooks.deployment, &kwargs, &error.class(), CALL_TYPE).await;
            Err(error)
        }
        Ok(GenericOutcome::Json(body)) => {
            let answered = success_deployment_hook(&hooks.deployment, &kwargs, &body, CALL_TYPE)
                .await
                .map_err(|error| GenericError::from(plain_error(&error.to_string())))?;
            Ok(GenericOutcome::Json(answered))
        }
        // the wrapper returns a stream before its success hook runs
        Ok(
            kept @ (GenericOutcome::Stream(_) | GenericOutcome::Bytes(_) | GenericOutcome::Http(_)),
        ) => Ok(kept),
    }
}
