pub mod error;
mod tests;

use std::sync::{PoisonError, Weak};

use async_trait::async_trait;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_router_ports::classifier_ports::ClassifierRouter;
use betterlite_router_ports::classifier_ports::jev::DecisionsRouter;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use betterlite_sdk::router_completion::types::{AsyncAnswer, RouterError};

use self::error::ClassifierRouterError;
use super::{RouterCalls, router_calls};
use crate::app::inference::attempt_logging::own_call::OwnRoute;
use crate::app::inference::own_call_logging::OwnCallLogging;
use crate::state::ServerState;

// the router a complexity router belongs to; weak, because the strategies that hold it live under ServerState
pub struct SlotClassifierRouter {
    pub state: Weak<ServerState>,
}

impl SlotClassifierRouter {
    fn calls(&self) -> Result<(RouterCalls, OwnCallLogging), ClassifierRouterError> {
        let state = self
            .state
            .upgrade()
            .ok_or(ClassifierRouterError::StateGone)?;
        let calls = router_calls(&state).map_err(ClassifierRouterError::Calls)?;
        let logging = OwnCallLogging::for_server(&state).map_err(ClassifierRouterError::Logging)?;
        Ok((calls, logging))
    }

    // the call type table owns the deployment pick, and the request's num_retries and disable_fallbacks
    async fn table_call(
        &self,
        route: OwnRoute,
        request: RequestMap,
    ) -> Result<GenericOutcome, GenericError> {
        let refused =
            |error: ClassifierRouterError| GenericError::from(plain_error(&error.to_string()));
        let (calls, logging) = self.calls().map_err(refused)?;
        let started = calls.images.clock.now();
        let route_type = route.route_type();
        let mut state = logging
            .state(&request, route_type)
            .map_err(|error| refused(ClassifierRouterError::Logging(error)))?;
        let prepared = route.prepare(&mut state, &request, started);
        prepared.map_err(|error| refused(ClassifierRouterError::Setup(error)))?;
        let handle = OwnCallLogging::handle(state);
        let call = GenericRequest {
            call_type: <&str>::from(route_type).to_owned(),
            args: request,
            logging: Some(handle.clone()),
            caller: None,
        };
        let outcome = calls.call_types.call_with(call).await?;
        if let GenericOutcome::Json(body) = &outcome {
            let result = SuccessResult::Typed(body.clone());
            logging.served(&handle, result, calls.images.clock.now());
        }
        Ok(outcome)
    }
}

#[async_trait]
impl ClassifierRouter for SlotClassifierRouter {
    // LiteLLM passes no litellm_logging_obj and no litellm_call_id, so function_setup opens a fresh object under a uuid
    async fn acompletion(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        let refused = |error: ClassifierRouterError| RouterError::from(error.to_string());
        let (calls, logging) = self.calls().map_err(refused)?;
        let started = calls.images.clock.now();
        let handle = logging
            .start(&request)
            .map_err(|error| refused(ClassifierRouterError::Logging(error)))?;
        let prepared = {
            let mut held = handle.state.lock().unwrap_or_else(PoisonError::into_inner);
            OwnRoute::Completion.prepare(&mut held, &request, started)
        };
        prepared.map_err(|error| refused(ClassifierRouterError::Setup(error)))?;
        let answer = calls
            .completion
            .acompletion(request, Some(&handle), None)
            .await?;
        if let AsyncAnswer::Response(body) = &answer {
            let result = SuccessResult::Chat((**body).clone());
            logging.served(&handle, result, calls.images.clock.now());
        }
        Ok(answer)
    }

    async fn aresponses(&self, request: RequestMap) -> Result<GenericOutcome, GenericError> {
        self.table_call(OwnRoute::Responses, request).await
    }
}

#[async_trait]
impl DecisionsRouter for SlotClassifierRouter {
    async fn adecisions(&self, request: RequestMap) -> Result<GenericOutcome, GenericError> {
        self.table_call(OwnRoute::Decisions, request).await
    }
}
