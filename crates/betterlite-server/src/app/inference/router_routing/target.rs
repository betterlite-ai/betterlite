use std::sync::Arc;

use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use betterlite_sdk::router_call_types::RouterCallTypes;
use betterlite_sdk::router_completion::types::AttemptScope;
use betterlite_sdk::router_generic::RouterGeneric;

use super::{RouterRouting, responses};

pub(super) enum RouterTarget {
    Generic(Arc<RouterGeneric>),
    Table {
        call_type: &'static str,
        call_types: Arc<RouterCallTypes>,
    },
}

impl RouterRouting {
    pub(super) async fn dispatch(
        &self,
        request: RequestMap,
        scope: &AttemptScope,
    ) -> Result<GenericOutcome, GenericError> {
        match &self.target {
            RouterTarget::Generic(generic) => {
                generic
                    .dispatch_generic_call_type(self.route_type, request, scope)
                    .await
            }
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
