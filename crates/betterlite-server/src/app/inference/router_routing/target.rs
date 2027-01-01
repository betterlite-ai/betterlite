use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use betterlite_sdk::router_call_types::RouterCallTypes;
use betterlite_sdk::router_completion::types::AttemptScope;
use betterlite_sdk::router_generic::RouterGeneric;
use betterlite_sdk::router_single_calls::RouterSingleCalls;

use super::failure::class_failure;
use super::{A2A_PREFIX, RouterRouting, images, responses};
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::MessagesOutcome;

pub(super) enum RouterTarget {
    Generic(Arc<RouterGeneric>),
    Generation(Arc<RouterSingleCalls>, Arc<UserAPIKeyAuth>),
    Edit(Arc<RouterGeneric>, Arc<UserAPIKeyAuth>),
    Table {
        call_type: &'static str,
        call_types: Arc<RouterCallTypes>,
    },
}

impl RouterTarget {
    pub(super) fn caller(&self) -> Option<Arc<UserAPIKeyAuth>> {
        match self {
            Self::Generation(_, caller) | Self::Edit(_, caller) => Some(Arc::clone(caller)),
            Self::Generic(_) | Self::Table { .. } => None,
        }
    }
}

impl RouterRouting {
    pub(super) async fn agent_call(
        &self,
        data: JsonMap,
    ) -> Option<Result<MessagesOutcome, MessagesCallError>> {
        let model = data.get("model").and_then(JsonValue::as_str)?;
        if !model.starts_with(A2A_PREFIX) {
            return None;
        }
        let Some(agents) = &self.agents else {
            return Some(Err(class_failure(&plain_error(&format!(
                "A2A agent routing has no agent registry on this route, so the model {model} has no agent to answer it"
            )))));
        };
        Box::pin(agents.route(self.route_type, data)).await
    }

    pub(super) async fn dispatch(
        &self,
        request: RequestMap,
        scope: &AttemptScope,
    ) -> Result<GenericOutcome, GenericError> {
        match &self.target {
            RouterTarget::Generic(generic) | RouterTarget::Edit(generic, _) => {
                generic
                    .dispatch_generic_call_type(self.route_type, request, scope)
                    .await
            }
            RouterTarget::Generation(single, _) => images::generation(single, request, scope).await,
            RouterTarget::Table {
                call_type,
                call_types,
            } => {
                let attempt = responses::scope(call_type).unwrap_or_else(|| scope.clone());
                let call = GenericRequest {
                    call_type: (*call_type).to_owned(),
                    args: request,
                    logging: attempt.logging,
                    caller: attempt.caller,
                };
                Box::pin(call_types.call_with(call)).await
            }
        }
    }
}
