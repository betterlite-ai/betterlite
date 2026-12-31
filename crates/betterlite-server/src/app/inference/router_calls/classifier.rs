pub mod error;
mod tests;

use std::sync::Weak;

use async_trait::async_trait;
use betterlite_router_ports::classifier_ports::ClassifierRouter;
use betterlite_router_ports::classifier_ports::jev::DecisionsRouter;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_completion::types::{AsyncAnswer, RouterError};

use self::error::ClassifierRouterError;
use super::{RouterCalls, router_calls};
use crate::state::ServerState;

// the router a complexity router belongs to; weak, because the strategies that hold it live under ServerState
pub struct SlotClassifierRouter {
    pub state: Weak<ServerState>,
}

impl SlotClassifierRouter {
    fn calls(&self) -> Result<RouterCalls, ClassifierRouterError> {
        self.state.upgrade().map_or_else(
            || Err(ClassifierRouterError::StateGone),
            |state| router_calls(&state).map_err(ClassifierRouterError::Calls),
        )
    }

    // the call type table owns the deployment pick, and the request's num_retries and disable_fallbacks
    async fn table_call(
        &self,
        call_type: &str,
        request: RequestMap,
    ) -> Result<GenericOutcome, GenericError> {
        let calls = self
            .calls()
            .map_err(|error| GenericError::from(plain_error(&error.to_string())))?;
        calls.call_types.call(call_type, request).await
    }
}

#[async_trait]
impl ClassifierRouter for SlotClassifierRouter {
    async fn acompletion(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        let calls = self
            .calls()
            .map_err(|error| RouterError::from(error.to_string()))?;
        // LiteLLM passes no litellm_logging_obj and no caller, so the classifier call opens its own logging
        calls.completion.acompletion(request, None, None).await
    }

    async fn aresponses(&self, request: RequestMap) -> Result<GenericOutcome, GenericError> {
        self.table_call("aresponses", request).await
    }
}

#[async_trait]
impl DecisionsRouter for SlotClassifierRouter {
    async fn adecisions(&self, request: RequestMap) -> Result<GenericOutcome, GenericError> {
        self.table_call("adecisions", request).await
    }
}
