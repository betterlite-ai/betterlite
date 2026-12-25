pub mod error;
mod tests;

use std::sync::Weak;

use async_trait::async_trait;
use betterlite_core::routes::CallType;
use betterlite_router_ports::classifier_ports::ClassifierRouter;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_completion::types::{AsyncAnswer, AttemptScope, RouterError};

use self::error::ClassifierRouterError;
use super::{RouterCalls, router_calls};
use crate::state::ServerState;

// the router a complexity router belongs to; weak, because the strategies that hold it live under ServerState
pub struct SlotClassifierRouter {
    pub state: Weak<ServerState>,
}

impl SlotClassifierRouter {
    fn calls(&self) -> Result<RouterCalls, ClassifierRouterError> {
        match self.state.upgrade() {
            Some(state) => router_calls(&state).map_err(ClassifierRouterError::Calls),
            None => Err(ClassifierRouterError::StateGone),
        }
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
        let calls = self
            .calls()
            .map_err(|error| GenericError::from(plain_error(&error.to_string())))?;
        // Router.aresponses is the generic call with fallbacks; until its executor is registered the call type is unknown
        let aresponses = <&str>::from(CallType::Aresponses);
        calls
            .generic
            .dispatch_generic_call_type(aresponses, request, &AttemptScope::default())
            .await
    }
}
