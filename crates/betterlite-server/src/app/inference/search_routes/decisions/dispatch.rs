use std::sync::Arc;

use async_trait::async_trait;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{
    GenericCallExecutor as _, GenericOutcome, GenericRequest,
};
use betterlite_sdk::router_generic::RouterGeneric;
use betterlite_server_ops::decisions_routes::error::DecisionsRouteError;
use betterlite_server_ops::decisions_routes::state::{
    DecisionDispatch, DecisionRoute, DispatchAnswer, DispatchInput,
};

use super::hidden_params;
use crate::app::inference::router_calls::decisions::ServerDecisions;
use crate::app::inference::router_calls::decisions::executors::{DecisionCall, DecisionsExecutor};
use crate::proxy_router::handle::RouterHandle;

// route_request for adecisions and asystemone: the router's executors once a router is loaded, else litellm.adecisions or litellm.asystemone itself
pub(super) struct RouterDecisions {
    pub(super) router: Arc<RouterHandle>,
    pub(super) generic: Arc<RouterGeneric>,
    pub(super) decisions: Arc<ServerDecisions>,
}

#[async_trait]
impl DecisionDispatch for RouterDecisions {
    async fn dispatch(
        &self,
        input: DispatchInput<'_>,
    ) -> Result<DispatchAnswer, DecisionsRouteError> {
        let call_type = <&str>::from(input.route.call_type());
        let args = input.data.clone();
        // factory_function's async wrapper sends both names to _dispatch_generic_call_type, the branch B8354's call type table picks for them too
        let outcome = if self.router.get().is_some() {
            self.generic
                .dispatch_generic_call_type(call_type, args)
                .await
        } else {
            let kind = match input.route {
                DecisionRoute::Decisions => DecisionCall::Decisions,
                DecisionRoute::SystemOne => DecisionCall::SystemOne,
            };
            let direct = DecisionsExecutor {
                decisions: Arc::clone(&self.decisions),
                kind,
            };
            let request = GenericRequest {
                call_type: call_type.to_owned(),
                args,
            };
            direct.call(request).await
        };
        let failed = |error: GenericError| DecisionsRouteError::Dispatch(Box::new(error));
        let GenericOutcome::Json(response) = outcome.map_err(failed)? else {
            let message = format!("the {call_type} call answered no JSON body");
            return Err(failed(GenericError::from(plain_error(&message))));
        };
        Ok(DispatchAnswer {
            hidden_params: hidden_params(&response)?,
            response,
            // the decisions executors call litellm.adecisions without a logging object, so dispatch records no deployment view
            logging: None,
        })
    }
}
